use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};

use crate::codex_app_server_rpc::{self as jsonrpc, RequestIds};
use crate::console_lifecycle::{
    ConsoleInput, ConsoleInvocation, IdleOutcome, IdleSignal, InvocationCloseReason,
    InvocationState, PendingItem, TurnBinding, TurnOrigin, WakeRequest,
};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use tokio::process::Child;
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use walkdir::WalkDir;

const CODEX_EXEC_RUNTIME_SOURCE: &str = "codex_app_server";
const CONSOLE_WARM_POOL_TARGET: usize = 1;
/// A user waits on this one, and the Runtime Host waits only 10 s for the
/// turn-start reply (`CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS`), so it stays
/// well inside that.
const TURN_INITIALIZE_BUDGET: Duration = Duration::from_secs(5);
/// The machine-global warm worker nobody waits on. On a fresh 4-vCPU Mac
/// still importing history the prewarm and then the first turn both timed out
/// at 5 s (stranger run 10041621cd97), and under import-like load
/// `initialize` took over 20 s in 4/15 tries. The cause is a one-time cold
/// first launch of a freshly downloaded binary (macOS first-exec assessment
/// about 5.4 s plus code page-in on a busy disk; 20.8 s after VM boot during a
/// real import), not Codex startup (about 50 ms; 56 ms once the binary has run)
/// and not I/O priority. A prewarm that dies at 5 s leaves every later turn
/// cold; 60 s = 3x that measured 20 s tail. A turn that arrives while the prewarm
/// starts waits on it instead of starting a second `codex`.
const PREWARM_INITIALIZE_BUDGET: Duration = Duration::from_secs(60);
const DEFAULT_CODEX_BIN: &str = "codex";
// Both come from the one Console permission table (`console_permission`).
pub const DEFAULT_CONSOLE_APPROVAL_POLICY: &str = crate::console_permission::CODEX_APPROVAL_POLICY;
// Console runs unattended: there is no terminal and no human to answer a
// prompt, so a confining sandbox cannot degrade into "ask first" -- it just
// fails the turn with no way to recover. Every other Console provider already
// runs unconfined (`permission_mode: "bypass"`); Codex was the lone exception,
// which made the same prompt succeed on Claude and fail here. One policy.
pub const DEFAULT_CONSOLE_SANDBOX: &str = crate::console_permission::CODEX_SANDBOX;
pub const CODEX_EXEC_ADAPTER: &str = "codex_exec";

type ConsoleReply = tokio::sync::oneshot::Sender<std::result::Result<(), String>>;

/// Live control of a running Codex Console turn, answered on `reply`.
enum ConsoleControl {
    /// Enter the turn at its next boundary (`turn/steer`).
    Steer {
        text: String,
        image_paths: Vec<PathBuf>,
        reply: ConsoleReply,
    },
    /// Stop the turn now (`turn/interrupt`); it completes as `interrupted`.
    Interrupt { reply: ConsoleReply },
    /// Run a slash command inside the turn, as Codex's terminal does for the
    /// ones it allows mid-turn (`/goal clear`): the app-server request the
    /// terminal sends for it (`codex_slash`). A command that may start a model
    /// turn is refused with `turn_not_steerable` and waits for the turn's end.
    Command {
        command: crate::slash_input::SlashCommand,
        reply: ConsoleReply,
    },
}

struct ParkedTurnStart {
    config: CodexExecRunConfig,
    reply: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
}

enum CodexConsoleInputControl {
    Start(ParkedTurnStart),
    Close,
}

struct CodexConsoleInput {
    sender: mpsc::UnboundedSender<CodexConsoleInputControl>,
    next_turn: AsyncMutex<Option<CodexExecRunConfig>>,
    applied_settings: Arc<Mutex<crate::console_rpc::AppliedSettings>>,
}

impl CodexConsoleInput {
    async fn set_next_turn(&self, config: CodexExecRunConfig) {
        *self.next_turn.lock().await = Some(config);
    }
}

impl ConsoleInput for CodexConsoleInput {
    fn send_input<'a>(
        &'a self,
        text: &'a str,
        images: &'a [PathBuf],
    ) -> crate::console_lifecycle::InputFuture<'a> {
        Box::pin(async move {
            let mut config = self
                .next_turn
                .lock()
                .await
                .take()
                .context("Codex Console turn context was not queued")?;
            config.prompt = text.to_string();
            config.image_paths = images.to_vec();
            let (reply, outcome) = tokio::sync::oneshot::channel();
            self.sender
                .send(CodexConsoleInputControl::Start(ParkedTurnStart {
                    config,
                    reply,
                }))
                .map_err(|_| anyhow::anyhow!("Codex Console invocation is closed"))?;
            outcome
                .await
                .context("Codex Console invocation stopped before turn/start")?
                .map_err(anyhow::Error::msg)
        })
    }

    fn close_input(&self) -> crate::console_lifecycle::InputFuture<'_> {
        Box::pin(async move {
            let _ = self.sender.send(CodexConsoleInputControl::Close);
            Ok(())
        })
    }
}

fn codex_console_input_registry() -> &'static Mutex<HashMap<String, Arc<CodexConsoleInput>>> {
    static REGISTRY: LazyLock<Mutex<HashMap<String, Arc<CodexConsoleInput>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &REGISTRY
}

/// The live Codex Console invocation of each Longhouse session, by session id.
///
/// The provider thread id is how a later turn normally finds its live worker,
/// but a turn can arrive without one (the host had not yet recorded the
/// binding) or under one this worker does not answer to. Such a turn used to
/// start a second worker, which then failed on this session's conversation
/// lock: "already has an active Longhouse owner on this machine". The session
/// is the identity a worker holds that lock under, so it is the key a turn
/// falls back to.
fn codex_session_invocations() -> &'static Mutex<HashMap<String, String>> {
    static REGISTRY: LazyLock<Mutex<HashMap<String, String>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &REGISTRY
}

/// Holds a session's entry in [`codex_session_invocations`] for one invocation.
struct CodexSessionInvocation {
    session_id: String,
    launch_id: String,
}

impl CodexSessionInvocation {
    fn register(session_id: &str, launch_id: &str) -> Self {
        if let Ok(mut registry) = codex_session_invocations().lock() {
            registry.insert(session_id.to_string(), launch_id.to_string());
        }
        Self {
            session_id: session_id.to_string(),
            launch_id: launch_id.to_string(),
        }
    }
}

impl Drop for CodexSessionInvocation {
    fn drop(&mut self) {
        if let Ok(mut registry) = codex_session_invocations().lock() {
            if registry.get(&self.session_id) == Some(&self.launch_id) {
                registry.remove(&self.session_id);
            }
        }
    }
}

fn codex_session_invocation(session_id: &str) -> Option<Arc<ConsoleInvocation>> {
    let launch_id = codex_session_invocations()
        .lock()
        .ok()?
        .get(session_id)
        .cloned()?;
    crate::console_lifecycle::lookup_launch(&launch_id)
}

fn codex_console_input(launch_id: &str) -> Option<Arc<CodexConsoleInput>> {
    codex_console_input_registry()
        .lock()
        .ok()?
        .get(launch_id)
        .cloned()
}

/// The turn ended because Longhouse interrupted it: a cancellation, not a failure.
#[derive(Debug)]
struct CodexTurnInterrupted;

impl std::fmt::Display for CodexTurnInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex turn interrupted from Longhouse")
    }
}

impl std::error::Error for CodexTurnInterrupted {}

/// Codex explicitly refused a JSON-RPC prompt request (e.g. `turn/start` or a
/// slash command) with an error response, proving the turn was not accepted.
#[derive(Debug)]
struct CodexRpcRefusal {
    message: String,
}

impl std::fmt::Display for CodexRpcRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodexRpcRefusal {}

/// Running Codex Console turns that can take a steer, by Longhouse run id.
/// Registered once `turn/start` returns the provider turn id and removed when
/// the turn loop exits, so a run the daemon recovered after a restart (no live
/// app-server connection) is correctly not steerable.
fn console_steer_registry() -> &'static Mutex<HashMap<String, mpsc::UnboundedSender<ConsoleControl>>>
{
    static REGISTRY: OnceLock<Mutex<HashMap<String, mpsc::UnboundedSender<ConsoleControl>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ConsoleSteerRegistration(String);

impl Drop for ConsoleSteerRegistration {
    fn drop(&mut self) {
        if let Ok(mut registry) = console_steer_registry().lock() {
            registry.remove(&self.0);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Starting,
    WaitingForWriter,
    Cancelled,
}

/// Console turns that have begun but have no control channel yet: from the
/// moment the run is accepted until `turn/start` returns the provider turn id.
/// The user already sees such a turn running, so a Stop or steer that arrives in
/// this window waits for the channel instead of being told the turn is not
/// there.
fn console_starting_registry() -> &'static Mutex<HashMap<String, Startup>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Startup>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ConsoleStartingGuard(String);

impl ConsoleStartingGuard {
    fn new(run_id: &str) -> Self {
        if let Ok(mut starting) = console_starting_registry().lock() {
            starting.insert(run_id.to_string(), Startup::Starting);
        }
        Self(run_id.to_string())
    }
}

impl Drop for ConsoleStartingGuard {
    fn drop(&mut self) {
        if let Ok(mut starting) = console_starting_registry().lock() {
            starting.remove(&self.0);
        }
    }
}

/// How often, and how many times, a Stop that Codex answers "no active turn" is
/// re-sent while the turn is still running on our side.
const CONSOLE_STOP_RETRY: Duration = Duration::from_millis(200);
const CONSOLE_STOP_ATTEMPTS: u32 = 25;

/// Longest a Stop or steer waits for a starting turn to register. The window is
/// the worker lease plus the `turn/start` round trip, which a loaded machine or
/// a slow provider login stretches; past it the turn is not coming up and the
/// caller is told so. The same bound as every Console adapter's steer.
const CONSOLE_START_GRACE: Duration = crate::console_adapter::STEER_START_GRACE;

/// Enter the running Codex Console turn for `run_id` with `text`, through the
/// same app-server connection that started it (`turn/steer`, the Helm path).
/// `Err("turn_not_steerable")` means no turn of that run is running here.
pub async fn steer_codex_console_turn(
    run_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<(), String> {
    console_control(run_id, |reply| ConsoleControl::Steer {
        text: text.to_string(),
        image_paths: image_paths.to_vec(),
        reply,
    })
    .await
}

/// Run `command` inside the running Codex Console turn for `run_id`, on the
/// connection that started it. Only a command Codex runs without starting a
/// model turn goes in; any other is refused with `turn_not_steerable`.
pub async fn run_codex_console_command(
    run_id: &str,
    command: crate::slash_input::SlashCommand,
) -> std::result::Result<(), String> {
    console_control(run_id, |reply| ConsoleControl::Command { command, reply }).await
}

/// Stop the running Codex Console turn for `run_id` (`turn/interrupt` on its
/// live connection); the run then settles as cancelled.
pub async fn interrupt_codex_console_turn(run_id: &str) -> std::result::Result<(), String> {
    if let Ok(mut starts) = console_starting_registry().lock() {
        if let Some(phase) = starts.get_mut(run_id) {
            if *phase != Startup::Starting {
                *phase = Startup::Cancelled;
                return Ok(());
            }
        }
    }
    // For a moment after `turn/start` acknowledges, Codex can still answer "no
    // active turn" to a Stop that is already registered, so a Stop sent right
    // then is retried briefly. If the turn ended in the meantime the Stop is
    // satisfied: a turn that is over is a turn that stopped.
    let mut refused_early = false;
    for _ in 0..CONSOLE_STOP_ATTEMPTS {
        // A run that answered once was registered: gone now, it has ended.
        let grace = if refused_early {
            Duration::ZERO
        } else {
            CONSOLE_START_GRACE
        };
        match console_control_within(run_id, grace, |reply| ConsoleControl::Interrupt { reply })
            .await
        {
            Err(reason) if reason.contains("no active turn") => refused_early = true,
            Err(reason) if refused_early && reason == "turn_not_steerable" => return Ok(()),
            other => return other,
        }
        tokio::time::sleep(CONSOLE_STOP_RETRY).await;
    }
    Err("turn_not_steerable".to_string())
}

async fn console_control(
    run_id: &str,
    control: impl FnOnce(ConsoleReply) -> ConsoleControl,
) -> std::result::Result<(), String> {
    console_control_within(run_id, CONSOLE_START_GRACE, control).await
}

/// The control channel of `run_id`'s running turn, waiting up to `grace` for one
/// that is not registered yet. Only a run this machine recorded as ended is
/// refused at once.
///
/// A run that is neither registered nor starting used to be refused at once,
/// as if it had ended. But the host serves a turn as running before every
/// path here has registered it (the turn start and the steer travel as two
/// commands, and the host acts on the first one's reply), so a steer sent in
/// the first seconds of a turn was told the turn was not there, and the
/// person saw "Not delivered" for a turn they could watch running (self-host
/// stranger run, 2026-12-08). Waiting costs a refused steer `grace`; the
/// steer that would have been lost is delivered.
async fn console_sender(
    run_id: &str,
    grace: Duration,
) -> std::result::Result<mpsc::UnboundedSender<ConsoleControl>, String> {
    let started = std::time::Instant::now();
    let deadline = started + grace;
    loop {
        if let Some(sender) = console_steer_registry()
            .lock()
            .map_err(|_| "console control registry poisoned".to_string())?
            .get(run_id)
            .cloned()
        {
            return Ok(sender);
        }
        let starting = console_starting_registry()
            .lock()
            .map_err(|_| "console control registry poisoned".to_string())?
            .contains_key(run_id);
        if std::time::Instant::now() >= deadline
            || (!starting && console_run_gone(run_id, started.elapsed()))
        {
            return Err("turn_not_steerable".to_string());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Whether `run_id`'s turn is not coming here: this machine recorded it as
/// over (its claim is settled), or has not claimed it `waited` into the wait,
/// past `STEER_CLAIM_GRACE` (the engine claims a run within milliseconds of
/// its turn start, which the host sends first).
fn console_run_gone(run_id: &str, waited: Duration) -> bool {
    match crate::turn_claims::default_registry().and_then(|registry| registry.peek(run_id)) {
        Ok(Some(claim)) => {
            claim.state == "terminal" || claim.state == "failed" || claim.terminal_event.is_some()
        }
        Ok(None) => waited >= crate::console_adapter::steer_claim_grace(),
        Err(_) => false,
    }
}

async fn console_control_within(
    run_id: &str,
    grace: Duration,
    control: impl FnOnce(ConsoleReply) -> ConsoleControl,
) -> std::result::Result<(), String> {
    let sender = console_sender(run_id, grace).await?;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    sender
        .send(control(reply))
        .map_err(|_| "turn_not_steerable".to_string())?;
    match tokio::time::timeout(Duration::from_secs(15), outcome).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("turn_not_steerable".to_string()),
        Err(_) => Err("steer_outcome_unknown".to_string()),
    }
}

// A worker multiplexes the parent and its subagents. Server requests still
// require a reply, but only notifications for this thread drive its turn.
fn foreign_notification(value: &Value, owner: Option<&str>) -> bool {
    owner.is_some_and(|owner| {
        value.get("method").is_some()
            && value.get("id").is_none()
            && value["params"]["threadId"]
                .as_str()
                .is_some_and(|id| id != owner)
    })
}

struct AppServerRpc {
    owner_thread: Option<String>,
    fifo_path: PathBuf,
    stdout: std::fs::File,
    stdout_path: PathBuf,
    read_offset: u64,
    last_message_start_offset: u64,
    pending_bytes: Vec<u8>,
    // A wake binding can win while the parked reader is receiving a frame.
    // Give that frame to the bound turn without advancing its checkpoint.
    held_frame: Option<Value>,
    checkpoint_run_id: Option<String>,
    checkpoint_barrier: Option<(u64, u64)>,
    ids: RequestIds,
    seq: u64,
    /// The worker's process group, including after adoption. The reader
    /// waits on a file, so only the group says whether anyone will write more.
    process_group: Option<i32>,
}

/// The Codex app-server died before it finished the turn (killed, crashed):
/// its output file ended with nothing more to come.
#[derive(Debug)]
struct CodexAppServerExited;

impl std::fmt::Display for CodexAppServerExited {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Codex app-server exited before the turn ended")
    }
}

impl std::error::Error for CodexAppServerExited {}

struct InitializedCodexWorker {
    child: Child,
    rpc: AppServerRpc,
    run_dir: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    fifo_path: PathBuf,
    pid: Option<u32>,
    pgid: Option<i32>,
    argv: Vec<String>,
    ready_at: std::time::Instant,
}

struct CodexConsoleWorkerPool {
    workers: Vec<InitializedCodexWorker>,
    spawning: usize,
    /// When the in-flight prewarm reserved its slot. A turn waits on a spawn
    /// only while it is younger than the prewarm's own budget; an older one is
    /// a counter that was never released, and must not block every turn.
    spawn_started_at: Option<std::time::Instant>,
    active_process_groups: HashMap<u32, (i32, Option<Arc<str>>)>,
    shutting_down: bool,
    spawn_finished: Arc<tokio::sync::Notify>,
    active_finished: Arc<tokio::sync::Notify>,
}

impl Default for CodexConsoleWorkerPool {
    fn default() -> Self {
        Self {
            workers: Vec::new(),
            spawning: 0,
            spawn_started_at: None,
            active_process_groups: HashMap::new(),
            shutting_down: false,
            spawn_finished: Arc::new(tokio::sync::Notify::new()),
            active_finished: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl CodexConsoleWorkerPool {
    fn reserve_spawn_slot(&mut self) -> bool {
        if self.shutting_down || self.workers.len() + self.spawning >= CONSOLE_WARM_POOL_TARGET {
            return false;
        }
        self.spawning += 1;
        self.spawn_started_at = Some(std::time::Instant::now());
        true
    }

    fn prewarm_in_flight(&self) -> bool {
        self.spawning > 0
            && self.spawn_started_at.is_none_or(|started| {
                started.elapsed() < PREWARM_INITIALIZE_BUDGET + Duration::from_secs(10)
            })
    }
}

static CODEX_CONSOLE_WORKER_POOL: OnceLock<tokio::sync::Mutex<CodexConsoleWorkerPool>> =
    OnceLock::new();

fn console_worker_pool() -> &'static tokio::sync::Mutex<CodexConsoleWorkerPool> {
    CODEX_CONSOLE_WORKER_POOL.get_or_init(Default::default)
}

#[derive(Default)]
struct AppServerProjection {
    item_text: BTreeMap<String, String>,
    item_seq: BTreeMap<String, u64>,
    tool_command: BTreeMap<String, String>,
    tool_output: BTreeMap<String, String>,
    tool_seq: BTreeMap<String, u64>,
    active_commands: BTreeMap<String, String>,
    // These are independent: a thread can be momentarily idle between goal turns.
    goal_active: bool,
    thread_active: bool,
    active_turn: Option<String>,
    last_completed: Option<String>,
    transcript_seq: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum ProjectedAppServerEvent {
    Phase {
        phase: &'static str,
        tool_name: Option<String>,
    },
    AssistantItem {
        item_id: String,
        item_seq: u64,
        seq: u64,
        delta: String,
        text: String,
        completed: bool,
    },
    ToolItem {
        item_id: String,
        /// The tool's real name (`shell`, `spawn_agent`, an MCP tool); the host derives the preview kind from it.
        tool_name: String,
        command: String,
        output: String,
        status: String,
        seq: u64,
        completed: bool,
    },
}

/// The short tool token the activity axis displays, never the command itself.
///
/// `RuntimeEventIngest.tool_name` caps at 128 characters and the UI renders this
/// as a name ("Using shell"), so a shell command belongs in the tool item's
/// payload rather than here. The Helm bridge already maps these item types the
/// same way (`codex_bridge.rs::tracked_item_tool_name`); Console sending the raw
/// command was drift, and it 422'd every batch a long command rode in.
fn app_server_tool_token(item_type: &str, params: &Value) -> String {
    match item_type {
        "commandExecution" => "shell".to_string(),
        "fileChange" => "edit".to_string(),
        "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall" => {
            json_string(params, &["item", "tool"]).unwrap_or_else(|| item_type.to_string())
        }
        other => other.to_string(),
    }
}

impl AppServerProjection {
    fn apply(&mut self, event: &Value) -> Vec<ProjectedAppServerEvent> {
        let method = event.get("method").and_then(Value::as_str).unwrap_or("");
        let params = event.get("params").unwrap_or(&Value::Null);
        match method {
            "thread/goal/updated" => {
                self.goal_active = !matches!(
                    params["goal"]["status"].as_str(),
                    Some(
                        "complete"
                            | "paused"
                            | "blocked"
                            | "budgetLimited"
                            | "budget_limited"
                            | "usageLimited"
                            | "usage_limited"
                    )
                );
            }
            "thread/goal/cleared" => self.goal_active = false,
            "thread/status/changed" => {
                self.thread_active = !matches!(
                    params["status"]["type"].as_str(),
                    Some("idle" | "notLoaded" | "systemError")
                )
            }
            "turn/started" => {
                if let Some(id) = json_string(params, &["turn", "id"]) {
                    if self.last_completed.as_ref() != Some(&id) {
                        self.active_turn = Some(id);
                    }
                }
            }
            "turn/completed" => {
                if let Some(id) = json_string(params, &["turn", "id"]) {
                    if self.active_turn.as_ref() == Some(&id) {
                        self.active_turn = None;
                    }
                    self.last_completed = Some(id);
                }
            }
            _ => {}
        }
        match method {
            "item/agentMessage/delta" => {
                let Some(item_id) = params.get("itemId").and_then(Value::as_str) else {
                    return Vec::new();
                };
                let Some(delta) = params.get("delta").and_then(Value::as_str) else {
                    return Vec::new();
                };
                let text = self.item_text.entry(item_id.to_string()).or_default();
                text.push_str(delta);
                let text = text.clone();
                let item_seq = self.item_seq.entry(item_id.to_string()).or_default();
                *item_seq += 1;
                self.transcript_seq += 1;
                vec![ProjectedAppServerEvent::AssistantItem {
                    item_id: item_id.to_string(),
                    item_seq: *item_seq,
                    seq: self.transcript_seq,
                    delta: delta.to_string(),
                    text,
                    completed: false,
                }]
            }
            "item/started"
                if json_string(params, &["item", "type"]).as_deref()
                    == Some("commandExecution") =>
            {
                let item_id = json_string(params, &["item", "id"])
                    .unwrap_or_else(|| "unknown-tool".to_string());
                let command = json_string(params, &["item", "command"]).unwrap_or_default();
                self.tool_command.insert(item_id.clone(), command.clone());
                self.tool_seq.insert(item_id.clone(), 1);
                self.active_commands
                    .insert(item_id.clone(), command.clone());
                vec![
                    // `running` is the managed phase contract's name for tool
                    // execution (see config/managed_phase_contract.json), and the
                    // Helm bridge already speaks it. Console used to emit `tool`,
                    // which no server vocabulary knows: it carried no freshness
                    // window and projected to activity `unknown`, so a Console run
                    // went dark after its opening `thinking` fact expired.
                    //
                    // `tool_name` is a short token, not the command. The wire
                    // field caps at 128 chars (`RuntimeEventIngest.tool_name`),
                    // so sending the command 422'd the whole coalesced batch
                    // whenever it ran long — taking every event batched with it.
                    // The command still travels in the tool item's payload.
                    ProjectedAppServerEvent::Phase {
                        phase: "running",
                        tool_name: Some(app_server_tool_token("commandExecution", params)),
                    },
                    ProjectedAppServerEvent::ToolItem {
                        item_id,
                        tool_name: "shell".to_string(),
                        command,
                        output: String::new(),
                        status: "inProgress".to_string(),
                        seq: 1,
                        completed: false,
                    },
                ]
            }
            "item/commandExecution/outputDelta" => {
                let Some(item_id) = params.get("itemId").and_then(Value::as_str) else {
                    return Vec::new();
                };
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                let output = self.tool_output.entry(item_id.to_string()).or_default();
                output.push_str(delta);
                if output.len() > 4 * 1024 {
                    let tail = bounded_output_tail(output);
                    *output = tail;
                }
                let seq = self.tool_seq.entry(item_id.to_string()).or_default();
                *seq += 1;
                vec![ProjectedAppServerEvent::ToolItem {
                    item_id: item_id.to_string(),
                    tool_name: "shell".to_string(),
                    command: self.tool_command.get(item_id).cloned().unwrap_or_default(),
                    output: output.clone(),
                    status: "inProgress".to_string(),
                    seq: *seq,
                    completed: false,
                }]
            }
            "item/completed"
                if json_string(params, &["item", "type"]).as_deref()
                    == Some("commandExecution") =>
            {
                let item_id = json_string(params, &["item", "id"])
                    .unwrap_or_else(|| "unknown-tool".to_string());
                let command = json_string(params, &["item", "command"])
                    .or_else(|| self.tool_command.get(&item_id).cloned())
                    .unwrap_or_default();
                let output = json_string(params, &["item", "aggregatedOutput"])
                    .or_else(|| self.tool_output.get(&item_id).cloned())
                    .unwrap_or_default();
                let status = json_string(params, &["item", "status"])
                    .unwrap_or_else(|| "completed".to_string());
                self.active_commands.remove(&item_id);
                let seq = self.tool_seq.entry(item_id.clone()).or_default();
                *seq += 1;
                let seq = *seq;
                let projected = ProjectedAppServerEvent::ToolItem {
                    item_id: item_id.clone(),
                    tool_name: "shell".to_string(),
                    command,
                    output,
                    status,
                    seq,
                    completed: true,
                };
                self.tool_command.remove(&item_id);
                self.tool_output.remove(&item_id);
                self.tool_seq.remove(&item_id);
                vec![projected]
            }
            "item/completed"
                if matches!(
                    json_string(params, &["item", "type"]).as_deref(),
                    Some("agentMessage" | "assistantMessage")
                ) =>
            {
                let Some(item_id) = json_string(params, &["item", "id"]).or_else(|| {
                    params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }) else {
                    return Vec::new();
                };
                let text = self
                    .item_text
                    .get(&item_id)
                    .cloned()
                    .or_else(|| json_string(params, &["item", "text"]))
                    .or_else(|| {
                        let parts: Vec<&str> = params
                            .get("item")?
                            .get("content")?
                            .as_array()?
                            .iter()
                            .filter_map(|part| {
                                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                                if kind.is_empty()
                                    || kind == "Text"
                                    || kind == "text"
                                    || kind == "output_text"
                                {
                                    part.get("text").and_then(Value::as_str)
                                } else {
                                    None
                                }
                            })
                            .filter(|s| !s.trim().is_empty())
                            .collect();
                        (!parts.is_empty()).then(|| parts.join("\n"))
                    });
                let Some(text) = text else {
                    self.item_text.remove(&item_id);
                    self.item_seq.remove(&item_id);
                    return Vec::new();
                };
                let item_seq = {
                    let item_seq = self.item_seq.entry(item_id.clone()).or_default();
                    *item_seq += 1;
                    *item_seq
                };
                self.transcript_seq += 1;
                let projected = ProjectedAppServerEvent::AssistantItem {
                    item_id: item_id.clone(),
                    item_seq,
                    seq: self.transcript_seq,
                    delta: String::new(),
                    text,
                    completed: true,
                };
                self.item_text.remove(&item_id);
                self.item_seq.remove(&item_id);
                vec![projected]
            }
            "item/started" | "item/completed"
                if params
                    .get("item")
                    .and_then(crate::codex_live_kinds::live_tool_item)
                    .is_some() =>
            {
                // A tool that is not a shell command (a subagent, an MCP call, a file edit): the same live
                // item, under the tool's own name.
                let Some(item) = params.get("item") else {
                    return Vec::new();
                };
                let Some(tool) = crate::codex_live_kinds::live_tool_item(item) else {
                    return Vec::new();
                };
                let completed = method == "item/completed";
                let seq = self.tool_seq.entry(tool.item_id.clone()).or_default();
                *seq += 1;
                let seq = *seq;
                let mut events = Vec::new();
                if completed {
                    self.tool_seq.remove(&tool.item_id);
                } else {
                    let item_type = json_string(params, &["item", "type"]).unwrap_or_default();
                    events.push(ProjectedAppServerEvent::Phase {
                        phase: "running",
                        tool_name: Some(app_server_tool_token(&item_type, params)),
                    });
                }
                events.push(ProjectedAppServerEvent::ToolItem {
                    status: json_string(params, &["item", "status"]).unwrap_or_else(|| {
                        if completed { "completed" } else { "inProgress" }.to_string()
                    }),
                    output: if completed {
                        crate::codex_live_kinds::item_output(item).unwrap_or_default()
                    } else {
                        String::new()
                    },
                    item_id: tool.item_id,
                    tool_name: tool.name,
                    command: tool.summary,
                    seq,
                    completed,
                });
                events
            }
            // Codex states a compaction as an item of its own: started when the
            // turn begins waiting on the summary, completed when it lands.
            "item/started" | "item/completed"
                if json_string(params, &["item", "type"]).as_deref()
                    == Some("contextCompaction") =>
            {
                vec![ProjectedAppServerEvent::Phase {
                    phase: if method == "item/started" {
                        crate::managed_phase_contract::PHASE_COMPACTING
                    } else {
                        crate::managed_phase_contract::PHASE_THINKING
                    },
                    tool_name: None,
                }]
            }
            "turn/started" => vec![ProjectedAppServerEvent::Phase {
                phase: "thinking",
                tool_name: None,
            }],
            _ => Vec::new(),
        }
    }
}

fn bounded_output_tail(output: &str) -> String {
    bounded_output_tail_with_limits(output, 4 * 1024, 40)
}

fn bounded_output_tail_with_limits(output: &str, max_bytes: usize, max_lines: usize) -> String {
    if max_bytes == 0 || max_lines == 0 {
        return String::new();
    }
    let mut byte_start = output.len().saturating_sub(max_bytes);
    while !output.is_char_boundary(byte_start) {
        byte_start += 1;
    }
    let mut end = output.len();
    if end > byte_start && output.as_bytes()[end - 1] == b'\n' {
        end -= 1;
    }
    let tail = &output[byte_start..end];
    let mut line_start = 0;
    let mut lines = 0;
    for (index, byte) in tail.bytes().enumerate().rev() {
        if byte == b'\n' {
            lines += 1;
            if lines == max_lines {
                line_start = index + 1;
                break;
            }
        }
    }
    output[byte_start + line_start..].to_string()
}

fn pending_command_items(projection: &AppServerProjection, response: &Value) -> Vec<PendingItem> {
    let mut items = BTreeMap::new();
    for (id, command) in &projection.active_commands {
        items.insert(
            id.clone(),
            PendingItem {
                id: id.clone(),
                kind: "shell".to_string(),
                status: "running".to_string(),
                description: Some(command.clone()),
                ..Default::default()
            },
        );
    }
    if let Some(terminals) = response.get("data").and_then(Value::as_array) {
        for terminal in terminals {
            let Some(id) = terminal.get("itemId").and_then(Value::as_str) else {
                continue;
            };
            let command = terminal
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            items.insert(
                id.to_string(),
                PendingItem {
                    id: id.to_string(),
                    kind: "shell".to_string(),
                    status: "running".to_string(),
                    description: Some(command.to_string()),
                    ..Default::default()
                },
            );
        }
    }
    items.into_values().collect()
}

#[derive(Clone, Debug)]
pub struct CodexExecRunConfig {
    pub session_id: String,
    pub run_id: String,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub client_request_id: Option<String>,
    pub origin: String,
    pub wake_id: Option<String>,
    pub invocation_id: Option<String>,
    pub cwd: PathBuf,
    pub api_url: String,
    pub api_token: String,
    pub codex_bin: String,
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub prompt: String,
    /// Staged image files for this turn, sent as `localImage` items ahead of
    /// the prompt text (same shape the Helm bridge sends).
    pub image_paths: Vec<PathBuf>,
    pub launch_actor: Option<String>,
    pub launch_surface: Option<String>,
    pub resume_thread_id: Option<String>,
    /// Parent thread to fork from on this turn. Distinct from
    /// `resume_thread_id` because the two mean opposite things to the provider:
    /// a resume continues one thread, a fork produces a second one. Conflating
    /// them is how the first branching design ended up appending two
    /// conversations to a single rollout.
    pub fork_thread_id: Option<String>,
    /// Temporary staged parent rollout handle under `$CODEX_HOME/sessions/.longhouse-fork-stage/`
    /// for cross-device native fork. Holds the per-parent flock and unlinks immediately
    /// once `thread/fork` finishes (or on drop if launch fails early).
    pub fork_staged_rollout: Option<Arc<crate::fork_staging::StagedParentTranscript>>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
    /// Where the completion wake goes. `None` is the socket the daemon
    /// listens on (`$LONGHOUSE_HOME/agent/transcript-wake.sock`); tests pass a
    /// private path so a wake cannot reach another test's listener.
    pub transcript_wake_socket: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct CodexExecRunSummary {
    pub session_id: String,
    pub run_id: String,
    pub pid: Option<u32>,
    pub process_group_id: Option<i32>,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct CodexExecRuntimeSink {
    // A late terminal must use the pump's outbox even after a test restores LONGHOUSE_HOME.
    outbox_dir: PathBuf,
    // One sink per turn, including when the app-server stays warm.
    input_marker: Arc<std::sync::OnceLock<(PathBuf, u64, String)>>,
    session_id: String,
    run_id: String,
    thread_id: Option<String>,
    turn_id: Option<String>,
    client_request_id: Option<String>,
    machine_name: String,
    local_db_path: Option<PathBuf>,
    transcript_wake_socket: Option<PathBuf>,
    event_tx: mpsc::Sender<Vec<Value>>,
    critical_event_tx: mpsc::Sender<Vec<Value>>,
    queued_events: Arc<AtomicUsize>,
}

pub fn codex_exec_args(config: &CodexExecRunConfig) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-c"),
        OsString::from(crate::codex_config::DISABLE_UPDATE_CHECK),
    ];
    if let Some(approval_policy) = normalized_optional(&config.approval_policy) {
        args.push(OsString::from("-c"));
        args.push(OsString::from(crate::codex_config::string_override(
            "approval_policy",
            &approval_policy,
        )));
    }
    if let Some(sandbox) = normalized_optional(&config.sandbox) {
        args.push(OsString::from("-s"));
        args.push(OsString::from(sandbox));
    }
    args.push(OsString::from("app-server"));
    args.push(OsString::from("--listen"));
    args.push(OsString::from("stdio://"));
    args
}

fn warm_pool_compatible(config: &CodexExecRunConfig) -> bool {
    config.codex_bin == DEFAULT_CODEX_BIN
        && config.fork_thread_id.is_none()
        && config.fork_staged_rollout.is_none()
        && normalized_optional(&config.approval_policy).as_deref()
            == Some(DEFAULT_CONSOLE_APPROVAL_POLICY)
        && normalized_optional(&config.sandbox).as_deref() == Some(DEFAULT_CONSOLE_SANDBOX)
}

// The stock app-server's read/write FIFO survives its parent by design.
// A SIGKILL also strands the one anonymous spare. Its directory is atomically
// moved OUT of workers/ before any thread can be opened. Never look for, or
// signal, a session worker through this path.
#[derive(serde::Deserialize, Serialize)]
struct IdleWorker {
    owner: u32,
    pid: u32,
    boot: String,
    start: String,
}

fn record_idle_worker(dir: &Path, pid: u32) -> Result<()> {
    let worker = IdleWorker {
        owner: std::process::id(),
        pid,
        boot: crate::heartbeat::machine_boot_id().context("missing boot id")?,
        start: crate::turn_claims::process_start_time_for_pid(Some(pid))
            .context("missing worker start time")?,
    };
    serde_json::to_writer(private_codex_output_file(&dir.join("idle.json"))?, &worker)?;
    Ok(())
}

async fn reap_abandoned_spares(
    dir: &Path,
    facts: &HashMap<u32, crate::process_identity::ProcessFact>,
    claimed: &HashSet<u32>,
) {
    let (Ok(dirs), Some(boot)) = (std::fs::read_dir(dir), crate::heartbeat::machine_boot_id())
    else {
        return;
    };
    for entry in dirs.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_dir())
            || uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
        {
            continue;
        }
        let path = entry.path().join("idle.json");
        let Some(idle) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<IdleWorker>(&b).ok())
        else {
            continue;
        };
        if idle.owner == std::process::id()
            || facts.contains_key(&idle.owner)
            || idle.boot != boot
            || idle.pid <= 1
            || claimed.contains(&idle.pid)
        {
            continue;
        }
        let Some(fact) = facts.get(&idle.pid) else {
            continue;
        };
        let Some(pgid) = crate::process_group::leader_group_for(idle.pid) else {
            continue;
        };
        if fact.lstart.trim() != idle.start.trim()
            || !crate::process_identity::command_contains_basename(&fact.command, "codex")
            || !fact.command.contains("app-server")
            || !path.is_file()
        {
            continue;
        }
        // Recheck the live identity after reading the startup inventory.
        if crate::turn_claims::process_start_time_for_pid(Some(idle.pid)).as_deref()
            == Some(&idle.start)
        {
            let outcome =
                crate::process_group::shutdown_group(pgid, crate::process_group::DEFAULT_GRACE)
                    .await;
            if outcome.is_gone() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

pub async fn prewarm_codex_console_workers() {
    {
        let mut pool = console_worker_pool().lock().await;
        if !pool.reserve_spawn_slot() {
            return;
        }
    }
    let neutral_cwd = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let result = spawn_initialized_codex_worker(
        DEFAULT_CODEX_BIN,
        Some(DEFAULT_CONSOLE_APPROVAL_POLICY),
        Some(DEFAULT_CONSOLE_SANDBOX),
        &neutral_cwd,
        None,
        None,
        None,
        None,
        PREWARM_INITIALIZE_BUDGET,
    )
    .await;
    let mut pool = console_worker_pool().lock().await;
    pool.spawning = pool.spawning.saturating_sub(1);
    if pool.spawning == 0 {
        pool.spawn_started_at = None;
    }
    let spawn_finished = pool.spawn_finished.clone();
    let mut discard = None;
    match result {
        Ok(worker) if !pool.shutting_down && pool.workers.len() < CONSOLE_WARM_POOL_TARGET => {
            eprintln!(
                "[codex-exec] latency stage=warm_worker_ready pid={} pool_size={}",
                worker.pid.unwrap_or(0),
                pool.workers.len() + 1
            );
            pool.workers.push(worker);
        }
        Ok(worker) => discard = Some(worker),
        Err(err) => eprintln!(
            "[codex-exec] latency stage=warm_worker_miss reason=prewarm_failed error={err}"
        ),
    }
    drop(pool);
    if let Some(mut worker) = discard {
        eprintln!(
            "[codex-exec] latency stage=warm_worker_reaped pid={} reason=surplus",
            worker.pid.unwrap_or(0)
        );
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
    }
    spawn_finished.notify_waiters();
}

enum WarmLease {
    Worker(InitializedCodexWorker),
    /// Nothing warm and nothing starting: a cold start is the only way.
    Cold,
    /// The prewarm is still starting past the turn's budget.
    StillStarting,
}

/// Lease the warm worker, waiting until `deadline` for one the prewarm is
/// still starting rather than missing it and cold-starting a second.
async fn lease_warm_worker_by(deadline: tokio::time::Instant) -> WarmLease {
    loop {
        if let Some(worker) = lease_warm_worker().await {
            return WarmLease::Worker(worker);
        }
        let wait = {
            let pool = console_worker_pool().lock().await;
            if !pool.workers.is_empty() {
                // The prewarm finished between the lease and this lock.
                continue;
            }
            if pool.shutting_down || !pool.prewarm_in_flight() {
                return WarmLease::Cold;
            }
            let mut wait = Box::pin(pool.spawn_finished.clone().notified_owned());
            wait.as_mut().enable();
            wait
        };
        if tokio::time::timeout_at(deadline, wait).await.is_err() {
            eprintln!("[codex-exec] latency stage=warm_worker_miss reason=prewarm_still_starting");
            return WarmLease::StillStarting;
        }
    }
}

async fn lease_warm_worker() -> Option<InitializedCodexWorker> {
    let mut pool = console_worker_pool().lock().await;
    if pool.shutting_down {
        return None;
    }
    while let Some(mut worker) = pool.workers.pop() {
        if warm_worker_is_alive(&mut worker) {
            if let (Some(pid), Some(pgid)) = (worker.pid, worker.pgid) {
                pool.active_process_groups.insert(pid, (pgid, None));
            }
            return Some(worker);
        }
        eprintln!(
            "[codex-exec] latency stage=warm_worker_miss reason=worker_exited pid={}",
            worker.pid.unwrap_or(0)
        );
    }
    None
}

fn warm_worker_is_alive(worker: &mut InitializedCodexWorker) -> bool {
    worker.child.try_wait().ok().flatten().is_none()
}

async fn register_active_worker(worker: &InitializedCodexWorker, launch_id: &str) -> bool {
    let mut pool = console_worker_pool().lock().await;
    if pool.shutting_down {
        return false;
    }
    if let (Some(pid), Some(pgid)) = (worker.pid, worker.pgid) {
        pool.active_process_groups
            .insert(pid, (pgid, Some(Arc::from(launch_id))));
    }
    true
}
async fn register_recovered_worker(pid: u32, pgid: i32, launch_id: &str) -> bool {
    let mut pool = console_worker_pool().lock().await;
    if pool.shutting_down {
        return false;
    }
    pool.active_process_groups
        .insert(pid, (pgid, Some(Arc::from(launch_id))));
    true
}

async fn unregister_active_worker(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    let mut pool = console_worker_pool().lock().await;
    pool.active_process_groups.remove(&pid);
    pool.active_finished.notify_waiters();
}

fn ensure_codex_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Run directories are `codex-console/<session_id>/<run_id>`, and both ids
/// come from the Runtime Host: only a UUID may become a path component.
fn validate_run_path_ids(session_id: &str, run_id: &str) -> Result<()> {
    for (value, label) in [(session_id, "session_id"), (run_id, "run_id")] {
        uuid::Uuid::parse_str(value).with_context(|| format!("{label} must be a UUID"))?;
    }
    Ok(())
}

fn create_codex_worker_run_dir(session_id: Option<&str>, run_id: Option<&str>) -> Result<PathBuf> {
    let root = crate::config::get_agent_dir()?.join("codex-console");
    let (parent, name) = match (session_id, run_id) {
        (Some(session_id), Some(run_id)) => {
            validate_run_path_ids(session_id, run_id)?;
            (root.join(session_id), run_id.to_string())
        }
        _ => (root.join("workers"), uuid::Uuid::new_v4().to_string()),
    };
    ensure_codex_private_dir(&root)?;
    ensure_codex_private_dir(&parent)?;
    let run_dir = parent.join(name);
    std::fs::create_dir(&run_dir)
        .with_context(|| format!("creating Codex worker run directory {}", run_dir.display()))?;
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(run_dir)
}

fn codex_run_dir(config: &CodexExecRunConfig) -> Result<PathBuf> {
    validate_run_path_ids(&config.session_id, &config.run_id)?;
    Ok(crate::config::get_agent_dir()?
        .join("codex-console")
        .join(&config.session_id)
        .join(&config.run_id))
}

fn private_codex_output_file(path: &Path) -> Result<std::fs::File> {
    Ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}
impl InitializedCodexWorker {
    fn move_to_run_dir(&mut self, run_dir: &Path) -> Result<()> {
        if self.run_dir == run_dir {
            return Ok(());
        }
        let parent = run_dir
            .parent()
            .context("Codex run directory has no parent")?;
        ensure_codex_private_dir(parent)?;
        std::fs::rename(&self.run_dir, run_dir).with_context(|| {
            format!(
                "moving Codex worker files into run directory {}",
                run_dir.display()
            )
        })?;
        self.run_dir = run_dir.to_path_buf();
        self.stdout_path = run_dir.join("stdout.log");
        self.stderr_path = run_dir.join("stderr.log");
        self.fifo_path = run_dir.join(crate::console_rpc::RPC_STDIN);
        self.rpc.fifo_path = self.fifo_path.clone();
        self.rpc.stdout_path = self.stdout_path.clone();
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_initialized_codex_worker(
    codex_bin: &str,
    approval_policy: Option<&str>,
    sandbox: Option<&str>,
    process_cwd: &std::path::Path,
    session_id: Option<&str>,
    run_id: Option<&str>,
    launch_actor: Option<&str>,
    launch_surface: Option<&str>,
    initialize_budget: Duration,
) -> Result<InitializedCodexWorker> {
    let run_id = run_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("warm-{}", uuid::Uuid::new_v4()));
    let config = CodexExecRunConfig {
        session_id: session_id.unwrap_or("warm-anonymous").to_string(),
        run_id,
        thread_id: None,
        turn_id: None,
        client_request_id: None,
        origin: "user".to_string(),
        wake_id: None,
        invocation_id: None,
        cwd: process_cwd.to_path_buf(),
        api_url: String::new(),
        api_token: String::new(),
        codex_bin: codex_bin.to_string(),
        approval_policy: approval_policy.map(str::to_string),
        sandbox: sandbox.map(str::to_string),
        model: None,
        effort: None,
        prompt: String::new(),
        image_paths: Vec::new(),
        launch_actor: launch_actor.map(str::to_string),
        launch_surface: launch_surface.map(str::to_string),
        resume_thread_id: None,
        fork_thread_id: None,
        fork_staged_rollout: None,
        machine_name: String::new(),
        local_db_path: None,
        transcript_wake_socket: None,
    };
    let args = codex_exec_args(&config);
    let argv = std::iter::once(OsString::from(codex_bin))
        .chain(args.iter().cloned())
        .map(|item| item.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    let run_dir =
        create_codex_worker_run_dir(session_id, session_id.map(|_| config.run_id.as_str()))?;
    let stdout_path = run_dir.join("stdout.log");
    let stderr_path = run_dir.join("stderr.log");
    let stdout_file = private_codex_output_file(&stdout_path)?;
    let stderr_file = private_codex_output_file(&stderr_path)?;
    let stdout_reader = std::fs::File::open(&stdout_path)?;
    let fifo_path = run_dir.join(crate::console_rpc::RPC_STDIN);
    crate::console_rpc::create_fifo(&fifo_path)?;
    let fifo_c = std::ffi::CString::new(fifo_path.as_os_str().as_bytes())?;

    let mut command = crate::spawn_responsibility::tokio_provider_command(codex_bin);
    command
        .args(&args)
        .current_dir(process_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .kill_on_drop(false);
    let mut owned: Vec<(&str, &str)> = Vec::new();
    if let Some(actor) = launch_actor {
        owned.push(("LONGHOUSE_LAUNCH_ACTOR", actor));
    }
    if let Some(surface) = launch_surface {
        owned.push(("LONGHOUSE_LAUNCH_SURFACE", surface));
    }
    ManagedIdentity::new(ManagedProvider::Codex).apply(&mut command, &owned);
    if session_id.is_none() {
        command.env("LONGHOUSE_CONSOLE_WORKER", "1");
    }
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, move || {
        // SAFETY: runs in the forked child before exec; open/dup2/close only.
        unsafe { crate::console_rpc::adopt_fifo_as_stdin(&fifo_c) }
    });
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning `{codex_bin}` app-server worker"))?;
    let pid = child.id();
    let pgid = pid.and_then(|value| i32::try_from(value).ok());
    let mut rpc = AppServerRpc {
        owner_thread: None,
        fifo_path: fifo_path.clone(),
        stdout: stdout_reader,
        stdout_path: stdout_path.clone(),
        read_offset: 0,
        last_message_start_offset: 0,
        pending_bytes: Vec::new(),
        held_frame: None,
        checkpoint_run_id: None,
        checkpoint_barrier: None,
        ids: RequestIds::starting_at(1),
        seq: 0,
        process_group: pgid,
    };
    if let (None, Some(pid)) = (session_id, pid) {
        if let Err(error) = record_idle_worker(&run_dir, pid) {
            tracing::warn!(%error, "Could not record idle Codex worker for crash cleanup");
        }
    }
    let initialize_result = tokio::time::timeout(initialize_budget, async {
        let initialize_id = rpc.ids.allocate();
        rpc.write(&jsonrpc::request(
            initialize_id,
            "initialize",
            jsonrpc::initialize_params(
                "longhouse_console",
                "Longhouse Console",
                json!({ "experimentalApi": true }),
            ),
        ))
        .await?;
        loop {
            let value = rpc.next_value().await?;
            if jsonrpc::response_id(&value) == Some(initialize_id) {
                if let Some(error) = value.get("error") {
                    anyhow::bail!("Codex worker initialize failed: {error}");
                }
                break;
            }
            if jsonrpc::is_server_request(&value) {
                rpc.respond_to_server_request(&value).await?;
            }
        }
        rpc.notify("initialized", json!({})).await?;
        Ok::<(), anyhow::Error>(())
    })
    .await;
    if let Err(error) = initialize_result
        .map_err(|_| anyhow::anyhow!("Codex worker initialize timed out"))
        .and_then(|result| result)
    {
        let _ = shutdown_worker_process_group(&mut child, pgid).await;
        let _ = std::fs::remove_dir_all(&run_dir);
        return Err(error);
    }
    Ok(InitializedCodexWorker {
        child,
        rpc,
        run_dir,
        stdout_path,
        stderr_path,
        fifo_path,
        pid,
        pgid,
        argv,
        ready_at: std::time::Instant::now(),
    })
}

/// Get an initialized worker for a turn by `deadline`, the turn's one start
/// budget. A user is waiting: an in-flight prewarm gets the budget, and a cold
/// start happens only when nothing is starting. A second `codex` started
/// beside a slow prewarm competes with it for the same disk and fails the same
/// way, so say what is happening instead. A cold start after the prewarm failed
/// gets only what the wait left, so the turn-start reply still reaches the
/// Runtime Host inside its 10 s (`CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS`).
async fn start_console_worker_by(
    config: &CodexExecRunConfig,
    warm_compatible: bool,
    deadline: tokio::time::Instant,
) -> Result<(InitializedCodexWorker, bool)> {
    let lease = if warm_compatible {
        lease_warm_worker_by(deadline).await
    } else {
        WarmLease::Cold
    };
    match lease {
        WarmLease::Worker(worker) => Ok((worker, true)),
        WarmLease::StillStarting => anyhow::bail!(
            "Codex is still starting on this machine; its first start can take up to a minute while the machine is busy. Send again in a minute."
        ),
        WarmLease::Cold => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                anyhow::bail!("Codex could not start on this machine in time. Send again.");
            }
            let worker = spawn_initialized_codex_worker(
                &config.codex_bin,
                normalized_optional(&config.approval_policy).as_deref(),
                normalized_optional(&config.sandbox).as_deref(),
                &config.cwd,
                Some(&config.session_id),
                Some(&config.run_id),
                normalized_optional(&config.launch_actor).as_deref(),
                normalized_optional(&config.launch_surface).as_deref(),
                remaining,
            )
            .await?;
            Ok((worker, false))
        }
    }
}

struct CodexRuntimeTurn {
    sink: CodexExecRuntimeSink,
    event_pump: tokio::task::JoinHandle<()>,
}
struct CodexInvocationResume {
    claim: crate::turn_claims::TurnClaim,
    provider_thread_id: String,
    thread_path: Option<String>,
    active_turn_id: String,
    projection: AppServerProjection,
}

fn start_runtime_turn(config: &CodexExecRunConfig) -> Result<CodexRuntimeTurn> {
    let (event_tx, event_rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
    let (critical_event_tx, critical_event_rx) = mpsc::channel(EVENT_PUMP_CRITICAL_CAPACITY);
    let queued_events = Arc::new(AtomicUsize::new(0));
    let sink = CodexExecRuntimeSink {
        outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        input_marker: Default::default(),
        session_id: config.session_id.clone(),
        run_id: config.run_id.clone(),
        thread_id: config.thread_id.clone(),
        turn_id: config.turn_id.clone(),
        client_request_id: config.client_request_id.clone(),
        machine_name: config.machine_name.clone(),
        local_db_path: config.local_db_path.clone(),
        transcript_wake_socket: config.transcript_wake_socket.clone(),
        event_tx,
        critical_event_tx,
        queued_events: queued_events.clone(),
    };
    let event_pump = tokio::spawn(run_runtime_event_pump(
        config.api_url.clone(),
        config.api_token.clone(),
        config.session_id.clone(),
        config.run_id.clone(),
        event_rx,
        critical_event_rx,
        queued_events,
        sink.outbox_dir.clone(),
    ));
    Ok(CodexRuntimeTurn { sink, event_pump })
}

async fn finish_runtime_turn(runtime: CodexRuntimeTurn, session_id: &str, run_id: &str) {
    let CodexRuntimeTurn {
        sink,
        mut event_pump,
    } = runtime;
    drop(sink);
    match tokio::time::timeout(EVENT_PUMP_DRAIN_BUDGET, &mut event_pump).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => eprintln!("[codex-exec] runtime event pump join failed: {err}"),
        Err(_) => {
            event_pump.abort();
            eprintln!(
                "[codex-exec] runtime event pump drain timed out session={session_id} run={run_id}"
            );
        }
    }
}

fn turn_binding(config: &CodexExecRunConfig) -> TurnBinding {
    TurnBinding {
        run_id: config.run_id.clone(),
        turn_id: config.turn_id.clone(),
        client_request_id: config.client_request_id.clone(),
        origin: if config.origin == "wake" {
            TurnOrigin::Wake
        } else {
            TurnOrigin::User
        },
    }
}

fn record_codex_run(
    config: &CodexExecRunConfig,
    launch_id: &str,
    pid: u32,
    process_group_id: i32,
    provider_thread_id: Option<&str>,
    thread_path: Option<&str>,
    stdout_path: &Path,
    stderr_path: &Path,
    argv: &[String],
    adopted_parked_invocation: bool,
) -> Result<()> {
    let registry = crate::turn_claims::default_registry()?;
    let stdout_path = stdout_path.to_string_lossy();
    let stderr_path = stderr_path.to_string_lossy();
    let fifo_path = Path::new(stdout_path.as_ref())
        .with_file_name(crate::console_rpc::RPC_STDIN)
        .to_string_lossy()
        .into_owned();
    registry.mark_spawned_invocation(
        &config.run_id,
        pid,
        process_group_id,
        crate::turn_claims::process_start_time_for_pid(Some(pid)),
        CODEX_EXEC_ADAPTER,
        launch_id,
        provider_thread_id,
        &stdout_path,
        &stderr_path,
        json!({
            "argv": argv,
            "thread_path": thread_path,
            "rpc_stdin": fifo_path,
            "cwd": config.cwd.display().to_string(),
            "prompt_delivered": false,
        }),
    )?;
    registry.record_invocation_turn(&config.run_id, &config.origin, adopted_parked_invocation)?;
    Ok(())
}

async fn complete_codex_idle(
    invocation: &ConsoleInvocation,
    sink: &CodexExecRuntimeSink,
    outcome: IdleOutcome,
) {
    let _ = invocation.persist_pending_claim();
    if outcome.has_active_turn {
        let reason = outcome
            .signal
            .terminal_reason
            .as_deref()
            .unwrap_or(&outcome.signal.terminal_state);
        sink.post_terminal_with_reason(
            &outcome.signal.terminal_state,
            reason,
            outcome.signal.exit_code,
            outcome.signal.stderr,
            &invocation.launch_id,
            outcome.invocation_state,
            outcome.pending_count,
        )
        .await;
    }
    if outcome.invocation_state == InvocationState::Parked {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            if binding.run_id == sink.run_id {
                sink.post_delegation_snapshot(&invocation.launch_id, snapshot)
                    .await;
            }
        }
    }
    if outcome.invocation_state == InvocationState::Closed {
        let _ = invocation.close_input().await;
    }
}

pub async fn close_parked_codex_invocation(
    claim: &crate::turn_claims::TurnClaim,
    invocation: Arc<ConsoleInvocation>,
    machine_name: &str,
) -> Result<Option<crate::console_lifecycle::InvocationCloseOutcome>> {
    let outcome = crate::console_lifecycle::close_parked_invocation(
        &invocation,
        claim,
        machine_name,
        CODEX_EXEC_RUNTIME_SOURCE,
        crate::config::get_agent_runtime_events_outbox_dir(),
    )
    .await?;
    if let Some(outcome) = &outcome {
        if let Ok(mut inputs) = codex_console_input_registry().lock() {
            inputs.remove(&outcome.invocation_id);
        }
    }
    Ok(outcome)
}
pub async fn start_codex_exec_once(config: CodexExecRunConfig) -> Result<CodexExecRunSummary> {
    validate_run_path_ids(&config.session_id, &config.run_id)?;
    if config.origin == "wake" {
        let Some(invocation_id) = config.invocation_id.as_deref() else {
            return cancel_missing_codex_wake(config).await;
        };
        let Some(invocation) = crate::console_lifecycle::lookup_launch(invocation_id) else {
            return cancel_missing_codex_wake(config).await;
        };
        return bind_codex_wake_turn(config, invocation).await;
    }
    if config.origin == "user" && config.fork_thread_id.is_none() {
        // The live worker answers to its provider thread; a turn the host sent
        // without that id (or with one this worker does not hold) still belongs
        // to the session's own worker, never to a second one beside it.
        let invocation = config
            .resume_thread_id
            .as_deref()
            .and_then(|thread| crate::console_lifecycle::lookup("codex", thread))
            .or_else(|| codex_session_invocation(&config.session_id));
        if let Some(invocation) = invocation {
            if invocation.state() == InvocationState::Responding
                && invocation.pending_wake_id().is_none()
            {
                // The turn before this one is still settling (its result is
                // in, the worker is not parked yet): a message sent as a turn
                // ends lands here. Wait for the worker to park instead of
                // refusing the turn.
                wait_until_not_responding(&invocation, PARK_WAIT).await;
            }
            match invocation.state() {
                InvocationState::Parked => {
                    return adopt_parked_codex_turn(config, invocation).await;
                }
                InvocationState::Responding => {
                    let Some(wake_id) = invocation.pending_wake_id() else {
                        bail!("Codex Console invocation already has an active turn");
                    };
                    let mut config = config;
                    config.wake_id = Some(wake_id);
                    return bind_codex_wake_turn(config, invocation).await;
                }
                InvocationState::Closed => {
                    invocation.wait_stopped().await;
                    crate::console_lifecycle::unregister(&invocation.launch_id);
                }
            }
        }
    }
    start_new_codex_exec(config).await
}

/// Longest a new turn waits for the session's worker to park after its last
/// turn ended. The same bound a start waits for this machine's own previous
/// owner to release the conversation.
const PARK_WAIT: Duration = crate::conversation_lock::OWN_RELEASE_WAIT;

async fn wait_until_not_responding(invocation: &ConsoleInvocation, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    while invocation.state() == InvocationState::Responding
        && invocation.pending_wake_id().is_none()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_until_wake_finished(invocation: &ConsoleInvocation, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    while invocation.state() == InvocationState::Responding
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn start_new_codex_exec(config: CodexExecRunConfig) -> Result<CodexExecRunSummary> {
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "codex",
            &config.session_id,
            config.resume_thread_id.as_deref(),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let starting = ConsoleStartingGuard::new(&config.run_id);
    let warm_compatible = warm_pool_compatible(&config);
    let (mut worker, warm_hit) = start_console_worker_by(
        &config,
        warm_compatible,
        tokio::time::Instant::now() + TURN_INITIALIZE_BUDGET,
    )
    .await?;
    let target_run_dir = match codex_run_dir(&config) {
        Ok(path) => path,
        Err(error) => {
            let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
            unregister_active_worker(worker.pid).await;
            return Err(error);
        }
    };
    if let Err(error) = worker.move_to_run_dir(&target_run_dir) {
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        unregister_active_worker(worker.pid).await;
        return Err(error);
    }
    let launch_id = uuid::Uuid::new_v4().to_string();
    let Some(pid) = worker.pid else {
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        unregister_active_worker(worker.pid).await;
        anyhow::bail!("Codex Console worker has no process id");
    };
    let Some(process_group_id) = worker.pgid else {
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        unregister_active_worker(Some(pid)).await;
        anyhow::bail!("Codex Console worker has no process-group id");
    };
    // Record the invocation before the worker is registered as active, so a
    // shutdown can leave it for the next engine without a window where the
    // running process has no durable identity to adopt.
    if let Err(error) = conversation_lock
        .publish_owner(&config.run_id, pid)
        .and_then(|_| {
            record_codex_run(
                &config,
                &launch_id,
                pid,
                process_group_id,
                config.resume_thread_id.as_deref(),
                None,
                &worker.stdout_path,
                &worker.stderr_path,
                &worker.argv,
                false,
            )
        })
    {
        if !shutdown_worker_process_group_verified(&mut worker.child, worker.pgid).await {
            conversation_lock.handoff_for_restart();
        }
        unregister_active_worker(Some(pid)).await;
        return Err(error);
    }
    if !register_active_worker(&worker, &launch_id).await {
        if !shutdown_worker_process_group_verified(&mut worker.child, worker.pgid).await {
            conversation_lock.handoff_for_restart();
        }
        unregister_active_worker(Some(pid)).await;
        anyhow::bail!("Codex Console worker rejected because the Machine Agent is shutting down");
    }
    let argv = worker.argv.clone();
    let leased_at = std::time::Instant::now();
    eprintln!(
        "[codex-exec] latency stage=warm_worker_lease session={} run={} hit={} pid={} ready_age_ms={}",
        config.session_id,
        config.run_id,
        warm_hit,
        pid,
        worker.ready_at.elapsed().as_millis()
    );
    if warm_compatible {
        tokio::spawn(prewarm_codex_console_workers());
    }
    let runtime = match start_runtime_turn(&config) {
        Ok(runtime) => runtime,
        Err(error) => {
            if !shutdown_worker_process_group_verified(&mut worker.child, worker.pgid).await {
                conversation_lock.handoff_for_restart();
            }
            unregister_active_worker(worker.pid).await;
            return Err(error);
        }
    };
    let task_config = config.clone();
    #[cfg(test)]
    let monitor_launch_id = launch_id.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let monitor_task = tokio::spawn(async move {
        let mut worker = worker;
        if let Err(error) = run_codex_invocation(
            &mut worker.rpc,
            worker.pid,
            worker.pgid,
            &worker.stdout_path,
            &worker.stderr_path,
            &worker.argv,
            task_config.clone(),
            launch_id.clone(),
            runtime,
            warm_hit,
            leased_at,
            Some(starting),
            None,
            Some(&mut conversation_lock),
        )
        .await
        {
            tracing::error!(run_id = %task_config.run_id, %error, "Codex Console invocation failed");
        }
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut worker.child,
            worker.pgid,
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
            retain_surviving_codex_invocation(&launch_id);
            tracing::warn!(
                pid = worker.pid.unwrap_or_default(),
                "Codex Console worker shutdown remains unverified"
            );
        }
        unregister_active_worker(worker.pid).await;
        crate::console_lifecycle::unregister(&launch_id);
        if let Ok(mut inputs) = codex_console_input_registry().lock() {
            inputs.remove(&launch_id);
        }
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(CodexExecRunSummary {
        session_id: config.session_id,
        run_id: config.run_id,
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        argv,
    })
}

async fn adopt_parked_codex_turn(
    config: CodexExecRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<CodexExecRunSummary> {
    let input = codex_console_input(&invocation.launch_id)
        .context("parked Codex invocation has no app-server input channel")?;
    // Validate and resolve reset-to-Default settings (and slash-command config
    // compatibility) BEFORE mutating turn claims or transitioning `invocation`
    // out of `Parked`, so a refusal keeps live background work intact and leaves
    // the worker ready for another turn.
    {
        let current_applied = input
            .applied_settings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        resolve_codex_turn_settings_for_config(
            &invocation.provider_thread_id,
            &current_applied,
            &config,
        )?;
    }
    let previous_latest = invocation.latest_turn();
    let previous = crate::turn_claims::default_registry()?.read(&previous_latest.run_id)?;
    let argv = claim_argv(&previous);
    let (stdout_path, stderr_path, _, thread_path) = codex_claim_io_paths(&previous)?;
    let (pid, process_group_id) = invocation.process_identity();
    record_codex_run(
        &config,
        &invocation.launch_id,
        pid,
        process_group_id,
        Some(&invocation.provider_thread_id),
        thread_path.as_deref(),
        &stdout_path,
        &stderr_path,
        &argv,
        true,
    )?;
    let starting = ConsoleStartingGuard::new(&config.run_id);
    input.set_next_turn(config.clone()).await;
    if let Err(error) = invocation
        .send_user_input(turn_binding(&config), &config.prompt, &config.image_paths)
        .await
    {
        if !error.is::<crate::console_lifecycle::InvocationNotParked>() {
            invocation.revert_parked_start(&config.run_id, previous_latest);
        }
        return Err(error);
    }
    drop(starting);
    Ok(CodexExecRunSummary {
        session_id: config.session_id,
        run_id: config.run_id,
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        argv,
    })
}

async fn bind_codex_wake_turn(
    config: CodexExecRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<CodexExecRunSummary> {
    let wake_id = config
        .wake_id
        .as_deref()
        .context("Codex wake turn omitted wake_id")?;
    let is_user_turn = config.origin == "user";
    let input = codex_console_input(&invocation.launch_id)
        .context("parked Codex invocation has no app-server input channel")?;
    if is_user_turn {
        let changes_settings = {
            let current_applied = input
                .applied_settings
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            codex_request_changes_applied_settings(&current_applied, &config)
        };
        if changes_settings {
            // Codex already started this native wake turn on the previous
            // model/effort, and `turn/steer` cannot change them. Never steer
            // the user's message into a wake running on the wrong config: wait
            // briefly for the wake to finish so we can start a fresh turn with
            // the requested settings, or refuse explicitly without killing the
            // live wake.
            wait_until_wake_finished(&invocation, PARK_WAIT).await;
            return match invocation.state() {
                InvocationState::Parked => adopt_parked_codex_turn(config, invocation).await,
                InvocationState::Closed => {
                    invocation.wait_stopped().await;
                    crate::console_lifecycle::unregister(&invocation.launch_id);
                    start_new_codex_exec(config).await
                }
                InvocationState::Responding => anyhow::bail!(
                    "Cannot apply the requested model or reasoning effort while a Codex background wake turn is still running; retry once it finishes."
                ),
            };
        }
    }
    if invocation.pending_wake_id().as_deref() != Some(wake_id) {
        return if is_user_turn {
            retry_codex_user_after_wake_miss(config, invocation).await
        } else {
            cancel_missing_codex_wake(config).await
        };
    }
    let previous =
        crate::turn_claims::default_registry()?.read(&invocation.latest_turn().run_id)?;
    let (stdout_path, stderr_path, fifo_path, thread_path) = codex_claim_io_paths(&previous)?;
    let argv = claim_argv(&previous);
    let (pid, process_group_id) = invocation.process_identity();
    let starting = ConsoleStartingGuard::new(&config.run_id);
    let claims = crate::turn_claims::default_registry()?;
    let binding = turn_binding(&config);
    match invocation.bind_wake(&invocation.launch_id, wake_id, binding, || {
        claims.mark_spawned_invocation(
            &config.run_id,
            pid,
            process_group_id,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
            CODEX_EXEC_ADAPTER,
            &invocation.launch_id,
            Some(&invocation.provider_thread_id),
            &stdout_path.to_string_lossy(),
            &stderr_path.to_string_lossy(),
            json!({
                "argv": argv,
                "thread_path": thread_path,
                "rpc_stdin": fifo_path.display().to_string(),
                "cwd": config.cwd.display().to_string(),
            }),
        )?;
        claims.record_invocation_turn(&config.run_id, &config.origin, true)?;
        Ok(())
    }) {
        Ok(_) => {}
        Err(error) if error.is::<crate::console_lifecycle::WakeTargetGone>() => {
            return if is_user_turn {
                retry_codex_user_after_wake_miss(config, invocation).await
            } else {
                cancel_missing_codex_wake(config).await
            };
        }
        Err(error) => return Err(error),
    }
    input.set_next_turn(config.clone()).await;
    invocation
        .write_input(&config.prompt, &config.image_paths)
        .await?;
    drop(starting);
    if is_user_turn {
        // The host may bind a waiting user message to a native wake. Codex
        // already started that turn, so persist `WriteIntended` before
        // steering the message in and mark `Accepted` only once the steer
        // succeeds.
        claims
            .record_prompt_write_intended(&config.run_id)
            .context("persisting Codex wake pre-steer delivery fence")?;
        steer_codex_console_turn(&config.run_id, &config.prompt, &config.image_paths)
            .await
            .map_err(anyhow::Error::msg)?;
        let _ = claims.record_prompt_accepted(&config.run_id);
    } else {
        // Native background wake (no user prompt to steer): the turn is
        // already running in Codex, so mark accepted for restart recovery.
        let _ = claims.record_prompt_accepted(&config.run_id);
    }
    Ok(CodexExecRunSummary {
        session_id: config.session_id,
        run_id: config.run_id,
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        argv,
    })
}

async fn retry_codex_user_after_wake_miss(
    config: CodexExecRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<CodexExecRunSummary> {
    match invocation.state() {
        InvocationState::Parked => adopt_parked_codex_turn(config, invocation).await,
        InvocationState::Closed => {
            invocation.wait_stopped().await;
            crate::console_lifecycle::unregister(&invocation.launch_id);
            start_new_codex_exec(config).await
        }
        InvocationState::Responding => {
            bail!("Codex Console invocation began another turn before the user turn was bound")
        }
    }
}

async fn cancel_missing_codex_wake(config: CodexExecRunConfig) -> Result<CodexExecRunSummary> {
    let runtime = start_runtime_turn(&config)?;
    let invocation_id = config
        .invocation_id
        .as_deref()
        .unwrap_or("missing-invocation");
    runtime
        .sink
        .post_terminal(
            "run_cancelled",
            None,
            Some("wake_target_gone".to_string()),
            invocation_id,
            InvocationState::Closed,
            0,
        )
        .await;
    finish_runtime_turn(runtime, &config.session_id, &config.run_id).await;
    Ok(CodexExecRunSummary {
        session_id: config.session_id,
        run_id: config.run_id,
        pid: None,
        process_group_id: None,
        argv: Vec::new(),
    })
}

fn claim_argv(claim: &crate::turn_claims::TurnClaim) -> Vec<String> {
    claim
        .result
        .as_ref()
        .and_then(|result| result.get("argv"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}
fn codex_claim_io_paths(
    claim: &crate::turn_claims::TurnClaim,
) -> Result<(PathBuf, PathBuf, PathBuf, Option<String>)> {
    let stdout_path = claim
        .stdout_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .context("Codex Console claim has no stdout path")?;
    let stderr_path = claim
        .stderr_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
    let result = claim.result.as_ref();
    let fifo_path = result
        .and_then(|result| result.get("rpc_stdin"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| stdout_path.with_file_name(crate::console_rpc::RPC_STDIN));
    let thread_path = result
        .and_then(|result| result.get("thread_path"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok((stdout_path, stderr_path, fifo_path, thread_path))
}
fn replay_codex_output(
    claim: &crate::turn_claims::TurnClaim,
    stdout_path: &Path,
) -> Result<(AppServerProjection, Option<String>)> {
    if claim.adopted_parked_invocation
        && claim.start_stdout_offset.is_none()
        && claim.prompt_fence != crate::turn_claims::PromptFence::Accepted
    {
        // A parked worker's stdout holds prior turns. Without a recorded
        // per-run start offset (and before a wake turn is accepted) we must
        // never fall back to offset 0 and adopt an earlier turn's ID.
        return Ok((AppServerProjection::default(), None));
    }
    let checkpoint = claim.projected_stdout_offset;
    let start_offset = claim.start_stdout_offset.unwrap_or(0);
    let expected_request_id = claim.turn_start_request_id;
    let mut reader = std::io::BufReader::new(std::fs::File::open(stdout_path)?);
    let mut projection = AppServerProjection::default();
    let mut provider_turn_id = None;
    let mut first_unread_turn = None;
    let mut offset = 0_u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes_read = reader.read_until(b'\n', &mut line)?;
        if bytes_read == 0 {
            break;
        }
        let next_offset = offset.saturating_add(bytes_read as u64);
        let complete_line = line.last() == Some(&b'\n');
        if offset < checkpoint && (!complete_line || next_offset > checkpoint) {
            anyhow::bail!("Codex output checkpoint falls inside a JSON-RPC message");
        }
        if !complete_line {
            break;
        }
        let json_line = &line[..line.len() - 1];
        if json_line.iter().all(u8::is_ascii_whitespace) {
            offset = next_offset;
            continue;
        }
        // Skip the same malformed complete records as the live reader. A
        // partial last line is left for that reader, above.
        let Ok(value) = serde_json::from_slice::<Value>(json_line) else {
            tracing::warn!(offset, "Skipping unreadable Codex record during adoption");
            offset = next_offset;
            continue;
        };
        if foreign_notification(&value, claim.provider_thread_id.as_deref()) {
            offset = next_offset;
            continue;
        }
        let method = value.get("method").and_then(Value::as_str);
        // Only inspect turn IDs written at or after this run's start offset so
        // a reused warm/parked worker never adopts a prior turn's ID.
        if offset >= start_offset {
            let matched_response_turn =
                json_string(&value, &["result", "turn", "id"]).filter(|_| {
                    expected_request_id.is_none()
                        || jsonrpc::response_id(&value) == expected_request_id
                });
            let matched_started_turn = (method == Some("turn/started"))
                .then(|| json_string(&value, &["params", "turn", "id"]))
                .flatten();
            if let Some(turn_id) = matched_response_turn.or(matched_started_turn) {
                // The live reader starts AT the checkpoint. A later turn in the
                // unread suffix cannot be used to validate an earlier completion.
                if next_offset <= checkpoint {
                    provider_turn_id = Some(turn_id);
                } else {
                    first_unread_turn.get_or_insert(turn_id);
                }
            }
        }
        if offset >= start_offset
            && next_offset <= checkpoint
            && method.is_some()
            && !jsonrpc::is_server_request(&value)
        {
            projection.apply(&value);
        }
        offset = next_offset;
    }
    if offset < checkpoint {
        anyhow::bail!("Codex output file is shorter than its persisted checkpoint");
    }
    Ok((projection, provider_turn_id.or(first_unread_turn)))
}

fn recovered_codex_request_id_base() -> u64 {
    Utc::now().timestamp_micros().max(1) as u64
}

/// Reconcile Codex Console claims left behind by an engine restart.
///
/// A verified app-server is adopted through its run-directory FIFO and output
/// file; the persisted complete-line offset prevents replaying projected output.
pub async fn recover_codex_exec_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let config = crate::config::ShipperConfig::from_env()?;
    recover_codex_exec_turns_with_credentials(
        machine_name,
        local_db_path,
        config.api_url,
        config.api_token.unwrap_or_default(),
    )
    .await
}

async fn recover_codex_exec_turns_with_credentials(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
    api_url: String,
    api_token: String,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    let outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
    // List claims BEFORE collecting the process inventory so a worker spawned
    // concurrently cannot appear missing from the inventory.
    let live_candidates = codex_recovery_claims(&registry)?;
    let Some(process_facts) = crate::process_identity::try_collect_process_facts_by_pid() else {
        tracing::warn!("Process inventory unavailable; leaving Codex Console claims untouched");
        return Ok(0);
    };
    let adopted = recover_live_codex_exec_claims_with_list(
        &registry,
        &outbox_dir,
        live_candidates,
        machine_name,
        &process_facts,
        local_db_path.clone(),
        &api_url,
        &api_token,
    )
    .await?;
    if let Ok(claims) = registry.list_all_shared() {
        let claimed = claims.iter().filter_map(|claim| claim.pid).collect();
        reap_abandoned_spares(
            &crate::config::get_agent_dir()?.join("codex-console/workers"),
            &process_facts,
            &claimed,
        )
        .await;
    }
    let reconcile_claims = codex_recovery_claims(&registry)?;
    let reconciled = reconcile_codex_exec_claims_with_list(
        &registry,
        reconcile_claims,
        &outbox_dir,
        machine_name,
        crate::process_identity::try_collect_process_facts_by_pid(),
    )?;
    Ok(adopted + reconciled)
}

#[derive(Debug, PartialEq, Eq)]
enum CodexExecProcessIdentity {
    Alive,
    Gone(&'static str),
    Unknown(&'static str),
}

fn codex_recovery_claims(
    registry: &crate::turn_claims::TurnClaimRegistry,
) -> Result<Vec<crate::turn_claims::TurnClaim>> {
    let mut seen_invocations = HashSet::new();
    let mut recoverable = Vec::new();
    for claim in registry.list_all()?.into_iter().rev() {
        if claim.provider != "codex" || claim.adapter.as_deref() != Some(CODEX_EXEC_ADAPTER) {
            continue;
        }
        let invocation_key = claim
            .launch_id
            .as_deref()
            .unwrap_or(&claim.run_id)
            .to_string();
        if !seen_invocations.insert(invocation_key) {
            continue;
        }
        let invocation_state = claim.invocation_state.as_deref();
        if invocation_state == Some("closed")
            || (claim.state != "spawned" && invocation_state != Some("parked"))
        {
            continue;
        }
        recoverable.push(claim);
    }
    Ok(recoverable)
}

fn recovered_codex_config(
    claim: &crate::turn_claims::TurnClaim,
    provider_thread_id: &str,
    argv: &[String],
    machine_name: &str,
    local_db_path: Option<PathBuf>,
    api_url: &str,
    api_token: &str,
) -> CodexExecRunConfig {
    let cwd = claim
        .result
        .as_ref()
        .and_then(|result| result.get("cwd"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    CodexExecRunConfig {
        session_id: claim.session_id.clone(),
        run_id: claim.run_id.clone(),
        thread_id: Some(claim.thread_id.clone()),
        turn_id: claim.turn_id.clone(),
        client_request_id: claim.client_request_id.clone(),
        origin: claim.origin.clone().unwrap_or_else(|| "user".to_string()),
        wake_id: None,
        invocation_id: None,
        cwd,
        api_url: api_url.to_string(),
        api_token: api_token.to_string(),
        codex_bin: argv
            .first()
            .cloned()
            .unwrap_or_else(|| DEFAULT_CODEX_BIN.to_string()),
        approval_policy: None,
        sandbox: None,
        model: None,
        effort: None,
        prompt: String::new(),
        image_paths: Vec::new(),
        launch_actor: None,
        launch_surface: None,
        resume_thread_id: Some(provider_thread_id.to_string()),
        fork_thread_id: None,
        fork_staged_rollout: None,
        machine_name: machine_name.to_string(),
        local_db_path,
        transcript_wake_socket: None,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
async fn recover_live_codex_exec_claims(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    machine_name: &str,
    process_facts: &std::collections::HashMap<u32, crate::process_identity::ProcessFact>,
    local_db_path: Option<PathBuf>,
    api_url: &str,
    api_token: &str,
) -> Result<usize> {
    let candidates = codex_recovery_claims(registry)?;
    recover_live_codex_exec_claims_with_list(
        registry,
        outbox_dir,
        candidates,
        machine_name,
        process_facts,
        local_db_path,
        api_url,
        api_token,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn recover_live_codex_exec_claims_with_list(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    candidates: Vec<crate::turn_claims::TurnClaim>,
    machine_name: &str,
    process_facts: &std::collections::HashMap<u32, crate::process_identity::ProcessFact>,
    local_db_path: Option<PathBuf>,
    api_url: &str,
    api_token: &str,
) -> Result<usize> {
    let mut adopted = 0;
    for claim in candidates {
        let CodexExecProcessIdentity::Alive = codex_exec_process_identity(&claim, process_facts)
        else {
            tracing::warn!(
                run_id = %claim.run_id,
                pid = claim.pid.unwrap_or_default(),
                "Not adopting Codex Console claim whose PID, start time, or boot identity mismatches"
            );
            continue;
        };
        let Some(pid) = claim.pid else {
            continue;
        };
        let Some(process_group_id) = claim.process_group_id else {
            tracing::warn!(
                run_id = %claim.run_id,
                "Leaving live orphaned Codex Console worker without a recorded process group"
            );
            continue;
        };
        let group_identity_matches = claim.process_group_is_from_this_boot()
            && process_group_id > 0
            && pid == process_group_id as u32
            && claim.owned_processes.iter().any(|owned| {
                owned.pid == pid
                    && owned.process_group_id == process_group_id
                    && owned.process_start_time.as_deref() == claim.process_start_time.as_deref()
            })
            && crate::process_group::group_is_alive(process_group_id)
            && codex_process_is_group_leader(pid, process_group_id);
        if !group_identity_matches {
            tracing::warn!(
                run_id = %claim.run_id,
                pid,
                process_group_id,
                "Leaving live Codex Console worker whose exact process-group identity is unverified"
            );
            continue;
        }
        let Some(launch_id) = claim
            .launch_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            tracing::warn!(run_id = %claim.run_id, "Leaving live Codex claim without a launch id");
            continue;
        };
        if crate::console_lifecycle::lookup_launch(&launch_id).is_some()
            || console_starting_registry()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains_key(&claim.run_id)
        {
            continue;
        }
        let (stdout_path, stderr_path, fifo_path, thread_path) = match codex_claim_io_paths(&claim)
        {
            Ok(paths) => paths,
            Err(error) => {
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot read Codex recovery paths");
                continue;
            }
        };
        if stdout_path.parent() != fifo_path.parent()
            || !std::fs::symlink_metadata(&stdout_path)
                .is_ok_and(|metadata| metadata.file_type().is_file())
            || !std::fs::symlink_metadata(&fifo_path)
                .is_ok_and(|metadata| metadata.file_type().is_fifo())
        {
            tracing::warn!(run_id = %claim.run_id, "Leaving Codex claim with invalid output or input path");
            continue;
        }
        let (projection, provider_turn_id) = match replay_codex_output(&claim, &stdout_path) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot replay Codex app-server output");
                continue;
            }
        };
        let Some(provider_turn_id) = provider_turn_id else {
            if claim.state != "spawned" {
                tracing::warn!(
                    run_id = %claim.run_id,
                    state = %claim.state,
                    "Leaving non-spawned live Codex claim without a completed turn/start response"
                );
                continue;
            }
            // The worker's exact process-group identity is verified above, and
            // stdout holds no completed `turn/start` response to adopt. Stop
            // the orphaned worker first; only once it is proven gone, settle
            // the claim from its durable `PromptFence` so the session is never
            // wedged in `active` / `Activity unknown`.
            let outcome = crate::process_group::shutdown_group(
                process_group_id,
                crate::process_group::DEFAULT_GRACE,
            )
            .await;
            if !outcome.is_gone() {
                tracing::warn!(
                    run_id = %claim.run_id,
                    process_group_id,
                    outcome = outcome.as_str(),
                    "Could not stop unadoptable Codex Console worker; leaving claim for next scan"
                );
                continue;
            }
            let detail = match claim.prompt_fence {
                crate::turn_claims::PromptFence::Unsent => {
                    "Machine Agent restarted before sending the prompt to Codex"
                }
                crate::turn_claims::PromptFence::WriteIntended => {
                    "Machine Agent restarted after Codex prompt write began without confirming delivery; check the session before retrying"
                }
                crate::turn_claims::PromptFence::Accepted => {
                    "Machine Agent restarted and could not resume the Codex turn; check the session before retrying"
                }
            };
            if settle_codex_restart_claim(registry, outbox_dir, machine_name, &claim, detail, true)
            {
                adopted += 1;
            }
            continue;
        };
        let Some(provider_thread_id) = claim
            .provider_thread_id
            .as_deref()
            .filter(|id| !id.is_empty())
        else {
            tracing::warn!(run_id = %claim.run_id, "Leaving Codex claim without a provider thread id");
            continue;
        };
        let argv = claim_argv(&claim);
        let config = recovered_codex_config(
            &claim,
            provider_thread_id,
            &argv,
            machine_name,
            local_db_path.clone(),
            api_url,
            api_token,
        );
        let mut rpc = match AppServerRpc::open(
            fifo_path,
            &stdout_path,
            claim.projected_stdout_offset,
            RequestIds::starting_at(recovered_codex_request_id_base()),
            claim.projected_seq,
            process_group_id,
        ) {
            Ok(rpc) => rpc,
            Err(error) => {
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot open Codex recovery streams");
                continue;
            }
        };
        rpc.checkpoint_for(&claim.run_id);
        if !register_recovered_worker(pid, process_group_id, &launch_id).await {
            continue;
        }
        let runtime = match start_runtime_turn(&config) {
            Ok(runtime) => runtime,
            Err(error) => {
                unregister_active_worker(Some(pid)).await;
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot restart Codex runtime event pump");
                continue;
            }
        };
        let mut conversation_lock = match crate::console_lifecycle::adopt_recovered_owner(
            "codex",
            &claim,
            Some(provider_thread_id),
            pid,
            Some(process_facts),
            local_db_path.as_deref(),
            None,
            &launch_id,
        ) {
            Ok(lock) => lock,
            Err(error) => {
                finish_runtime_turn(runtime, &config.session_id, &config.run_id).await;
                unregister_active_worker(Some(pid)).await;
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Codex Console ownership");
                continue;
            }
        };
        let resume = CodexInvocationResume {
            claim: claim.clone(),
            provider_thread_id: provider_thread_id.to_string(),
            thread_path,
            active_turn_id: provider_turn_id,
            projection,
        };
        let starting = ConsoleStartingGuard::new(&claim.run_id);
        #[cfg(test)]
        let task_launch_id = launch_id.clone();
        let task_run_id = claim.run_id.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = run_codex_invocation(
                &mut rpc,
                Some(pid),
                Some(process_group_id),
                &stdout_path,
                &stderr_path,
                &argv,
                config,
                launch_id.clone(),
                runtime,
                false,
                Instant::now(),
                Some(starting),
                Some(resume),
                Some(&mut conversation_lock),
            )
            .await
            {
                tracing::error!(run_id = %task_run_id, %error, "Recovered Codex Console invocation failed");
            }
            let outcome = crate::process_group::shutdown_group(
                process_group_id,
                crate::process_group::DEFAULT_GRACE,
            )
            .await;
            if !outcome.is_gone() {
                conversation_lock.handoff_for_restart();
                retain_surviving_codex_invocation(&launch_id);
                tracing::warn!(
                    run_id = %task_run_id,
                    process_group_id,
                    outcome = outcome.as_str(),
                    "Recovered Codex app-server survived shutdown"
                );
            }
            unregister_active_worker(Some(pid)).await;
            crate::console_lifecycle::unregister(&launch_id);
            if let Ok(mut inputs) = codex_console_input_registry().lock() {
                inputs.remove(&launch_id);
            }
        });
        #[cfg(test)]
        crate::console_lifecycle::track_test_monitor(task_launch_id, task);
        #[cfg(not(test))]
        drop(task);
        adopted += 1;
    }
    Ok(adopted)
}

fn codex_process_is_group_leader(pid: u32, process_group_id: i32) -> bool {
    crate::process_group::leader_group_for(pid) == Some(process_group_id)
}

fn codex_restart_terminal_for_fence(
    claim: &crate::turn_claims::TurnClaim,
    unadoptable_live: bool,
) -> (&'static str, &'static str) {
    if claim.cancel_requested_at.is_some() {
        return ("run_cancelled", "run_cancelled");
    }
    match claim.prompt_fence {
        crate::turn_claims::PromptFence::Unsent => ("run_failed", "provider_launch_failed"),
        crate::turn_claims::PromptFence::WriteIntended => ("run_failed", "delivery_unknown"),
        crate::turn_claims::PromptFence::Accepted => {
            if unadoptable_live {
                ("run_failed", "delivery_unknown")
            } else {
                ("run_cancelled", "machine_agent_restart")
            }
        }
    }
}

fn settle_codex_restart_claim(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    machine_name: &str,
    claim: &crate::turn_claims::TurnClaim,
    detail: &str,
    unadoptable_live: bool,
) -> bool {
    let result = (|| -> Result<bool> {
        let claim = registry.read(&claim.run_id)?;
        if claim.invocation_state.as_deref() == Some("closed") {
            return Ok(false);
        }
        if matches!(claim.state.as_str(), "terminal" | "failed") {
            // Response completion and invocation closure are independent facts.
            // The response stays immutable. Retain the separate closing record so
            // the daemon can retry it even if this startup recovery runs only once.
            let mut stopped = crate::console_lifecycle::stopped_items_for_claim(&claim);
            if stopped.is_empty() {
                let invocation_id = claim.launch_id.as_deref().unwrap_or(&claim.run_id);
                stopped.push(PendingItem {
                    id: invocation_id.to_string(),
                    kind: "invocation".to_string(),
                    status: "stopped".to_string(),
                    description: Some("Codex app-server invocation".to_string()),
                    ..Default::default()
                });
            }
            match crate::console_lifecycle::publish_invocation_closed(
                registry,
                Ok(outbox_dir),
                &claim,
                machine_name,
                CODEX_EXEC_RUNTIME_SOURCE,
                InvocationCloseReason::MachineAgentRestart,
                crate::console_lifecycle::recovered_invocation_cleanup(&claim),
                &stopped,
            ) {
                Ok(handed_off) => return Ok(handed_off),
                Err(error) => {
                    tracing::warn!(%error, run_id = %claim.run_id, "Codex invocation close remains retryable");
                    return Ok(false);
                }
            }
        }
        let (terminal_state, terminal_reason) =
            codex_restart_terminal_for_fence(&claim, unadoptable_live);
        let event = codex_exec_recovery_terminal_event(
            &claim,
            machine_name,
            terminal_state,
            terminal_reason,
            detail,
        );
        match crate::outbox::retain_and_enqueue_terminal_event(
            registry,
            outbox_dir,
            &claim.run_id,
            terminal_state,
            Some(detail.to_string()),
            event,
        ) {
            Ok((_, safe_to_retire)) => Ok(safe_to_retire),
            Err(error) => {
                tracing::warn!(
                    %error,
                    run_id = %claim.run_id,
                    "Failed to retain recovered Codex Console terminal event"
                );
                Ok(false)
            }
        }
    })();
    match result {
        Ok(settled) => settled,
        Err(error) => {
            tracing::warn!(%error, run_id = %claim.run_id, "Codex restart claim remains retryable");
            false
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn reconcile_codex_exec_claims(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    machine_name: &str,
    process_facts: Option<std::collections::HashMap<u32, crate::process_identity::ProcessFact>>,
) -> Result<usize> {
    let claims = codex_recovery_claims(registry)?;
    reconcile_codex_exec_claims_with_list(registry, claims, outbox_dir, machine_name, process_facts)
}

fn reconcile_codex_exec_claims_with_list(
    registry: &crate::turn_claims::TurnClaimRegistry,
    claims: Vec<crate::turn_claims::TurnClaim>,
    outbox_dir: &Path,
    machine_name: &str,
    process_facts: Option<std::collections::HashMap<u32, crate::process_identity::ProcessFact>>,
) -> Result<usize> {
    // One coherent inventory for the whole pass. `try_collect_process_fact` per
    // claim cannot tell an absent pid from a `ps` that failed to run or parse,
    // and this is a caller reconciling durable state -- exactly what
    // `try_collect_process_facts_by_pid`'s own doc comment warns about. Getting
    // that wrong terminates live turns, and a terminal is an actuator: it
    // settles the console FIFO and dispatches the next queued turn, so a false
    // "gone" runs turn N+1 concurrently with a turn N that never stopped.
    let Some(process_facts) = process_facts else {
        tracing::warn!(
            "Process inventory unavailable; leaving Codex Console turn claims for a later scan"
        );
        return Ok(0);
    };
    let mut recovered = 0;
    for claim in claims {
        match codex_exec_process_identity(&claim, &process_facts) {
            // Recovery ran first and either adopted this worker or logged why
            // it left it running.
            CodexExecProcessIdentity::Alive => {}
            CodexExecProcessIdentity::Unknown(reason) => {
                tracing::warn!(
                    run_id = %claim.run_id,
                    pid = claim.pid.unwrap_or_default(),
                    reason,
                    "Could not establish Codex Console process identity; leaving turn claim active"
                );
            }
            CodexExecProcessIdentity::Gone(reason) => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    registry, &claim,
                ) {
                    continue;
                }
                let detail =
                    format!("Codex Console worker stopped during Machine Agent restart ({reason})");
                if settle_codex_restart_claim(
                    registry,
                    outbox_dir,
                    machine_name,
                    &claim,
                    &detail,
                    false,
                ) {
                    recovered += 1;
                }
            }
        }
    }
    Ok(recovered)
}

fn codex_exec_process_identity(
    claim: &crate::turn_claims::TurnClaim,
    process_facts: &std::collections::HashMap<u32, crate::process_identity::ProcessFact>,
) -> CodexExecProcessIdentity {
    let Some(pid) = claim.pid else {
        return CodexExecProcessIdentity::Unknown("claim has no recorded pid");
    };
    let Some(fact) = process_facts.get(&pid) else {
        return CodexExecProcessIdentity::Gone("recorded pid is no longer running");
    };
    let Some(recorded_boot_id) = claim.boot_id.as_deref() else {
        return CodexExecProcessIdentity::Unknown("claim has no recorded boot id");
    };
    let Some(current_boot_id) = crate::heartbeat::machine_boot_id() else {
        return CodexExecProcessIdentity::Unknown("current machine boot id is unavailable");
    };
    if recorded_boot_id != current_boot_id {
        return CodexExecProcessIdentity::Gone("machine boot id changed");
    }
    let Some(recorded_start_raw) = claim.process_start_time.as_deref() else {
        return CodexExecProcessIdentity::Unknown("claim has no recorded process start time");
    };
    let Some(recorded_start) = crate::process_identity::parse_lstart(recorded_start_raw) else {
        return CodexExecProcessIdentity::Unknown("recorded process start time is invalid");
    };
    if !crate::process_identity::command_contains_basename(&fact.command, "codex") {
        return CodexExecProcessIdentity::Gone("pid now names a non-Codex process");
    }
    if !crate::process_identity::started_before_or_near_recorded(fact, Some(recorded_start)) {
        return CodexExecProcessIdentity::Gone("process start time is newer than the claim");
    }
    if fact.lstart.trim() != recorded_start_raw.trim() {
        return CodexExecProcessIdentity::Gone("process start time changed");
    }
    CodexExecProcessIdentity::Alive
}

fn codex_exec_recovery_terminal_event(
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    terminal_state: &str,
    terminal_reason: &str,
    detail: &str,
) -> Value {
    let mut payload = json!({
        "managed_transport": CODEX_EXEC_RUNTIME_SOURCE,
        "execution_lifetime": "persistent",
        "terminal_state": terminal_state,
        "terminal_reason": terminal_reason,
        "terminal_source": CODEX_EXEC_RUNTIME_SOURCE,
        "exit_code": Value::Null,
        "stderr_tail": detail,
        "turn_id": claim.turn_id,
        "client_request_id": claim.client_request_id,
        "invocation": {
            "id": claim.launch_id.clone().unwrap_or_else(|| claim.run_id.clone()),
            "state": "closed",
            "pending_count": claim.pending_count,
        },
    });
    if claim.prompt_fence == crate::turn_claims::PromptFence::Accepted {
        payload["prompt_delivered"] = json!(true);
    }
    json!({
        "runtime_key": format!("codex:{}", claim.session_id),
        "session_id": claim.session_id,
        "run_id": claim.run_id,
        "thread_id": claim.thread_id,
        "provider": "codex",
        "device_id": machine_name,
        "source": CODEX_EXEC_RUNTIME_SOURCE,
        "kind": "terminal_signal",
        "phase": Value::Null,
        "tool_name": Value::Null,
        "occurred_at": Utc::now().to_rfc3339(),
        "dedupe_key": format!("codex-exec:{}:{}:terminal", claim.session_id, claim.run_id),
        "payload": payload,
    })
}

/// Which app-server method starts this turn.
///
/// Fork outranks resume: a turn carrying a fork parent is a branch's first
/// turn, and it must produce a second thread rather than continue the first.
fn app_server_thread_method(
    fork_thread_id: Option<&str>,
    resume_thread_id: Option<&str>,
) -> &'static str {
    match (fork_thread_id, resume_thread_id) {
        (Some(_), _) => "thread/fork",
        (None, Some(_)) => "thread/resume",
        (None, None) => "thread/start",
    }
}

/// Refuse a branch whose fork silently behaved like a resume.
///
/// If an upstream change ever degrades `thread/fork`, the child would adopt the
/// parent's thread, two Longhouse sessions would claim one rollout, and the
/// alias uniqueness index would reject the second binding with nothing louder
/// than a logged warning. Fail the run instead: a failed branch is recoverable,
/// a silently merged one is not.
fn ensure_fork_produced_a_new_thread(
    fork_thread_id: Option<&str>,
    provider_thread_id: &str,
) -> Result<()> {
    if let Some(parent_thread_id) = fork_thread_id {
        if provider_thread_id == parent_thread_id {
            bail!(
                "Codex thread/fork returned the parent thread {parent_thread_id}; refusing to run a branch that would share the parent's rollout"
            );
        }
    }
    Ok(())
}

/// The user's own `developer_instructions` followed by Longhouse's session note.
///
/// `developerInstructions` on a thread replaces the configured value, so the
/// configured one is read back first, as Codex resolves it for this folder.
/// When it cannot be read the thread opens without the note: losing the note is
/// better than dropping what the user wrote.
async fn developer_instructions(
    rpc: &mut AppServerRpc,
    sink: &CodexExecRuntimeSink,
    projection: &mut AppServerProjection,
    config: &CodexExecRunConfig,
) -> Option<String> {
    let params = json!({"cwd": config.cwd.to_string_lossy()});
    match rpc.request("config/read", params, sink, projection).await {
        Ok(response) => Some(with_session_note(
            response["config"]["developer_instructions"].as_str(),
        )),
        Err(error) => {
            eprintln!(
                "[codex-exec] session note skipped session={} run={}: {error:#}",
                config.session_id, config.run_id
            );
            None
        }
    }
}

fn with_session_note(configured: Option<&str>) -> String {
    let note = crate::session_note::text();
    match configured.map(str::trim).filter(|text| !text.is_empty()) {
        Some(configured) => format!("{configured}\n\n{note}"),
        None => note.to_string(),
    }
}

// A stock local Codex daemon retains its writer for 60 seconds after
// terminal exit. Only a definite refusal to open the requested thread is
// retryable. The prompt is sent once, after admission, by turn/start.
fn writer_busy(message: &str, expected: &str) -> bool {
    let Some(raw) = message.strip_prefix("thread/resume failed: ") else {
        return false;
    };
    let Ok(error) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    error["code"] == -32600
        && error["message"] == format!("thread {expected} already has an active writer")
}

fn set_writer_wait(run_id: &str, next: Startup) -> Result<()> {
    let mut starts = console_starting_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("Console registry unavailable"))?;
    let phase = starts
        .get_mut(run_id)
        .context("Codex turn no longer starting")?;
    if *phase == Startup::Cancelled {
        return Err(anyhow::Error::new(CodexTurnInterrupted));
    }
    *phase = next;
    Ok(())
}

async fn start_app_server_thread(
    rpc: &mut AppServerRpc,
    sink: &CodexExecRuntimeSink,
    projection: &mut AppServerProjection,
    config: &CodexExecRunConfig,
) -> Result<(String, Option<String>, Option<String>, Option<String>)> {
    let method = app_server_thread_method(
        config.fork_thread_id.as_deref(),
        config.resume_thread_id.as_deref(),
    );
    let mut thread_params = json!({
        "cwd": config.cwd.to_string_lossy(),
        "approvalPolicy": normalized_optional(&config.approval_policy),
        "sandbox": normalized_optional(&config.sandbox),
    });
    if let Some(thread_id) = config
        .fork_thread_id
        .as_deref()
        .or(config.resume_thread_id.as_deref())
    {
        thread_params["threadId"] = Value::String(thread_id.to_string());
    }
    if let Some(instructions) = developer_instructions(rpc, sink, projection, config).await {
        thread_params["developerInstructions"] = Value::String(instructions);
    }
    let thread_open_started = Instant::now();
    let mut thread_open_attempts = 1u32;
    let mut response_result = rpc
        .request(method, thread_params.clone(), sink, projection)
        .await;
    if let (None, Some(expected)) = (&config.fork_thread_id, &config.resume_thread_id) {
        let mut waiting = false;
        let deadline = Instant::now() + Duration::from_secs(70);
        while response_result
            .as_ref()
            .is_err_and(|e| writer_busy(&e.to_string(), expected))
        {
            set_writer_wait(&config.run_id, Startup::WaitingForWriter)?;
            waiting = true;
            if Instant::now() >= deadline {
                bail!("Codex still has this conversation open. Close its terminal and send again.");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            set_writer_wait(&config.run_id, Startup::WaitingForWriter)?;
            thread_open_attempts += 1;
            response_result = rpc
                .request(method, thread_params.clone(), sink, projection)
                .await;
        }
        if waiting {
            set_writer_wait(&config.run_id, Startup::Starting)?;
        }
    }
    // The app-server reads the rollout from disk here, so on a stalled disk
    // this is where a warm lease's `lease_to_write_ms` goes. Name it.
    eprintln!(
        "[codex-exec] latency stage=thread_open session={} run={} method={method} attempts={thread_open_attempts} ok={} elapsed_ms={}",
        config.session_id,
        config.run_id,
        response_result.is_ok(),
        thread_open_started.elapsed().as_millis()
    );
    if let Some(staged) = config.fork_staged_rollout.as_ref() {
        staged.cleanup_now();
    }
    let response = response_result?;
    let provider_thread_id = json_string(&response, &["thread", "id"])
        .context("Codex app-server thread response omitted thread.id")?;
    if let (None, Some(expected)) = (&config.fork_thread_id, &config.resume_thread_id) {
        anyhow::ensure!(
            expected == &provider_thread_id,
            "Codex resumed a different thread. No message was sent."
        );
    }
    ensure_fork_produced_a_new_thread(config.fork_thread_id.as_deref(), &provider_thread_id)?;
    let thread_path = json_string(&response, &["thread", "path"])
        .or_else(|| codex_rollout_path(&provider_thread_id).map(|path| path.display().to_string()));
    let initial_model = json_string(&response, &["model"]);
    let initial_effort = json_string(&response, &["reasoningEffort"]);
    Ok((
        provider_thread_id,
        thread_path,
        initial_model,
        initial_effort,
    ))
}

fn codex_request_changes_applied_settings(
    applied_settings: &crate::console_rpc::AppliedSettings,
    config: &CodexExecRunConfig,
) -> bool {
    let req_model = normalized_optional(&config.model);
    let req_effort = normalized_optional(&config.effort).map(|effort| effort.to_ascii_lowercase());
    applied_settings.model != crate::console_rpc::AppliedSetting::Known(req_model)
        || applied_settings.effort != crate::console_rpc::AppliedSetting::Known(req_effort)
}

/// Returns `Some(turn)` when `prompt` routes to a Codex app-server slash
/// command (skipping `turn/start`), or `None` for a normal message.
fn codex_slash_command_mode(provider_thread_id: &str, prompt: &str) -> Option<Option<bool>> {
    match crate::slash_input::command(prompt)
        .map(|command| crate::codex_slash::route(provider_thread_id, &command))
    {
        Some(crate::codex_slash::CodexSlash::Request { turn, .. }) => Some(turn),
        _ => None,
    }
}

/// Returns whether a Codex slash command that can start a model turn without
/// `turn/start` (e.g. `/compact`, `/review`, `/goal <objective>`) would run
/// under a different model or effort than the thread's active settings.
fn codex_slash_command_mismatches_settings(
    applied_settings: &crate::console_rpc::AppliedSettings,
    config: &CodexExecRunConfig,
) -> bool {
    let req_model = normalized_optional(&config.model);
    let req_effort = normalized_optional(&config.effort).map(|effort| effort.to_ascii_lowercase());
    let (configured_model, configured_effort) = if req_model.is_none() || req_effort.is_none() {
        crate::provider_models::configured_default("codex")
    } else {
        (None, None)
    };
    let setting_mismatches = |applied: &crate::console_rpc::AppliedSetting,
                              active_wire: Option<&str>,
                              initial_default: Option<&str>,
                              configured_default: Option<&str>,
                              requested: Option<&str>|
     -> bool {
        match applied {
            crate::console_rpc::AppliedSetting::Known(Some(active)) => match requested {
                Some(req) => !active.eq_ignore_ascii_case(req),
                // Live worker has an explicit override and user asked for Default.
                None => true,
            },
            crate::console_rpc::AppliedSetting::Known(None) => match requested {
                None => false,
                // Active setting came from a Default turn (or fresh Default
                // thread); compare against the concrete model/effort currently
                // active on the thread (`active_wire`, falling back to
                // `initial_default`).
                Some(req) => match active_wire.or(initial_default) {
                    Some(actual) => !actual.eq_ignore_ascii_case(req),
                    None => false,
                },
            },
            crate::console_rpc::AppliedSetting::Unknown => {
                // Cold resume/fork (no `turn/start` yet on this worker):
                // compare against the concrete `active_wire` reported by
                // `thread/resume` / `thread/fork`, when available.
                let Some(actual) = active_wire else {
                    return false;
                };
                match requested {
                    Some(req) => !actual.eq_ignore_ascii_case(req),
                    None => match configured_default {
                        Some(def) => !actual.eq_ignore_ascii_case(def),
                        None => false,
                    },
                }
            }
        }
    };
    setting_mismatches(
        &applied_settings.model,
        applied_settings.active_model.as_deref(),
        applied_settings.initial_default_model.as_deref(),
        configured_model.as_deref(),
        req_model.as_deref(),
    ) || setting_mismatches(
        &applied_settings.effort,
        applied_settings.active_effort.as_deref(),
        applied_settings.initial_default_effort.as_deref(),
        configured_effort.as_deref(),
        req_effort.as_deref(),
    )
}

/// Resolve the wire `(model, effort)` for a Codex turn config.
///
/// Returns `Ok(Some((wire_model, wire_effort)))` for normal turns that will
/// call `turn/start`, and `Ok(None)` for slash commands that skip `turn/start`.
/// Slash commands that can start a model turn without `turn/start` (e.g.
/// `/compact`, `/review`, `/goal <objective>`) are refused only when the
/// requested model/effort provably differs from the thread's active settings.
fn resolve_codex_turn_settings_for_config(
    provider_thread_id: &str,
    applied_settings: &crate::console_rpc::AppliedSettings,
    config: &CodexExecRunConfig,
) -> Result<Option<(Option<String>, Option<String>)>> {
    if let Some(turn_flag) = codex_slash_command_mode(provider_thread_id, &config.prompt) {
        if turn_flag != Some(false)
            && codex_slash_command_mismatches_settings(applied_settings, config)
        {
            anyhow::bail!(
                "Cannot run this Codex command with a different model or reasoning effort because Codex commands cannot change model or effort; switch back to the thread's active settings or send a normal message to apply the new settings first."
            );
        }
        return Ok(None);
    }
    let req_model = normalized_optional(&config.model);
    let req_effort = normalized_optional(&config.effort).map(|effort| effort.to_ascii_lowercase());
    resolve_codex_turn_settings(
        applied_settings,
        req_model.as_deref(),
        req_effort.as_deref(),
    )
    .map(Some)
}

/// Resolve the wire `(model, effort)` to pass in Codex `turn/start`.
///
/// Codex persists `model` and `effort` across subsequent turns on the same
/// thread and ignores omitted/`null` fields. When resetting from an explicit
/// override (`Known(Some(_))`) or an uncertain state (`Unknown`) back to
/// Default (`None`), pass the resolved default explicitly. When an explicit
/// override is in force and no default is known, fail explicitly rather than
/// silently running on the old override.
fn resolve_codex_turn_settings(
    applied_settings: &crate::console_rpc::AppliedSettings,
    req_model: Option<&str>,
    req_effort: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let (configured_model, configured_effort) = if req_model.is_none() || req_effort.is_none() {
        crate::provider_models::configured_default("codex")
    } else {
        (None, None)
    };
    let wire_model = match req_model {
        Some(model) => Some(model.to_string()),
        None => match &applied_settings.model {
            crate::console_rpc::AppliedSetting::Known(None) => None,
            crate::console_rpc::AppliedSetting::Known(Some(_)) => {
                let default_model =
                    configured_model.or_else(|| applied_settings.initial_default_model.clone());
                match default_model {
                    Some(model) => Some(model),
                    None => anyhow::bail!(
                        "Cannot reset this Codex session to the default model while keeping its live worker because no default model is configured; pick a model explicitly or wait for background work to finish."
                    ),
                }
            }
            crate::console_rpc::AppliedSetting::Unknown => {
                configured_model.or_else(|| applied_settings.initial_default_model.clone())
            }
        },
    };
    let wire_effort = match req_effort {
        Some(effort) => Some(effort.to_string()),
        None => match &applied_settings.effort {
            crate::console_rpc::AppliedSetting::Known(None) => None,
            crate::console_rpc::AppliedSetting::Known(Some(_)) => {
                let default_effort =
                    configured_effort.or_else(|| applied_settings.initial_default_effort.clone());
                match default_effort {
                    Some(effort) => Some(effort),
                    None => anyhow::bail!(
                        "Cannot reset this Codex session's reasoning effort to default while keeping its live worker because no default effort is configured; pick an effort level explicitly or wait for background work to finish."
                    ),
                }
            }
            crate::console_rpc::AppliedSetting::Unknown => {
                configured_effort.or_else(|| applied_settings.initial_default_effort.clone())
            }
        },
    };
    Ok((wire_model, wire_effort))
}

#[allow(clippy::too_many_arguments)]
async fn run_codex_invocation(
    rpc: &mut AppServerRpc,
    pid: Option<u32>,
    pgid: Option<i32>,
    stdout_path: &Path,
    stderr_path: &Path,
    argv: &[String],
    config: CodexExecRunConfig,
    launch_id: String,
    mut runtime: CodexRuntimeTurn,
    warm_hit: bool,
    leased_at: std::time::Instant,
    starting: Option<ConsoleStartingGuard>,
    resume: Option<CodexInvocationResume>,
    conversation_lock: Option<&mut crate::conversation_lock::ConversationLock>,
) -> Result<()> {
    let (
        provider_thread_id,
        thread_path,
        resumed_turn_id,
        recovered_claim,
        mut projection,
        initial_default_model,
        initial_default_effort,
    ) = if let Some(resume) = resume {
        (
            resume.provider_thread_id,
            resume.thread_path,
            Some(resume.active_turn_id),
            Some(resume.claim),
            resume.projection,
            None,
            None,
        )
    } else {
        let mut projection = AppServerProjection::default();
        let (provider_thread_id, thread_path, initial_model, initial_effort) =
            match start_app_server_thread(rpc, &runtime.sink, &mut projection, &config)
                .await
                .and_then(|binding| {
                    conversation_lock
                        .context("missing Codex launch lock")?
                        .bind_native(&binding.0)?;
                    Ok(binding)
                }) {
                Ok(binding) => binding,
                Err(error) => {
                    let stopped = error.is::<CodexTurnInterrupted>();
                    runtime
                        .sink
                        .post_terminal(
                            if stopped {
                                "run_cancelled"
                            } else {
                                "run_failed"
                            },
                            None,
                            (!stopped).then(|| error.to_string()),
                            &launch_id,
                            InvocationState::Closed,
                            0,
                        )
                        .await;
                    finish_runtime_turn(runtime, &config.session_id, &config.run_id).await;
                    return Err(error);
                }
            };
        (
            provider_thread_id,
            thread_path,
            None,
            None,
            projection,
            initial_model,
            initial_effort,
        )
    };
    rpc.owner_thread = Some(provider_thread_id.clone());
    let is_fresh_thread = config.resume_thread_id.is_none() && config.fork_thread_id.is_none();
    let run_dir = stdout_path.parent();
    let mut applied_settings = if recovered_claim.is_some() {
        run_dir
            .map(|dir| {
                crate::console_rpc::AppliedSettings::load_or_fallback(
                    dir,
                    crate::console_rpc::AppliedSettings::default,
                )
            })
            .unwrap_or_default()
    } else if is_fresh_thread {
        let mut settings = crate::console_rpc::AppliedSettings::initial(None, None);
        settings.initial_default_model = initial_default_model.clone();
        settings.initial_default_effort = initial_default_effort.clone();
        settings.active_model = initial_default_model;
        settings.active_effort = initial_default_effort;
        if let Some(dir) = run_dir {
            let _ = settings.save(dir);
        }
        settings
    } else {
        // `thread/resume` and `thread/fork` return the prior thread's last
        // override, not the machine's default. Keep `model`/`effort` as
        // `Unknown` and never record resumed values as `initial_default_*`,
        // while storing the concrete thread-open `active_model`/`active_effort`
        // so parked slash-command checks agree before and after recovery.
        let settings = crate::console_rpc::AppliedSettings {
            active_model: initial_default_model,
            active_effort: initial_default_effort,
            ..Default::default()
        };
        if let Some(dir) = run_dir {
            let _ = settings.save(dir);
        }
        settings
    };
    let shared_applied_settings = Arc::new(Mutex::new(applied_settings.clone()));
    let pid = pid.context("Codex app-server worker has no process id")?;
    let process_group_id = pgid.context("Codex app-server worker has no process-group id")?;
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    let input = Arc::new(CodexConsoleInput {
        sender: control_tx,
        next_turn: AsyncMutex::new(None),
        applied_settings: shared_applied_settings.clone(),
    });
    let invocation = if let Some(claim) = recovered_claim.as_ref() {
        Arc::new(ConsoleInvocation::from_claim(claim, input.clone())?)
    } else {
        Arc::new(ConsoleInvocation::new(
            "codex",
            provider_thread_id.clone(),
            launch_id.clone(),
            pid,
            process_group_id,
            turn_binding(&config),
            input.clone(),
        ))
    };
    if let Err(error) = crate::console_lifecycle::register(invocation.clone()) {
        runtime
            .sink
            .post_terminal(
                "run_failed",
                None,
                Some(error.to_string()),
                &launch_id,
                InvocationState::Closed,
                0,
            )
            .await;
        finish_runtime_turn(runtime, &config.session_id, &config.run_id).await;
        return Err(error);
    }
    let _session_invocation = CodexSessionInvocation::register(&config.session_id, &launch_id);
    if recovered_claim.is_none() {
        if let Err(error) = record_codex_run(
            &config,
            &launch_id,
            pid,
            process_group_id,
            Some(&provider_thread_id),
            thread_path.as_deref(),
            stdout_path,
            stderr_path,
            argv,
            false,
        ) {
            crate::console_lifecycle::unregister(&launch_id);
            runtime
                .sink
                .post_terminal(
                    "run_failed",
                    None,
                    Some(error.to_string()),
                    &launch_id,
                    InvocationState::Closed,
                    0,
                )
                .await;
            finish_runtime_turn(runtime, &config.session_id, &config.run_id).await;
            return Err(error);
        }
    }
    rpc.checkpoint_for(&config.run_id);
    codex_console_input_registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("Codex input registry poisoned"))?
        .insert(launch_id.clone(), input.clone());

    let mut current_config = config;
    let mut current_warm_hit = warm_hit;
    let mut current_leased_at = leased_at;
    let mut next_start_reply = None;
    let mut next_starting = starting;
    let mut resumed_turn_id = resumed_turn_id;
    let mut parked = invocation.state() == InvocationState::Parked;
    let mut pre_resolved_turn_wire: Option<Option<(Option<String>, Option<String>)>> = None;
    'turns: loop {
        if !parked {
            let turn_result = async {
                let is_fresh_turn = resumed_turn_id.is_none();
                let req_model = normalized_optional(&current_config.model);
                let req_effort = normalized_optional(&current_config.effort)
                    .map(|effort| effort.to_ascii_lowercase());
                let turn_wire = if is_fresh_turn {
                    let resolved = match pre_resolved_turn_wire.take() {
                        Some(resolved) => resolved,
                        None => resolve_codex_turn_settings_for_config(
                            &provider_thread_id,
                            &applied_settings,
                            &current_config,
                        )?,
                    };
                    if resolved.is_some() {
                        if applied_settings.model
                            != crate::console_rpc::AppliedSetting::Known(req_model.clone())
                        {
                            applied_settings.model = crate::console_rpc::AppliedSetting::Unknown;
                        }
                        if applied_settings.effort
                            != crate::console_rpc::AppliedSetting::Known(req_effort.clone())
                        {
                            applied_settings.effort = crate::console_rpc::AppliedSetting::Unknown;
                        }
                        *shared_applied_settings
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = applied_settings.clone();
                        if let Some(dir) = run_dir {
                            let _ = applied_settings.save(dir);
                        }
                    }
                    resolved
                } else {
                    None
                };
                let (wire_model, wire_effort) = turn_wire.clone().unwrap_or((None, None));
                let boundary = run_app_server_turn(
                    rpc,
                    &provider_thread_id,
                    thread_path.as_deref(),
                    &runtime.sink,
                    &current_config.prompt,
                    &current_config.image_paths,
                    wire_model.as_deref(),
                    wire_effort.as_deref(),
                    &mut projection,
                    current_warm_hit,
                    current_leased_at,
                    next_start_reply.take(),
                    next_starting.take(),
                    resumed_turn_id.take(),
                    turn_wire.is_some().then(|| {
                        let req_model = req_model.clone();
                        let req_effort = req_effort.clone();
                        let wire_model_sent = wire_model.clone();
                        let wire_effort_sent = wire_effort.clone();
                        let shared = shared_applied_settings.clone();
                        let run_dir = run_dir.map(Path::to_path_buf);
                        Box::new(move || {
                            let mut guard =
                                shared.lock().unwrap_or_else(|error| error.into_inner());
                            guard.model = crate::console_rpc::AppliedSetting::Known(req_model);
                            guard.effort = crate::console_rpc::AppliedSetting::Known(req_effort);
                            if let Some(model) = wire_model_sent {
                                guard.active_model = Some(model);
                            }
                            if let Some(effort) = wire_effort_sent {
                                guard.active_effort = Some(effort);
                            }
                            if let Some(dir) = run_dir.as_deref() {
                                let _ = guard.save(dir);
                            }
                        }) as Box<dyn FnOnce() + Send>
                    }),
                )
                .await?;
                // Sync local `applied_settings` from `shared_applied_settings`
                // so only a real `turn/start` ack updates it; slash commands
                // that skip `turn/start` leave the previous settings intact.
                applied_settings = shared_applied_settings
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                observe_codex_boundary(
                    rpc,
                    &provider_thread_id,
                    &runtime.sink,
                    &mut projection,
                    boundary,
                )
                .await
            }
            .await;
            let pending = match turn_result {
                Ok(Boundary::Running(id)) => {
                    // Same Longhouse run, new native turn. Rebind controls without
                    // submitting input, releasing the writer or publishing idle.
                    resumed_turn_id = Some(id);
                    rpc.release_checkpoint_barrier();
                    continue 'turns;
                }
                Ok(Boundary::Idle(pending)) => pending,
                Err(error) => {
                    let interrupted = error
                        .chain()
                        .any(|cause| cause.is::<CodexTurnInterrupted>());
                    let terminal_state = if interrupted {
                        "run_cancelled"
                    } else {
                        "run_failed"
                    };
                    let auth_reason = error.chain().find_map(|cause| {
                        cause
                            .downcast_ref::<CodexTurnFailure>()
                            .and_then(|failure| failure.auth_reason)
                    });
                    let fence_reason = if interrupted {
                        "run_cancelled"
                    } else if let Some(auth) = auth_reason {
                        auth
                    } else {
                        match crate::turn_claims::default_registry()
                            .and_then(|registry| registry.read(&current_config.run_id))
                            .map(|claim| claim.prompt_fence)
                        {
                            Ok(crate::turn_claims::PromptFence::Unsent) => "provider_launch_failed",
                            Ok(crate::turn_claims::PromptFence::WriteIntended) => {
                                "delivery_unknown"
                            }
                            Ok(crate::turn_claims::PromptFence::Accepted) => terminal_state,
                            Err(_) => "delivery_unknown",
                        }
                    };
                    // A warm worker's stderr can predate this turn by hours.
                    let detail = (!interrupted).then(|| format!("{error:#}"));
                    let pending_count = invocation.pending_count();
                    invocation.take_active_turn();
                    runtime
                        .sink
                        .post_terminal_with_reason(
                            terminal_state,
                            fence_reason,
                            None,
                            detail,
                            &launch_id,
                            InvocationState::Closed,
                            pending_count,
                        )
                        .await;
                    finish_runtime_turn(
                        runtime,
                        &current_config.session_id,
                        &current_config.run_id,
                    )
                    .await;
                    invocation.process_exited();
                    if let Ok(registry) = crate::turn_claims::default_registry() {
                        let _ = registry.record_invocation_state(
                            &current_config.run_id,
                            "closed",
                            pending_count,
                        );
                    }
                    rpc.release_checkpoint_barrier();
                    crate::console_lifecycle::unregister(&launch_id);
                    return Ok(());
                }
            };
            invocation.replace_pending(pending, Vec::new());
            let idle_signal = codex_idle_signal_for_run(&current_config.run_id);
            let outcome = invocation
                .idle(idle_signal)
                .or_else(|| invocation.finish_pending_user_input())
                .context("Codex Console idle arrived without an active turn")?;
            let invocation_state = outcome.invocation_state;
            complete_codex_idle(&invocation, &runtime.sink, outcome).await;
            rpc.release_checkpoint_barrier();
            if invocation_state == InvocationState::Closed {
                invocation.process_exited();
                crate::console_lifecycle::unregister(&launch_id);
                finish_runtime_turn(runtime, &current_config.session_id, &current_config.run_id)
                    .await;
                return Ok(());
            }
        } else {
            // Its previous turn was already published. Recover only the
            // background work and never reissue that turn.
            // The boundary reader will publish any active native turn
            // reconstructed from the log as a wake before accepting input.
            resumed_turn_id = None;
            rpc.release_checkpoint_barrier();
        }

        loop {
            let waiting = invocation.pending_wake_id();
            tokio::select! {
                biased;
                message = control_rx.recv() => {
                    match message {
                        Some(CodexConsoleInputControl::Start(start)) => {
                            // Validate and resolve reset-to-Default settings
                            // BEFORE accepting a fresh turn or tearing down the
                            // previous runtime turn, so a refusal keeps the
                            // invocation Parked and never kills live background
                            // work. Wake turns bind an already-running native
                            // turn and do not call `turn/start`.
                            let resolved = if resumed_turn_id.is_none() {
                                match resolve_codex_turn_settings_for_config(
                                    &provider_thread_id,
                                    &applied_settings,
                                    &start.config,
                                ) {
                                    Ok(resolved) => Some(resolved),
                                    Err(error) => {
                                        let _ = start.reply.send(Err(error.to_string()));
                                        continue;
                                    }
                                }
                            } else {
                                None
                            };
                            finish_runtime_turn(runtime, &current_config.session_id, &current_config.run_id).await;
                            current_config = start.config;
                            runtime = match start_runtime_turn(&current_config) {
                                Ok(runtime) => runtime,
                                Err(error) => {
                                    let _ = start.reply.send(Err(error.to_string()));
                                    return Err(error);
                                }
                            };
                            current_warm_hit = false;
                            current_leased_at = std::time::Instant::now();
                            parked = false;
                            pre_resolved_turn_wire = resolved;
                            next_start_reply = Some(start.reply);
                            continue 'turns;
                        }
                        Some(CodexConsoleInputControl::Close) | None => {
                            let pending_count = invocation.pending_count();
                            invocation.process_exited();
                            if let Ok(registry) = crate::turn_claims::default_registry() {
                                let _ = registry.record_invocation_state(
                                    &invocation.latest_turn().run_id,
                                    "closed",
                                    pending_count,
                                );
                            }
                            crate::console_lifecycle::unregister(&launch_id);
                            finish_runtime_turn(runtime, &current_config.session_id, &current_config.run_id).await;
                            return Ok(());
                        }
                    }
                }
                boundary = async {
                    if let Some(wake) = waiting {
                        // The host might be down. Keep answering Codex, and
                        // retire an unbound wake only on its own completion.
                        loop {
                            let value = rpc.next_observed().await?;
                            if invocation.pending_wake_id().as_ref() != Some(&wake) {
                                rpc.held_frame = Some(value);
                                return std::future::pending().await;
                            }
                            if jsonrpc::is_server_request(&value) {
                                rpc.answer_observed_request(&value).await;
                                continue;
                            }
                            let completed = value["method"] == "turn/completed"
                                && json_string(&value, &["params", "turn", "id"]) == resumed_turn_id;
                            if completed && invocation.expire_pending_wake(&wake, completed_idle()).is_none() {
                                rpc.held_frame = Some(value);
                                return std::future::pending().await;
                            }
                            projection.apply(&value);
                            rpc.seq += 1;
                            rpc.checkpoint();
                            if completed {
                                resumed_turn_id = None;
                                break;
                            }
                        }
                    }
                    observe_codex_boundary(rpc, &provider_thread_id, &runtime.sink, &mut projection, BoundarySource::Parked).await
                }, if resumed_turn_id.is_none() || waiting.is_some() => {
                    match boundary {
                        Ok(Boundary::Running(id)) => {
                            // A genuine provider wake after we published a
                            // parked turn. Bind it without writing turn/start.
                            resumed_turn_id = Some(id.clone());
                            if let Some(wake) = invocation.response_started(json!({
                                "kind":"provider_turn_started", "turn_id":id
                            })) {
                                runtime.sink.post_wake_signal(&wake).await;
                            }
                        }
                        Ok(Boundary::Idle(items)) => {
                            let (changed, closed) = invocation.replace_pending(items, Vec::new());
                            if changed {
                                let _ = invocation.persist_pending_claim();
                                if let Some((_, snapshot)) = invocation.delegation_snapshot() {
                                    runtime.sink.post_delegation_snapshot(&launch_id,snapshot).await;
                                }
                            }
                            if !closed { continue; }
                            if let Ok(registry) = crate::turn_claims::default_registry() {
                                let _ = registry.record_invocation_state(&current_config.run_id,"closed",0);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Codex parked worker lost");
                            resumed_turn_id = None;
                        }
                    }
                    if resumed_turn_id.is_some() { continue; }
                    invocation.process_exited();
                    crate::console_lifecycle::unregister(&launch_id);
                    finish_runtime_turn(runtime, &current_config.session_id, &current_config.run_id).await;
                    return Ok(());
                }
            }
        }
    }
}

fn completed_idle() -> IdleSignal {
    IdleSignal {
        terminal_state: "run_completed".to_string(),
        exit_code: Some(0),
        stderr: None,
        terminal_reason: None,
    }
}

/// Choose the idle signal for a finished Codex turn. If a user message was
/// bound to a running native wake turn (`adopted_parked_invocation &&
/// start_stdout_offset.is_none()`) and the wake finished before the user steer
/// was accepted, fail the run honestly instead of reporting `run_completed`
/// (which the host would project as `delivered`).
fn codex_idle_signal_for_run(run_id: &str) -> IdleSignal {
    let Ok(claim) = crate::turn_claims::default_registry().and_then(|r| r.read(run_id)) else {
        return completed_idle();
    };
    if claim.origin.as_deref() == Some("user")
        && claim.adopted_parked_invocation
        && claim.start_stdout_offset.is_none()
        && claim.prompt_fence != crate::turn_claims::PromptFence::Accepted
    {
        let reason = match claim.prompt_fence {
            crate::turn_claims::PromptFence::Unsent => "provider_launch_failed",
            crate::turn_claims::PromptFence::WriteIntended => "delivery_unknown",
            crate::turn_claims::PromptFence::Accepted => unreachable!(),
        };
        return IdleSignal {
            terminal_state: "run_failed".to_string(),
            exit_code: None,
            stderr: Some(
                "Codex wake turn completed before the user message was accepted".to_string(),
            ),
            terminal_reason: Some(reason),
        };
    }
    completed_idle()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundarySource {
    ModelTurn,
    SynchronousCommand,
    Parked,
}

#[derive(Debug)]
enum Boundary {
    Running(String),
    Idle(Vec<PendingItem>),
}

/// A turn completion is a checkpoint, not permission to destroy the process.
/// Read the very same stream during drain and inventory. A new root turn
/// preempts even an outstanding query, whose late reply is harmless by id.
/// Keep the completion checkpoint pinned until we know which happened.
async fn observe_codex_boundary(
    rpc: &mut AppServerRpc,
    thread: &str,
    sink: &CodexExecRuntimeSink,
    projection: &mut AppServerProjection,
    source: BoundarySource,
) -> Result<Boundary> {
    let parked = source == BoundarySource::Parked;
    let mut probe = None;
    let mut candidate = None;
    let mut deadline = tokio::time::Instant::now()
        + if parked {
            Duration::from_millis(250)
        } else {
            Duration::ZERO
        };
    loop {
        if let Some(id) = &projection.active_turn {
            return Ok(Boundary::Running(id.clone()));
        }
        let value = tokio::select! {
            biased;
            value = rpc.next_observed() => value?,
            _ = tokio::time::sleep_until(deadline) => {
                if let Some(items) = candidate.take() {
                    return Ok(Boundary::Idle(items));
                }
                let id = rpc.ids.allocate();
                let request = jsonrpc::request(id, "thread/backgroundTerminals/list", json!({"threadId":thread}));
                if let Err(error) = rpc.write(&request).await {
                    tracing::warn!(%error, "Codex inventory unavailable, retaining worker");
                }
                probe = Some(id);
                deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                continue;
            }
        };
        if jsonrpc::is_server_request(&value) {
            rpc.answer_observed_request(&value).await;
        } else if value.get("method").is_some() {
            rpc.seq += 1;
            if parked {
                projection.apply(&value);
            } else {
                sink.post_app_server_event(rpc.seq, &value, projection)
                    .await;
            }
            rpc.checkpoint();
            // Never use an inventory requested before a change of state.
            if matches!(
                value["method"].as_str(),
                Some(
                    "thread/status/changed"
                        | "thread/goal/updated"
                        | "thread/goal/cleared"
                        | "turn/completed"
                        | "item/started"
                        | "item/completed"
                )
            ) {
                candidate = None;
                probe = None;
                deadline = tokio::time::Instant::now();
            }
        } else if probe.is_some() && jsonrpc::response_id(&value) == probe {
            probe = None;
            let result = &value["result"];
            let complete = value.get("error").is_none()
                && result["nextCursor"].is_null()
                && result["data"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(|r| r["itemId"].is_string()));
            if complete && !projection.goal_active && !projection.thread_active {
                // Keep reading *after* the snapshot too. Codex can put the
                // next turn immediately behind the response in the same pipe.
                let items = pending_command_items(projection, result);
                // A synchronous /rename or /goal clear never ran a model
                // turn. Wait for its inventory, without delaying the next
                // command behind a continuation it cannot schedule.
                if source == BoundarySource::SynchronousCommand || (parked && !items.is_empty()) {
                    return Ok(Boundary::Idle(items));
                }
                candidate = Some(items);
                deadline = tokio::time::Instant::now() + crate::console_lifecycle::drain_fence();
                continue;
            }
            if !complete {
                tracing::warn!(run_id = %sink.run_id, "Codex background inventory incomplete, retaining worker");
            }
            deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        }
    }
}

/// How long a Codex command that may open a model turn (a goal Codex starts
/// working, a compaction) has for that turn to start once its request is
/// answered. The app-server starts one at once when it does.
const CODEX_COMMAND_TURN_GRACE: Duration = Duration::from_secs(3);

/// Send a command's app-server request. `Some(turn id)` when a model turn
/// followed (the response names it, or a `turn/started` came within the
/// grace), `None` when the command ran without one.
async fn run_codex_command(
    rpc: &mut AppServerRpc,
    sink: &CodexExecRuntimeSink,
    projection: &mut AppServerProjection,
    method: &str,
    params: Value,
    turn: Option<bool>,
) -> Result<Option<String>> {
    let id = rpc.ids.allocate();
    let registry = crate::turn_claims::default_registry()
        .context("opening turn-claim registry before Codex command")?;
    registry
        .record_turn_start_window(&sink.run_id, rpc.read_offset, Some(id))
        .context("persisting Codex command start window")?;
    registry
        .record_prompt_write_intended(&sink.run_id)
        .context("persisting Codex pre-write delivery fence")?;
    let response = rpc
        .request_with_id(id, method, params, sink, projection)
        .await?;
    if let Some(turn_id) = json_string(&response, &["turn", "id"]) {
        return Ok(Some(turn_id));
    }
    if let Some(id) = &projection.active_turn {
        return Ok(Some(id.clone()));
    }
    if turn == Some(false) {
        return Ok(None);
    }
    let started = tokio::time::timeout(CODEX_COMMAND_TURN_GRACE, async {
        loop {
            let value = rpc.next_observed().await?;
            if jsonrpc::is_server_request(&value) {
                rpc.answer_observed_request(&value).await;
                rpc.checkpoint();
                continue;
            }
            rpc.seq += 1;
            sink.post_app_server_event(rpc.seq, &value, projection)
                .await;
            rpc.checkpoint();
            if value.get("method").and_then(Value::as_str) == Some("turn/started") {
                return Ok::<_, anyhow::Error>(json_string(&value, &["params", "turn", "id"]));
            }
        }
    })
    .await;
    started.unwrap_or(Ok(None))
}

#[allow(clippy::too_many_arguments)]
async fn run_app_server_turn(
    rpc: &mut AppServerRpc,
    provider_thread_id: &str,
    thread_path: Option<&str>,
    sink: &CodexExecRuntimeSink,
    prompt: &str,
    image_paths: &[PathBuf],
    model: Option<&str>,
    effort: Option<&str>,
    projection: &mut AppServerProjection,
    warm_hit: bool,
    leased_at: std::time::Instant,
    mut start_reply: Option<tokio::sync::oneshot::Sender<std::result::Result<(), String>>>,
    starting: Option<ConsoleStartingGuard>,
    existing_turn_id: Option<String>,
    mut on_turn_started: Option<Box<dyn FnOnce() + Send>>,
) -> Result<BoundarySource> {
    let starting_new_turn = existing_turn_id.is_none();
    if starting_new_turn {
        if let Ok(registry) = crate::turn_claims::default_registry() {
            let _ = registry.record_turn_start_window(&sink.run_id, rpc.read_offset, None);
        }
    }
    rpc.checkpoint_for(&sink.run_id);
    // A Codex command runs through the app-server request its TUI sends for it
    // (codex_slash), never as `turn/start` text; anything else is a message, a
    // `//` literal minus one slash.
    let command_request = if starting_new_turn {
        match crate::slash_input::command(prompt)
            .map(|command| crate::codex_slash::route(provider_thread_id, &command))
        {
            Some(crate::codex_slash::CodexSlash::Request {
                method,
                params,
                turn,
            }) => Some((method, params, turn)),
            Some(crate::codex_slash::CodexSlash::Refuse(reason)) => {
                // The turn start refuses these before the claim; never send
                // one to the model as text.
                if let Some(reply) = start_reply.take() {
                    let _ = reply.send(Err(reason.clone()));
                }
                anyhow::bail!("{reason}");
            }
            Some(crate::codex_slash::CodexSlash::Message) | None => None,
        }
    } else {
        None
    };
    let ran_command = command_request.is_some();
    let message = crate::slash_input::message_text(prompt);
    let mut awaiting_wake_steer_ack = false;
    let expected_turn_id = if let Some(turn_id) = existing_turn_id {
        // Bound to a running turn (background wake, user-bound wake, or
        // recovered monitor). A user message bound to a native wake has no
        // `start_stdout_offset` and is marked accepted only when its
        // `turn/steer` succeeds in the run loop; every other case (including a
        // recovered parked turn whose `turn/start` response was replayed from
        // stdout) already has its turn accepted by Codex.
        let is_pending_user_wake = crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&sink.run_id))
            .is_ok_and(|claim| {
                claim.origin.as_deref() == Some("user")
                    && claim.adopted_parked_invocation
                    && claim.start_stdout_offset.is_none()
                    && claim.prompt_fence != crate::turn_claims::PromptFence::Accepted
            });
        if is_pending_user_wake {
            awaiting_wake_steer_ack = true;
        } else {
            if let Ok(registry) = crate::turn_claims::default_registry() {
                let _ = registry.record_prompt_accepted(&sink.run_id);
            }
            sink.post_prompt_delivered().await;
        }
        turn_id
    } else if let Some((method, params, turn)) = command_request {
        sink.post_provider_binding(provider_thread_id, thread_path)
            .await;
        let command_name = crate::slash_input::command(prompt).map(|c| c.name);
        match run_codex_command(rpc, sink, projection, method, params, turn).await {
            Ok(Some(turn_id)) => {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.record_prompt_accepted(&sink.run_id);
                }
                if let Some(name) = &command_name {
                    sink.post_command_answer(name, Some(true)).await;
                } else {
                    sink.post_prompt_delivered().await;
                }
                turn_id
            }
            Ok(None) => {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.record_prompt_accepted(&sink.run_id);
                }
                if let Some(name) = &command_name {
                    sink.post_command_answer(name, (turn == Some(false)).then_some(false))
                        .await;
                } else {
                    sink.post_prompt_delivered().await;
                }
                // The command opened no model turn: the run ends here.
                if let Some(reply) = start_reply.take() {
                    let _ = reply.send(Ok(()));
                }
                drop(starting);
                return Ok(if turn == Some(false) {
                    BoundarySource::SynchronousCommand
                } else {
                    BoundarySource::ModelTurn
                });
            }
            Err(error) => {
                if error.chain().any(|cause| cause.is::<CodexRpcRefusal>()) {
                    if let Ok(registry) = crate::turn_claims::default_registry() {
                        let _ = registry.record_prompt_refused(&sink.run_id);
                    }
                }
                if let Some(reply) = start_reply.take() {
                    let _ = reply.send(Err(error.to_string()));
                }
                return Err(error);
            }
        }
    } else {
        sink.post_provider_binding(provider_thread_id, thread_path)
            .await;
        sink.post_latency_stage(
            "turn_start_write",
            json!({
                "warm_hit": warm_hit,
                "lease_to_write_ms": leased_at.elapsed().as_millis(),
            }),
        )
        .await;
        let turn_write_started = std::time::Instant::now();
        let mut turn_params = json!({
            "threadId": provider_thread_id,
            "input": crate::codex_attachments::build_user_input_items_from_paths(&message, image_paths),
        });
        if let (Some(path), Some(request)) = (thread_path, sink.client_request_id.as_deref()) {
            let marker = crate::input_identity::input_event_id(&sink.session_id, request);
            let cursor = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            turn_params["clientUserMessageId"] = json!(marker);
            let _ = sink.input_marker.set((PathBuf::from(path), cursor, marker));
        }
        if let Some(model) = model {
            turn_params["model"] = Value::String(model.to_string());
        }
        if let Some(effort) = effort {
            turn_params["effort"] = Value::String(effort.to_string());
        }
        let turn_start_id = rpc.ids.allocate();
        let fence_result = crate::turn_claims::default_registry()
            .context("opening turn-claim registry before Codex turn/start")
            .and_then(|registry| {
                registry
                    .record_turn_start_window(&sink.run_id, rpc.read_offset, Some(turn_start_id))
                    .context("persisting Codex turn/start window")?;
                registry
                    .record_prompt_write_intended(&sink.run_id)
                    .context("persisting Codex pre-write delivery fence")
            });
        if let Err(error) = fence_result {
            if let Some(reply) = start_reply.take() {
                let _ = reply.send(Err(error.to_string()));
            }
            return Err(error);
        }
        let turn_response = match rpc
            .request_with_id(turn_start_id, "turn/start", turn_params, sink, projection)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                if error.chain().any(|cause| cause.is::<CodexRpcRefusal>()) {
                    if let Ok(registry) = crate::turn_claims::default_registry() {
                        let _ = registry.record_prompt_refused(&sink.run_id);
                    }
                }
                if let Some(reply) = start_reply.take() {
                    let _ = reply.send(Err(error.to_string()));
                }
                return Err(error);
            }
        };
        sink.post_latency_stage(
            "turn_start_ack",
            json!({
                "warm_hit": warm_hit,
                "write_to_ack_ms": turn_write_started.elapsed().as_millis(),
            }),
        )
        .await;
        match json_string(&turn_response, &["turn", "id"]) {
            Some(turn_id) => {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.record_prompt_accepted(&sink.run_id);
                }
                sink.post_prompt_delivered().await;
                // Persist the newly active model/effort as soon as `turn/start`
                // is acknowledged so a daemon restart mid-turn never loses it.
                if let Some(record_started) = on_turn_started.take() {
                    record_started();
                }
                turn_id
            }
            None => {
                let error = anyhow::anyhow!("Codex app-server turn/start omitted turn.id");
                if let Some(reply) = start_reply.take() {
                    let _ = reply.send(Err(error.to_string()));
                }
                return Err(error);
            }
        }
    };
    if starting_new_turn {
        sink.post_phase("thinking", None).await;
        if !ran_command {
            sink.post_live_user_item(&message).await;
        }
    }
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<ConsoleControl>();
    let mut interrupt_requested = false;
    if let Ok(mut registry) = console_steer_registry().lock() {
        registry.insert(sink.run_id.clone(), steer_tx);
    }
    let _steer_registration = ConsoleSteerRegistration(sink.run_id.clone());
    if let Some(reply) = start_reply.take() {
        let _ = reply.send(Ok(()));
    }
    drop(starting);
    let mut pending_steers: HashMap<
        u64,
        (
            tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
            String,
        ),
    > = HashMap::new();

    let turn_outcome = async {
        loop {
            let value = tokio::select! {
                value = rpc.next_observed() => value?,
                Some(control) = steer_rx.recv() => {
                    let id = rpc.ids.allocate();
                    let (request, reply) = match control {
                        ConsoleControl::Steer {
                            text,
                            image_paths,
                            reply,
                        } => (
                            jsonrpc::request(
                                id,
                                "turn/steer",
                                json!({
                                    "threadId": provider_thread_id,
                                    "expectedTurnId": expected_turn_id,
                                    "input": crate::codex_attachments::build_user_input_items_from_paths(&text, &image_paths),
                                }),
                            ),
                            reply,
                        ),
                        ConsoleControl::Interrupt { reply } => {
                            interrupt_requested = true;
                            (
                                jsonrpc::request(
                                    id,
                                    "turn/interrupt",
                                    json!({"threadId": provider_thread_id, "turnId": expected_turn_id}),
                                ),
                                reply,
                            )
                        }
                        ConsoleControl::Command { command, reply } => {
                            match crate::codex_slash::route(provider_thread_id, &command) {
                                crate::codex_slash::CodexSlash::Request {
                                    method,
                                    params,
                                    turn: Some(false),
                                } => (jsonrpc::request(id, method, params), reply),
                                // The engine admits only these; any other
                                // waits for the turn's end.
                                _ => {
                                    let _ = reply.send(Err("turn_not_steerable".to_string()));
                                    continue;
                                }
                            }
                        }
                    };
                    match rpc.write(&request).await {
                        Ok(()) => {
                            let method = request["method"].as_str().unwrap_or("turn/steer");
                            pending_steers.insert(id, (reply, method.to_string()));
                        }
                        Err(error) => {
                            let _ = reply.send(Err(format!("control write failed: {error}")));
                        }
                    }
                    continue;
                }
            };
            if value.get("method").is_none() {
                if let Some((reply, method)) =
                    jsonrpc::response_id(&value).and_then(|id| pending_steers.remove(&id))
                {
                    let outcome = match jsonrpc::response_error(&value, &method) {
                        Some(message) => Err(message),
                        None => Ok(()),
                    };
                    if method == "turn/steer" && awaiting_wake_steer_ack {
                        awaiting_wake_steer_ack = false;
                        if outcome.is_ok() {
                            if let Ok(registry) = crate::turn_claims::default_registry() {
                                let _ = registry.record_prompt_accepted(&sink.run_id);
                            }
                            sink.post_prompt_delivered().await;
                        } else if let Ok(registry) = crate::turn_claims::default_registry() {
                            let _ = registry.record_prompt_refused(&sink.run_id);
                        }
                    }
                    // A command run inside the turn changes nothing about it.
                    if outcome.is_ok() && matches!(method.as_str(), "turn/steer" | "turn/interrupt") {
                        sink.post_phase("thinking", None).await;
                    }
                    let _ = reply.send(outcome);
                    rpc.checkpoint();
                    continue;
                }
            }
            if jsonrpc::is_server_request(&value) {
                rpc.answer_observed_request(&value).await;
                rpc.checkpoint();
                continue;
            }
            rpc.seq += 1;
            sink.post_app_server_event(rpc.seq, &value, projection).await;
            if value.get("method").and_then(Value::as_str) == Some("turn/completed") {
                rpc.defer_checkpoint_through_turn_completion();
            } else {
                rpc.checkpoint();
            }
            if value.get("method").and_then(Value::as_str) == Some("turn/completed") {
                let completed_turn_id = json_string(&value, &["params", "turn", "id"])
                    .unwrap_or_default();
                if completed_turn_id != expected_turn_id {
                    tracing::warn!(%completed_turn_id, %expected_turn_id, "Ignoring a stale Codex completion");
                    rpc.release_checkpoint_barrier();
                    continue;
                }
                let status = json_string(&value, &["params", "turn", "status"])
                    .unwrap_or_else(|| "unknown".to_string());
                if status == "interrupted" && interrupt_requested {
                    if let Some(path) = thread_path {
                        sink.wake_transcript_shipper(path, &completed_turn_id, "turn_interrupted")
                            .await;
                    }
                    return Err(anyhow::Error::new(CodexTurnInterrupted));
                }
                if status != "completed" {
                    Err(codex_turn_failure(&status, &value))?;
                }
                if let Some(path) = thread_path {
                    sink.wake_transcript_shipper(path, &completed_turn_id, "turn_completed")
                        .await;
                } else {
                    eprintln!(
                        "[codex-exec] latency stage=durable_wake_miss session={} run={} provider_turn={} reason=path_missing",
                        sink.session_id, sink.run_id, completed_turn_id
                    );
                }
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    drop(_steer_registration);
    for (_, (reply, method)) in pending_steers.drain() {
        let code = pending_steer_drain_code(turn_outcome.is_ok(), &method);
        let _ = reply.send(Err(code.to_string()));
    }
    while let Ok(control) = steer_rx.try_recv() {
        let (ConsoleControl::Steer { reply, .. }
        | ConsoleControl::Interrupt { reply }
        | ConsoleControl::Command { reply, .. }) = control;
        let _ = reply.send(Err("turn_ended".to_string()));
    }
    turn_outcome.map(|()| BoundarySource::ModelTurn)
}
/// Classify an already-written pending steer when the Codex monitor loop ends.
/// Only an observed `turn/completed` (`turn_completed == true`) proves the
/// turn ended before taking the steer; an RPC error or worker exit leaves the
/// outcome unknown so callers never auto-start a duplicate turn.
fn pending_steer_drain_code(turn_completed: bool, method: &str) -> &'static str {
    if turn_completed && matches!(method, "turn/steer" | "turn/interrupt") {
        "turn_ended"
    } else {
        "steer_outcome_unknown"
    }
}

fn retain_surviving_codex_invocation(launch_id: &str) {
    let recovery = (|| -> Result<()> {
        let registry = crate::turn_claims::default_registry()?;
        let claims = registry.list_all_shared()?;
        if let Some(claim) = claims.iter().rev().find(|claim| {
            claim.provider == "codex"
                && claim.adapter.as_deref() == Some(CODEX_EXEC_ADAPTER)
                && claim.launch_id.as_deref() == Some(launch_id)
        }) {
            registry.record_shutdown_survived(&claim.run_id, claim.pending_count)?;
        }
        Ok(())
    })();
    if let Err(error) = recovery {
        tracing::warn!(%error, launch_id, "Could not retain surviving Codex invocation for recovery");
    }
}

async fn shutdown_worker_process_group_verified(child: &mut Child, pgid: Option<i32>) -> bool {
    let outcome = crate::process_group::shutdown_owned_child(
        child,
        pgid,
        crate::process_group::DEFAULT_GRACE,
    )
    .await;
    if !outcome.is_gone() {
        tracing::warn!(
            pgid = pgid.unwrap_or_default(),
            outcome = outcome.as_str(),
            "Codex worker process group survived SIGKILL"
        );
    }
    outcome.is_gone()
}

async fn shutdown_worker_process_group(child: &mut Child, pgid: Option<i32>) -> Result<()> {
    let _ = shutdown_worker_process_group_verified(child, pgid).await;
    Ok(())
}

/// How long shutdown may wait for console workers to settle.
///
/// Shutdown has to terminate. A worker whose unregister never runs — an
/// aborted task, a process reaped out from under the pool — would otherwise
/// hold the daemon open forever, and the daemon awaits this before returning
/// from its SIGTERM path.
const CONSOLE_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

/// Wait for a pool notification that was armed while the pool lock was held.
///
/// `notify_waiters` stores no permit, and a `Notified` future does not register
/// interest until it is first polled. Building the future under the lock and
/// awaiting it after the lock is released therefore loses every wakeup that
/// lands in between — which is exactly when the notifiers fire, because both
/// update the pool, release the lock, and only then notify. The caller arms the
/// future under the lock so this can only wait for a notification still to come.
async fn await_pool_settle(
    wait: std::pin::Pin<Box<tokio::sync::futures::OwnedNotified>>,
    deadline: tokio::time::Instant,
    stage: &str,
) -> bool {
    if tokio::time::timeout_at(deadline, wait).await.is_err() {
        eprintln!("[codex-exec] shutdown proceeding while {stage} is still outstanding");
        return false;
    }
    true
}

pub async fn shutdown_codex_console_worker_pool() {
    shutdown_codex_console_worker_pool_within(CONSOLE_SHUTDOWN_BUDGET).await;
}

async fn shutdown_codex_console_worker_pool_within(budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let wait = {
            let mut pool = console_worker_pool().lock().await;
            pool.shutting_down = true;
            if pool.spawning == 0 {
                None
            } else {
                let mut wait = Box::pin(pool.spawn_finished.clone().notified_owned());
                wait.as_mut().enable();
                Some(wait)
            }
        };
        let Some(wait) = wait else { break };
        if !await_pool_settle(wait, deadline, "a warm-worker spawn").await {
            break;
        }
    }
    let (workers, unclaimed_groups) = {
        let mut pool = console_worker_pool().lock().await;
        // A Machine Agent restart is invisible to a running turn
        // (the engine ends a provider process only for an explicit Stop or the
        // normal close; a reboot is the exception). The live worker registry is
        // authoritative: every registered invocation carries a durable claim
        // written at spawn, and the next engine adopts its process by PID,
        // start time and boot identity or settles it. Shutdown never decides
        // from claim files whether to kill a running invocation; only idle
        // warm-pool workers and a leased worker not yet registered are stopped.
        let active = std::mem::take(&mut pool.active_process_groups);
        let mut unclaimed = Vec::new();
        for (pid, (pgid, launch_id)) in active {
            if let Some(launch_id) = launch_id {
                tracing::info!(
                    pid,
                    launch_id = launch_id.as_ref(),
                    "Leaving Codex Console worker running for the next Machine Agent to adopt"
                );
            } else {
                unclaimed.push(pgid);
            }
        }
        (std::mem::take(&mut pool.workers), unclaimed)
    };
    for pgid in unclaimed_groups {
        let outcome =
            crate::process_group::shutdown_group(pgid, crate::process_group::DEFAULT_GRACE).await;
        if !outcome.is_gone() {
            tracing::warn!(
                pgid,
                outcome = outcome.as_str(),
                "Unclaimed Codex console process group survived SIGKILL during shutdown"
            );
        }
    }
    for mut worker in workers {
        if let Err(err) = shutdown_worker_process_group(&mut worker.child, worker.pgid).await {
            eprintln!(
                "[codex-exec] warm worker shutdown failed pid={} error={err}",
                worker.pid.unwrap_or(0)
            );
        }
    }
}

impl AppServerRpc {
    fn open(
        fifo_path: PathBuf,
        stdout_path: &Path,
        read_offset: u64,
        ids: RequestIds,
        seq: u64,
        process_group_id: i32,
    ) -> Result<Self> {
        let mut stdout = std::fs::File::open(stdout_path)?;
        stdout.seek(SeekFrom::Start(read_offset))?;
        Ok(Self {
            owner_thread: None,
            fifo_path,
            stdout_path: stdout_path.to_path_buf(),
            stdout,
            read_offset,
            last_message_start_offset: read_offset,
            pending_bytes: Vec::new(),
            held_frame: None,
            checkpoint_run_id: None,
            checkpoint_barrier: None,
            ids,
            seq,
            process_group: Some(process_group_id),
        })
    }

    fn checkpoint_for(&mut self, run_id: &str) {
        self.checkpoint_run_id = Some(run_id.to_string());
        self.checkpoint();
    }

    fn checkpoint(&self) {
        let Some(run_id) = self.checkpoint_run_id.as_deref() else {
            return;
        };
        let (offset, seq) = self
            .checkpoint_barrier
            .unwrap_or((self.read_offset, self.seq));
        if let Ok(registry) = crate::turn_claims::default_registry() {
            let _ = registry.mark_projection_checkpoint(run_id, offset, seq);
        }
    }

    fn defer_checkpoint_through_turn_completion(&mut self) {
        self.checkpoint_barrier =
            Some((self.last_message_start_offset, self.seq.saturating_sub(1)));
        self.checkpoint();
    }

    fn release_checkpoint_barrier(&mut self) {
        self.checkpoint_barrier = None;
        self.checkpoint();
    }

    async fn write(&mut self, value: &Value) -> Result<()> {
        crate::console_rpc::write_command(&self.fifo_path, value).await
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write(&jsonrpc::notification(method, params)).await
    }

    /// Send a request and read until its response, answering server requests
    /// and posting every other message to `sink` along the way.
    async fn request(
        &mut self,
        method: &str,
        params: Value,
        sink: &CodexExecRuntimeSink,
        projection: &mut AppServerProjection,
    ) -> Result<Value> {
        let id = self.ids.allocate();
        self.request_with_id(id, method, params, sink, projection)
            .await
    }

    async fn request_with_id(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        sink: &CodexExecRuntimeSink,
        projection: &mut AppServerProjection,
    ) -> Result<Value> {
        self.write(&jsonrpc::request(id, method, params)).await?;
        loop {
            let value = self.next_observed().await?;
            if jsonrpc::response_id(&value) == Some(id) && value.get("method").is_none() {
                self.checkpoint();
                if let Some(message) = jsonrpc::response_error(&value, method) {
                    return Err(anyhow::Error::new(CodexRpcRefusal { message }));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            if jsonrpc::is_server_request(&value) {
                self.answer_observed_request(&value).await;
                self.checkpoint();
                continue;
            }
            self.seq += 1;
            sink.post_app_server_event(self.seq, &value, projection)
                .await;
            if value.get("method").and_then(Value::as_str) == Some("turn/completed") {
                self.defer_checkpoint_through_turn_completion();
            } else {
                self.checkpoint();
            }
        }
    }

    // Once Codex owns a turn, a parser or file read error is a failure of
    // observation. Only a proven process exit should terminate the monitor.
    async fn next_observed(&mut self) -> Result<Value> {
        if let Some(value) = self.held_frame.take() {
            return Ok(value);
        }
        loop {
            match self.next_value().await {
                Err(error) if error.is::<serde_json::Error>() => {
                    tracing::warn!(
                        offset = self.last_message_start_offset,
                        "Skipping malformed Codex record"
                    );
                }
                Err(error) if error.is::<std::io::Error>() => {
                    tracing::warn!(%error, "Retrying Codex output read");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                other => return other,
            }
        }
    }

    async fn answer_observed_request(&mut self, request: &Value) {
        if let Err(error) = self.respond_to_server_request(request).await {
            tracing::warn!(%error, "Codex request reply failed, continuing observation");
        }
    }

    async fn next_value(&mut self) -> Result<Value> {
        loop {
            if let Some(line_end) = self.pending_bytes.iter().position(|byte| *byte == b'\n') {
                let line = self.pending_bytes.drain(..=line_end).collect::<Vec<_>>();
                self.last_message_start_offset = self.read_offset;
                self.read_offset = self.read_offset.saturating_add(line.len() as u64);
                if line[..line_end].iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let value: Value =
                    serde_json::from_slice(&line[..line_end]).with_context(|| {
                        format!(
                            "invalid Codex app-server JSON: {}",
                            String::from_utf8_lossy(&line[..line_end])
                        )
                    })?;
                if foreign_notification(&value, self.owner_thread.as_deref()) {
                    self.checkpoint();
                    continue;
                }
                return Ok(value);
            }

            let mut chunk = [0; 8192];
            let bytes_read = self.stdout.read(&mut chunk)?;
            if bytes_read == 0 {
                if self
                    .process_group
                    .is_some_and(|pgid| !crate::process_group::group_has_running_member(pgid))
                {
                    // Read once more: the worker may have written its last
                    // line just before it went.
                    let bytes_read = self.stdout.read(&mut chunk)?;
                    if bytes_read == 0 {
                        return Err(CodexAppServerExited.into());
                    }
                    self.pending_bytes.extend_from_slice(&chunk[..bytes_read]);
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            } else {
                self.pending_bytes.extend_from_slice(&chunk[..bytes_read]);
            }
        }
    }

    async fn respond_to_server_request(&mut self, request: &Value) -> Result<()> {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let Some(result) = jsonrpc::console_bypass_answer(method, &params) else {
            tracing::warn!(method, "Unsupported Codex request, retaining worker");
            return self
                .write(
                    &json!({"id":id,"error":{"code":-32601,"message":"Unsupported client method"}}),
                )
                .await;
        };
        self.write(&jsonrpc::response(id, result)).await
    }
}

#[derive(Debug)]
struct CodexTurnFailure {
    message: String,
    auth_reason: Option<&'static str>,
}

impl std::fmt::Display for CodexTurnFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CodexTurnFailure {}

/// Preserve Codex's structured turn error so the terminal event can carry its auth code.
fn codex_turn_failure(status: &str, completed: &Value) -> CodexTurnFailure {
    let message = match json_string(completed, &["params", "turn", "error", "message"]) {
        Some(message) => format!("Codex turn ended with status {status}: {message}"),
        None => format!("Codex turn ended with status {status}"),
    };
    CodexTurnFailure {
        message,
        auth_reason: crate::provider_auth::codex_turn_error_reason(completed),
    }
}

fn json_string(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str().map(str::to_string)
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

impl CodexExecRuntimeSink {
    async fn post_latency_stage(&self, stage: &str, metrics: Value) {
        eprintln!(
            "[codex-exec] latency stage={stage} session={} run={} turn={} metrics={metrics}",
            self.session_id,
            self.run_id,
            self.turn_id.as_deref().unwrap_or("unknown"),
        );
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("console:latency:{}:{}", self.run_id, stage),
            "payload": {
                "progress_kind": "console_latency_stage",
                "stage": stage,
                "metrics": metrics,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            }
        })])
        .await;
    }

    async fn post_prompt_delivered(&self) {
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("codex-exec:{}:{}:prompt_delivered", self.session_id, self.run_id),
            "payload": {
                "progress_kind": crate::omp_print::PROMPT_DELIVERED_PROGRESS,
                "managed_transport": CODEX_EXEC_RUNTIME_SOURCE,
                "execution_lifetime": "persistent",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            }
        })])
        .await;
    }

    /// Codex answered the command this run started with: the provider took
    /// it, and whether it opened a model turn. Hosted keeps the answer on the
    /// message's receipt, as it does for a command sent into a running turn.
    async fn post_command_answer(&self, name: &str, turn_started: Option<bool>) {
        let mut command = json!({ "name": name, "ran": true });
        if let Some(started) = turn_started {
            command["turn_started"] = json!(started);
        }
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("console:command-answer:{}", self.run_id),
            "payload": {
                "progress_kind": crate::omp_print::PROMPT_DELIVERED_PROGRESS,
                "command": command,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            }
        })])
        .await;
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>) {
        // One slot per session: the daemon records the local ledger from it
        // and sends it. A tool start is a transition of its own because the
        // tool name is part of the statement, so it publishes immediately.
        let observed_at = Utc::now();
        crate::status_slot::publish_console_phase(
            "codex",
            CODEX_EXEC_RUNTIME_SOURCE,
            &self.session_id,
            &self.run_id,
            &observed_at.to_rfc3339(),
            phase,
            tool_name.as_deref(),
            json!({
                "execution_lifetime": "persistent",
                "thread_id": self.thread_id,
                "device_id": self.machine_name,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            }),
        );
    }

    async fn post_live_user_item(&self, text: &str) {
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_console_live",
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("console:user:{}", self.run_id),
            "payload": {
                "progress_kind": "console_live_user_item",
                "managed_transport": "codex_app_server",
                "execution_lifetime": "persistent",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "text": text,
                "input_origin": {
                    "authored_via": "longhouse",
                    "client_request_id": self.client_request_id,
                    "turn_id": self.turn_id,
                    "run_id": self.run_id,
                },
            }
        })])
        .await;
    }

    async fn post_delegation_snapshot(&self, invocation_id: &str, snapshot: Value) {
        let observed_at = snapshot
            .get("observed_at")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "thread_id": self.thread_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "delegation_signal",
            "occurred_at": if observed_at.is_empty() { Utc::now().to_rfc3339() } else { observed_at.to_string() },
            "dedupe_key": format!("codex-console:{invocation_id}:{}:delegation:{observed_at}", self.run_id),
            "payload": {"delegation": snapshot}
        })])
        .await;
    }

    async fn post_wake_signal(&self, wake: &WakeRequest) {
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "thread_id": self.thread_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "wake_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("wake:{}", wake.wake_id),
            "payload": {
                "invocation_id": wake.invocation_id,
                "wake_id": wake.wake_id,
                "provider_thread_id": wake.provider_thread_id,
                "trigger": wake.trigger,
            }
        })])
        .await;
    }

    async fn post_app_server_event(
        &self,
        seq: u64,
        event: &Value,
        projection: &mut AppServerProjection,
    ) {
        self.post_progress(
            seq,
            json!({"progress_kind": "codex_app_server_jsonrpc", "seq": seq, "event": event}),
            None,
        )
        .await;

        for projected in projection.apply(event) {
            match projected {
                ProjectedAppServerEvent::Phase { phase, tool_name } => {
                    self.post_phase(phase, tool_name).await;
                }
                ProjectedAppServerEvent::AssistantItem {
                    item_id,
                    item_seq,
                    seq,
                    delta,
                    text,
                    completed,
                } => {
                    self.post_live_transcript(&item_id, item_seq, seq, &delta, &text, completed)
                        .await;
                }
                ProjectedAppServerEvent::ToolItem {
                    item_id,
                    tool_name,
                    command,
                    output,
                    status,
                    seq,
                    completed,
                } => {
                    self.post_live_tool_item(
                        &item_id, &tool_name, &command, &output, &status, seq, completed,
                    )
                    .await;
                }
            }
        }
    }

    async fn post_live_tool_item(
        &self,
        item_id: &str,
        tool_name: &str,
        command: &str,
        output: &str,
        status: &str,
        seq: u64,
        completed: bool,
    ) {
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_console_live",
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("console:tool:{}:{}:{}", self.run_id, item_id, seq),
            "payload": {
                "progress_kind": "console_live_tool_item",
                "managed_transport": "codex_app_server",
                "execution_lifetime": "persistent",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "item_id": item_id,
                "tool_name": (if crate::qa_fault::mutant("codex-console-tool-name") { Value::Null } else { json!(tool_name) }),
                "command": command,
                "output": output,
                "status": status,
                "seq": seq,
                "completed": completed,
            }
        })])
        .await;
    }

    async fn post_live_transcript(
        &self,
        item_id: &str,
        item_seq: u64,
        seq: u64,
        delta: &str,
        live_text: &str,
        item_completed: bool,
    ) {
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_bridge_live",
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("console:live:{}:{}:{}", self.run_id, item_id, item_seq),
            "payload": {
                "progress_kind": "bridge_live_transcript_delta",
                "managed_transport": "codex_app_server",
                "execution_lifetime": "persistent",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "item_id": item_id,
                "seq": seq,
                "item_seq": item_seq,
                "delta": delta,
                "live_text": live_text,
                "item_completed": item_completed,
                "turn_completed": false,
            }
        })])
        .await;
    }

    async fn post_provider_binding(&self, provider_thread_id: &str, source_path: Option<&str>) {
        self.persist_local_provider_binding(provider_thread_id, source_path);
        self.post_events(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "binding_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("codex-app-server:{}:{}:binding", self.session_id, self.run_id),
            "payload": {
                "provider_session_id": provider_thread_id,
                "provider_thread_id": provider_thread_id,
                "source_path": source_path,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            }
        })])
        .await;
    }

    /// The socket the daemon listens on. It is derived from the Longhouse
    /// home, not from `local_db_path`: a `--db` outside `$LONGHOUSE_HOME/agent`
    /// (simlab, scratch harnesses) put every wake next to a socket nobody
    /// listened on, so durable ingest waited out the periodic scan instead.
    fn transcript_wake_socket_path(&self) -> Option<PathBuf> {
        self.transcript_wake_socket
            .clone()
            .or_else(|| crate::config::get_agent_transcript_wake_socket_path().ok())
    }

    #[cfg(unix)]
    async fn wake_transcript_shipper(
        &self,
        source_path: &str,
        provider_turn_id: &str,
        wake_reason: &str,
    ) {
        let Some(socket_path) = self.transcript_wake_socket_path() else {
            eprintln!(
                "[codex-exec] latency stage=durable_wake_miss session={} run={} reason=socket_unresolved",
                self.session_id, self.run_id
            );
            return;
        };
        if !socket_path.exists() {
            eprintln!(
                "[codex-exec] latency stage=durable_wake_miss session={} run={} reason=socket_missing socket={}",
                self.session_id,
                self.run_id,
                socket_path.display()
            );
            return;
        }
        let payload = transcript_wake_payload(
            self,
            source_path,
            provider_turn_id,
            wake_reason,
            std::fs::metadata(source_path)
                .ok()
                .map(|metadata| metadata.len()),
        );
        let bytes = payload.to_string().into_bytes();
        let socket_display = socket_path.display().to_string();
        let write = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
            stream.set_write_timeout(Some(Duration::from_millis(50)))?;
            stream.write_all(&bytes)
        });
        match tokio::time::timeout(Duration::from_millis(75), write).await {
            Ok(Ok(Ok(()))) => eprintln!(
                "[codex-exec] latency stage=durable_wake_sent session={} run={} turn={} provider_turn={} path={}",
                self.session_id,
                self.run_id,
                self.turn_id.as_deref().unwrap_or("unknown"),
                provider_turn_id,
                source_path
            ),
            Ok(Ok(Err(err))) => eprintln!(
                "[codex-exec] latency stage=durable_wake_miss session={} run={} reason=connect_or_write_failed socket={} error={err}",
                self.session_id, self.run_id, socket_display
            ),
            Ok(Err(err)) => eprintln!(
                "[codex-exec] latency stage=durable_wake_miss session={} run={} reason=join_failed error={err}",
                self.session_id, self.run_id
            ),
            Err(_) => eprintln!(
                "[codex-exec] latency stage=durable_wake_miss session={} run={} reason=timeout socket={}",
                self.session_id, self.run_id, socket_display
            ),
        }
    }

    #[cfg(not(unix))]
    async fn wake_transcript_shipper(
        &self,
        _source_path: &str,
        _provider_turn_id: &str,
        _wake_reason: &str,
    ) {
    }

    async fn post_progress(
        &self,
        seq: u64,
        mut payload: Value,
        provider_thread_id: Option<String>,
    ) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "managed_transport".to_string(),
                Value::String(CODEX_EXEC_RUNTIME_SOURCE.to_string()),
            );
            obj.insert(
                "execution_lifetime".to_string(),
                Value::String("persistent".to_string()),
            );
        }
        let mut events = vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("codex-exec:{}:{}:stdout:{seq}", self.session_id, self.run_id),
            "payload": payload,
        })];
        if let Some(provider_thread_id) = provider_thread_id {
            events.push(json!({
                "runtime_key": format!("codex:{}", self.session_id),
                "session_id": self.session_id,
                "run_id": self.run_id,
                "thread_id": self.thread_id,
                "provider": "codex",
                "device_id": self.machine_name,
                "source": CODEX_EXEC_RUNTIME_SOURCE,
                "kind": "binding_signal",
                "occurred_at": Utc::now().to_rfc3339(),
                "dedupe_key": format!("codex-exec:{}:{}:binding", self.session_id, self.run_id),
                "payload": {
                    "provider_session_id": provider_thread_id,
                    "turn_id": self.turn_id,
                    "client_request_id": self.client_request_id,
                },
            }));
        }
        self.post_events(events).await;
    }

    async fn post_terminal(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr_tail: Option<String>,
        invocation_id: &str,
        invocation_state: InvocationState,
        pending_count: usize,
    ) {
        self.post_terminal_with_reason(
            terminal_state,
            terminal_state,
            exit_code,
            stderr_tail,
            invocation_id,
            invocation_state,
            pending_count,
        )
        .await;
    }

    async fn post_terminal_with_reason(
        &self,
        terminal_state: &str,
        terminal_reason: &str,
        exit_code: Option<i32>,
        stderr_tail: Option<String>,
        invocation_id: &str,
        invocation_state: InvocationState,
        pending_count: usize,
    ) {
        let observed_at = Utc::now();
        self.persist_local_phase("finished", None, observed_at);
        let mut terminal_event = json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "thread_id": self.thread_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "terminal_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": format!("codex-exec:{}:{}:terminal", self.session_id, self.run_id),
            "payload": {
                "managed_transport": CODEX_EXEC_RUNTIME_SOURCE,
                "execution_lifetime": "persistent",
                "terminal_state": terminal_state,
                "terminal_reason": terminal_reason,
                "terminal_source": CODEX_EXEC_RUNTIME_SOURCE,
                "exit_code": exit_code,
                "stderr_tail": stderr_tail,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "invocation": {
                    "id": invocation_id,
                    "state": invocation_state.as_str(),
                    "pending_count": pending_count,
                }
            }
        });
        if crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&self.run_id))
            .is_ok_and(|claim| claim.prompt_fence == crate::turn_claims::PromptFence::Accepted)
        {
            terminal_event["payload"]["prompt_delivered"] = json!(true);
        }
        // Reuse the durable terminal delivery. Never hold up turn/start or
        // infer an identity from repeated text when the marker is missing.
        if let Some((path, cursor, marker)) = self.input_marker.get().cloned() {
            if let Ok(Some(row)) = tokio::task::spawn_blocking(move || {
                crate::codex_bridge::rollout_user_row_from(&path, &marker, Some(cursor))
            })
            .await
            {
                terminal_event["payload"]["transcript_event_id"] = json!(row);
            }
        }
        let direct_event = crate::console_sink::deliver_terminal(
            "codex",
            CODEX_EXEC_RUNTIME_SOURCE,
            &self.session_id,
            &self.run_id,
            &self.outbox_dir,
            terminal_state,
            terminal_event,
        );
        // Keep the low-latency pump alongside the durable outbox handoff. It
        // receives the claim's exact stored event, not a freshly rebuilt retry.
        if let Some(event) = direct_event {
            self.post_events(vec![event]).await;
        }
    }

    fn persist_local_provider_binding(
        &self,
        provider_thread_id: &str,
        known_source_path: Option<&str>,
    ) {
        let source_path = known_source_path
            .map(PathBuf::from)
            .or_else(|| codex_rollout_path(provider_thread_id));
        if let Some(source_path) = source_path.as_deref() {
            // A local claim, not a database row: the daemon projects it into the
            // binding discovery reads, and the claim records the thread this
            // binding was made for. Without that thread the shipper cannot tell
            // a fork Longhouse started from one a managed parent left behind,
            // and it must assume the latter.
            if let Err(error) = crate::managed_source_claim::confirm_identity(
                &self.session_id,
                "codex",
                source_path,
                provider_thread_id,
                None,
                None,
            ) {
                eprintln!("[codex-exec] persist transcript claim failed: {error:#}");
            }
        }
        if let Ok(registry) = crate::turn_claims::default_registry() {
            let source = source_path.as_ref().map(|path| path.to_string_lossy());
            let _ =
                registry.mark_provider_binding(&self.run_id, provider_thread_id, source.as_deref());
        }
    }

    fn persist_local_phase(
        &self,
        phase: &str,
        tool_name: Option<String>,
        observed_at: chrono::DateTime<Utc>,
    ) {
        let Some(db_path) = self.local_db_path.as_deref() else {
            return;
        };
        if let Err(err) = crate::hook_outbox::enqueue_local_phase(
            db_path,
            &self.session_id,
            "codex",
            phase,
            tool_name.as_deref(),
            CODEX_EXEC_RUNTIME_SOURCE,
            &observed_at.to_rfc3339(),
            Some(self.run_id.as_str()),
        ) {
            eprintln!(
                "[codex-exec] enqueue local phase failed for {}: {err}",
                self.session_id
            );
        }
    }

    async fn post_events(&self, events: Vec<Value>) {
        // Acceptance testing drops a terminal here, on the real path, so the
        // detection can be proven rather than assumed. Disarmed unless a control
        // file names this exact session; see fault_injection.
        let events = crate::fault_injection::filter_runtime_events(events);
        if events.is_empty() {
            return;
        }
        let count = events.len();
        self.queued_events.fetch_add(count, Ordering::Relaxed);
        if events_are_critical(&events) {
            if self.critical_event_tx.send(events).await.is_err() {
                self.queued_events.fetch_sub(count, Ordering::Relaxed);
                eprintln!(
                    "[codex-exec] runtime critical event pump closed session={} run={} dropped_events={count}",
                    self.session_id, self.run_id
                );
            }
            return;
        }
        match self.event_tx.try_send(events) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                let remaining = self
                    .queued_events
                    .fetch_sub(count, Ordering::Relaxed)
                    .saturating_sub(count);
                eprintln!(
                    "[codex-exec] latency stage=runtime_queue_drop session={} run={} dropped_events={count} queued={remaining} reason=bounded_queue_full",
                    self.session_id, self.run_id
                );
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.queued_events.fetch_sub(count, Ordering::Relaxed);
                eprintln!(
                    "[codex-exec] runtime event pump closed session={} run={} dropped_events={count}",
                    self.session_id, self.run_id
                );
            }
        }
    }
}

const EVENT_PUMP_COALESCE_WINDOW: Duration = Duration::from_millis(8);
const EVENT_PUMP_MAX_BATCH: usize = 128;
// Measured on one 420 s Codex Console turn (2026-08-23): 7,918 runtime events
// attempted, 601 dropped on a full preview queue, 34 rejected. Preview events
// carry cumulative `live_text`, so bytes grow O(n^2) in message length.
const EVENT_PUMP_QUEUE_CAPACITY: usize = 256;
const EVENT_PUMP_CRITICAL_CAPACITY: usize = 64;
const EVENT_PUMP_POST_TIMEOUT: Duration = Duration::from_secs(5);
const EVENT_PUMP_POST_ATTEMPTS: u32 = 3;
/// How long end-of-run waits for the pump to finish its last batch.
///
/// This must exceed one batch's worst-case retry budget. When it did not, the
/// abort below could fire mid-retry and discard the terminal signal the hosted
/// console turn needs to settle.
const EVENT_PUMP_DRAIN_BUDGET: Duration =
    Duration::from_secs((EVENT_PUMP_POST_TIMEOUT.as_secs() + 1) * EVENT_PUMP_POST_ATTEMPTS as u64);

/// Whether a batch must take the never-drop queue.
///
/// Durability is decided by reconstructability, not importance: the transcript
/// is rebuildable from the provider's rollout, a turn ending is not. So state
/// bearing events and completed tool items or messages stay never-drop; only
/// previews and phase may coalesce or drop under backpressure (quality degrades,
/// correctness does not). Completed items stay critical until the archive repair
/// paths can rebuild them; removing this lane without that would make them
/// droppable. Activity and phase are deliberately not durable: a self-expiring
/// fact cannot also be guaranteed delivery, and a progress signal newer than a
/// terminal could clear terminal state.
///
/// Termination is an actuator: a terminal settles the Console FIFO and
/// dispatches the next turn, so terminate only on a durable terminal or exact
/// machine evidence the process is gone, never on a lease expiry.
fn events_are_critical(events: &[Value]) -> bool {
    events.iter().any(|event| {
        event_is_state_bearing(event)
            || matches!(
                json_string(event, &["payload", "progress_kind"]).as_deref(),
                Some("console_live_tool_item")
            ) && event
                .get("payload")
                .and_then(|payload| payload.get("completed"))
                .and_then(Value::as_bool)
                == Some(true)
            || event
                .get("payload")
                .and_then(|payload| payload.get("item_completed"))
                .and_then(Value::as_bool)
                == Some(true)
    })
}

fn shared_runtime_event_http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::runtime_http::client_builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(4)
            .build()
            .expect("static runtime event client configuration must be valid")
    })
}

async fn run_runtime_event_pump(
    api_url: String,
    api_token: String,
    session_id: String,
    run_id: String,
    mut receiver: mpsc::Receiver<Vec<Value>>,
    mut critical_receiver: mpsc::Receiver<Vec<Value>>,
    queued_events: Arc<AtomicUsize>,
    outbox_dir: PathBuf,
) {
    let http = shared_runtime_event_http_client();
    let url = format!(
        "{}/api/agents/runtime/events/batch",
        api_url.trim_end_matches('/')
    );
    loop {
        let first = tokio::select! {
            biased;
            event = critical_receiver.recv(),
                if !(critical_receiver.is_closed() && critical_receiver.is_empty()) => event,
            event = receiver.recv(),
                if !(receiver.is_closed() && receiver.is_empty()) => event,
            else => None,
        };
        let Some(first) = first else {
            if receiver.is_closed() && critical_receiver.is_closed() {
                break;
            }
            continue;
        };
        let queued_at = std::time::Instant::now();
        let mut events = first;
        if receiver.is_empty() && critical_receiver.is_empty() {
            tokio::time::sleep(EVENT_PUMP_COALESCE_WINDOW).await;
        }
        while events.len() < EVENT_PUMP_MAX_BATCH {
            if let Ok(mut next) = critical_receiver.try_recv() {
                events.append(&mut next);
            } else if let Ok(mut next) = receiver.try_recv() {
                events.append(&mut next);
            } else {
                break;
            }
        }
        let event_count = events.len();
        if crate::control_channel::live_previews::try_send_preview_events(&events) {
            queued_events.fetch_sub(event_count, Ordering::Relaxed);
            continue;
        }
        let payload = json!({ "events": events });
        let mut delivered = false;
        for attempt in 0..EVENT_PUMP_POST_ATTEMPTS {
            let started = std::time::Instant::now();
            let response = http
                .post(&url)
                .header("X-Agents-Token", &api_token)
                .json(&payload)
                .timeout(EVENT_PUMP_POST_TIMEOUT)
                .send()
                .await;
            match response {
                Ok(response) if response.status().is_success() => {
                    let remaining = queued_events
                        .fetch_sub(event_count, Ordering::Relaxed)
                        .saturating_sub(event_count);
                    eprintln!(
                        "[codex-exec] latency stage=runtime_batch_ack session={session_id} run={run_id} events={event_count} queue_ms={} http_ms={} remaining={remaining}",
                        queued_at.elapsed().as_millis(),
                        started.elapsed().as_millis(),
                    );
                    delivered = true;
                    break;
                }
                Ok(response) => {
                    let status = response.status();
                    let retryable = status.is_server_error() || status.as_u16() == 429;
                    // A rejection the server will never accept still has to say
                    // which event it refused, or the batch vanishes with no way
                    // to tell a schema drift from a transport fault.
                    let detail = if retryable {
                        String::new()
                    } else {
                        let body = response.text().await.unwrap_or_default();
                        format!(" detail={}", body.chars().take(400).collect::<String>())
                    };
                    eprintln!(
                        "[codex-exec] runtime event post failed session={session_id} run={run_id} status={status} attempt={} events={event_count} retryable={retryable}{detail}",
                        attempt + 1
                    );
                    if !retryable {
                        break;
                    }
                }
                Err(err) => eprintln!(
                    "[codex-exec] runtime event post failed session={session_id} run={run_id} attempt={} events={event_count} error={err}",
                    attempt + 1
                ),
            }
            if attempt + 1 < EVENT_PUMP_POST_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(100 * u64::from(attempt + 1))).await;
            }
        }
        if !delivered {
            let remaining = queued_events
                .fetch_sub(event_count, Ordering::Relaxed)
                .saturating_sub(event_count);
            let spilled = spill_runtime_events(&outbox_dir, &payload);
            eprintln!(
                "[codex-exec] runtime event batch undelivered session={session_id} run={run_id} events={event_count} spilled={spilled} remaining={remaining}"
            );
        }
    }
}

/// Is losing this event a loss of state rather than a loss of liveness?
///
/// Terminal, binding, wake, and delegation signals cannot be reconstructed from previews:
/// the hosted console turn settles on the terminal signal, the session binds to
/// its provider thread, and wake/delegation facts drive the parked lifecycle.
/// Everything else on this channel is preview — the archive ships the same
/// content durably on its own path — so it may be dropped when delivery fails.
fn event_is_state_bearing(event: &Value) -> bool {
    matches!(
        event.get("kind").and_then(Value::as_str),
        Some("terminal_signal" | "binding_signal" | "wake_signal" | "delegation_signal")
    )
}

/// Hand an undelivered batch's state-bearing events to the daemon's durable
/// runtime-event outbox.
///
/// The direct pump exists for latency, not durability: it retries three times
/// and then has nowhere to put the batch. Terminal signals travel this path, so
/// a network blip at end-of-run used to leave the hosted console turn `active`
/// forever, with no evidence anywhere that the run had finished. The outbox
/// keeps files until the server accepts them, so the shared drain loop
/// redelivers what the pump could not.
///
/// Only state-bearing events are spilled. Spilling the whole batch would turn a
/// long outage into thousands of preview files describing a run the archive has
/// already recorded in full.
///
/// Returns the number of events successfully written to disk.
fn spill_runtime_events(outbox_dir: &std::path::Path, payload: &Value) -> usize {
    let Some(events) = payload.get("events").and_then(Value::as_array) else {
        return 0;
    };
    let mut spilled = 0usize;
    for event in events.iter().filter(|event| event_is_state_bearing(event)) {
        match crate::outbox::enqueue_runtime_event(outbox_dir, event) {
            Ok(()) => spilled += 1,
            Err(error) => {
                eprintln!("[codex-exec] runtime outbox spill failed: {error}");
            }
        }
    }
    spilled
}

fn transcript_wake_payload(
    sink: &CodexExecRuntimeSink,
    source_path: &str,
    provider_turn_id: &str,
    wake_reason: &str,
    file_len_hint: Option<u64>,
) -> Value {
    json!({
        "provider": "codex",
        "path": source_path,
        "phase": "idle",
        "session_id": sink.session_id,
        "run_id": sink.run_id,
        "turn_id": sink.turn_id,
        "provider_turn_id": provider_turn_id,
        "client_request_id": sink.client_request_id,
        "wake_reason": wake_reason,
        "observed_at_ms": Utc::now().timestamp_millis(),
        "file_len_hint": file_len_hint,
    })
}

fn codex_rollout_path(provider_thread_id: &str) -> Option<PathBuf> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))?;
    find_codex_rollout_path(&codex_home.join("sessions"), provider_thread_id)
}

pub(crate) fn find_codex_rollout_path(
    sessions_root: &std::path::Path,
    provider_thread_id: &str,
) -> Option<PathBuf> {
    let suffix = format!("-{provider_thread_id}.jsonl");
    WalkDir::new(sessions_root)
        .min_depth(1)
        .max_depth(5)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .find(|entry| {
            entry.file_type().is_file()
                && !entry.path().components().any(|component| {
                    component.as_os_str() == crate::fork_staging::FORK_STAGE_DIR_NAME
                })
                && entry.file_name().to_string_lossy().ends_with(&suffix)
        })
        .map(|entry| entry.into_path())
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    #[test]
    fn a_codex_auth_refusal_fixture_carries_a_typed_turn_reason() {
        let failed: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/provider_auth/codex-invalid-key.json"
        ))
        .unwrap();
        let failure = super::codex_turn_failure("failed", &failed);
        assert_eq!(
            failure.to_string(),
            "Codex turn ended with status failed: unexpected status 401 Unauthorized: Incorrect API key provided"
        );
        assert_eq!(
            failure.auth_reason,
            Some(crate::provider_auth::AUTH_INVALID)
        );

        let generic = serde_json::json!({
            "params": {"turn": {"status": "failed", "error": {"message": "request timed out"}}}
        });
        assert_eq!(
            super::codex_turn_failure("failed", &generic).auth_reason,
            None
        );
    }

    #[tokio::test]
    async fn stop_during_turn_start_waits_for_the_turn_to_register() {
        let run_id = "stop-during-start";
        let _starting = ConsoleStartingGuard::new(run_id);
        let (tx, mut rx) = mpsc::unbounded_channel::<ConsoleControl>();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            console_steer_registry()
                .lock()
                .unwrap()
                .insert(run_id.to_string(), tx);
            if let Some(ConsoleControl::Interrupt { reply }) = rx.recv().await {
                let _ = reply.send(Ok(()));
            }
        });
        let outcome = interrupt_codex_console_turn(run_id).await;
        console_steer_registry().lock().unwrap().remove(run_id);
        assert_eq!(outcome, Ok(()));
    }

    /// Register a control channel for `run_id` whose replies to each Stop come
    /// from `answers` in order (the last one repeats); returns the Stops seen.
    fn scripted_stop_channel(
        run_id: &'static str,
        answers: Vec<std::result::Result<(), String>>,
        unregister_after: Option<usize>,
    ) -> Arc<AtomicUsize> {
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<ConsoleControl>();
        console_steer_registry()
            .lock()
            .unwrap()
            .insert(run_id.to_string(), tx);
        tokio::spawn(async move {
            while let Some(ConsoleControl::Interrupt { reply }) = rx.recv().await {
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let _ = reply.send(answers[index.min(answers.len() - 1)].clone());
                if unregister_after == Some(index + 1) {
                    console_steer_registry().lock().unwrap().remove(run_id);
                }
            }
        });
        seen
    }

    const NO_ACTIVE_TURN: &str =
        "turn/interrupt failed: {\"code\":-32600,\"message\":\"no active turn to interrupt\"}";

    #[tokio::test]
    async fn a_stop_codex_refuses_just_after_turn_start_is_retried_until_it_lands() {
        let run_id = "stop-refused-early";
        let seen = scripted_stop_channel(
            run_id,
            vec![
                Err(NO_ACTIVE_TURN.into()),
                Err(NO_ACTIVE_TURN.into()),
                Ok(()),
            ],
            None,
        );
        let outcome = interrupt_codex_console_turn(run_id).await;
        console_steer_registry().lock().unwrap().remove(run_id);
        assert_eq!(outcome, Ok(()));
        assert_eq!(seen.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_stop_for_a_turn_that_ended_meanwhile_is_a_stop_that_worked() {
        let run_id = "stop-turn-ended-meanwhile";
        // Codex says "no active turn" because the turn is over; the channel then
        // goes away with the turn, so the retry finds no run to stop.
        let seen = scripted_stop_channel(run_id, vec![Err(NO_ACTIVE_TURN.into())], Some(1));
        assert_eq!(interrupt_codex_console_turn(run_id).await, Ok(()));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn any_other_stop_failure_is_not_retried_or_hidden() {
        let run_id = "stop-real-failure";
        let seen = scripted_stop_channel(
            run_id,
            vec![Err("control write failed: broken".into())],
            None,
        );
        let outcome = interrupt_codex_console_turn(run_id).await;
        console_steer_registry().lock().unwrap().remove(run_id);
        assert_eq!(outcome, Err("control write failed: broken".to_string()));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_steer_that_arrives_before_its_run_registers_waits_for_it() {
        // The host serves a turn as running before every start path has
        // registered it here: a steer in that gap used to be refused at once
        // as "turn_not_steerable" (self-host stranger run, 2026-12-08).
        let run_id = "registers-after-the-steer";
        let registered = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<ConsoleControl>();
            console_steer_registry()
                .lock()
                .unwrap()
                .insert(run_id.to_string(), steer_tx);
            let _registration = ConsoleSteerRegistration(run_id.to_string());
            if let Some(ConsoleControl::Steer { reply, .. }) = steer_rx.recv().await {
                let _ = reply.send(Ok(()));
            }
        });
        let outcome = console_control_within(run_id, Duration::from_secs(5), |reply| {
            ConsoleControl::Steer {
                text: "steer".to_string(),
                image_paths: Vec::new(),
                reply,
            }
        })
        .await;
        registered.await.unwrap();
        assert_eq!(outcome, Ok(()));
    }

    #[tokio::test]
    async fn a_run_never_seen_here_is_refused_once_the_grace_runs_out() {
        let started = std::time::Instant::now();
        let outcome =
            console_control_within("never-started", Duration::from_millis(200), |reply| {
                ConsoleControl::Interrupt { reply }
            })
            .await;
        assert_eq!(outcome, Err("turn_not_steerable".to_string()));
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn a_run_settled_here_or_never_claimed_is_gone_and_a_live_one_is_not() {
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            let registry = crate::turn_claims::default_registry().unwrap();
            let (session_id, thread_id) = (
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            );
            let (live, settled) = (
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            );
            for run_id in [&live, &settled] {
                registry
                    .claim(run_id, &session_id, &thread_id, None, None, "codex")
                    .unwrap();
            }
            registry
                .mark_terminal(&settled, "run_completed", None)
                .unwrap();
            assert!(console_run_gone(&settled, Duration::ZERO));
            assert!(!console_run_gone(&live, Duration::from_secs(60)));
            let unknown = uuid::Uuid::new_v4().to_string();
            assert!(!console_run_gone(&unknown, Duration::ZERO));
            assert!(console_run_gone(
                &unknown,
                crate::console_adapter::steer_claim_grace()
            ));
        });
    }

    #[tokio::test]
    async fn stop_gives_up_when_a_starting_turn_never_registers() {
        let run_id = "starting-never-registers";
        let _starting = ConsoleStartingGuard::new(run_id);
        let outcome = console_control_within(run_id, Duration::from_millis(150), |reply| {
            ConsoleControl::Interrupt { reply }
        })
        .await;
        assert_eq!(outcome, Err("turn_not_steerable".to_string()));
    }

    #[tokio::test]
    async fn imported_writer_wait_is_cancellable_and_only_retries_an_explicit_refusal() {
        let refusal = r#"thread/resume failed: {"code":-32600,"message":"thread original already has an active writer"}"#;
        assert!(writer_busy(refusal, "original"));
        assert!(!writer_busy(refusal, "other"));
        assert!(!writer_busy(
            &refusal.replace("thread/resume", "turn/start"),
            "original"
        ));
        assert!(!writer_busy("delivery unknown", "original"));
        let id = "test-waiting-for-native-writer";
        let _guard = ConsoleStartingGuard::new(id);
        set_writer_wait(id, Startup::WaitingForWriter).unwrap();
        interrupt_codex_console_turn(id).await.unwrap();
        assert!(set_writer_wait(id, Startup::Starting)
            .unwrap_err()
            .is::<CodexTurnInterrupted>());
    }

    #[test]
    fn fork_outranks_resume_when_both_are_present() {
        // A branch's first turn carries the parent to fork from. If resume won,
        // the branch would continue the parent's thread instead of leaving it
        // alone, which is the whole failure this design exists to avoid.
        assert_eq!(
            app_server_thread_method(Some("parent-thread"), Some("some-thread")),
            "thread/fork"
        );
        assert_eq!(
            app_server_thread_method(None, Some("own-thread")),
            "thread/resume"
        );
        assert_eq!(app_server_thread_method(None, None), "thread/start");
    }

    #[test]
    fn the_session_note_follows_the_users_own_developer_instructions() {
        let note = crate::session_note::text();
        assert_eq!(with_session_note(None), note);
        assert_eq!(with_session_note(Some("  ")), note);
        assert_eq!(
            with_session_note(Some("Prefer Bun.")),
            format!("Prefer Bun.\n\n{note}")
        );
    }

    #[test]
    fn a_fork_that_returns_the_parent_thread_is_refused() {
        let parent = "dddddddd-1111-2222-3333-444455556666";
        let error = ensure_fork_produced_a_new_thread(Some(parent), parent)
            .expect_err("a fork returning its parent must not be allowed to run");
        assert!(error.to_string().contains(parent));
        assert!(error.to_string().contains("refusing"));
    }

    #[test]
    fn a_fork_that_returns_a_new_thread_proceeds() {
        assert!(ensure_fork_produced_a_new_thread(
            Some("dddddddd-1111-2222-3333-444455556666"),
            "eeeeeeee-1111-2222-3333-444455556666",
        )
        .is_ok());
    }

    #[test]
    fn identity_is_only_checked_for_forks() {
        // A resume returning the thread it resumed is correct, not a fault.
        assert!(ensure_fork_produced_a_new_thread(None, "same-thread").is_ok());
    }

    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::thread;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixListener};
    use tokio::sync::mpsc;

    struct IsolatedLonghouseHome {
        previous: Option<std::ffi::OsString>,
    }

    impl IsolatedLonghouseHome {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("LONGHOUSE_HOME");
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", path.as_os_str());
            }
            Self { previous }
        }
    }

    impl Drop for IsolatedLonghouseHome {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var("LONGHOUSE_HOME", value),
                    None => std::env::remove_var("LONGHOUSE_HOME"),
                }
            }
        }
    }

    #[test]
    fn run_directories_take_only_uuid_ids() {
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(home.path()), || {
            let session = "11111111-1111-4111-8111-111111111111";
            let run = "22222222-2222-4222-8222-222222222222";
            for (session_id, run_id) in [
                ("../../escape", run),
                (session, "../../escape"),
                (session, "run-1"),
                ("", run),
                (session, "/abs"),
            ] {
                let mut bad = config();
                bad.session_id = session_id.to_string();
                bad.run_id = run_id.to_string();
                assert!(
                    codex_run_dir(&bad).is_err(),
                    "{session_id:?} {run_id:?} was accepted"
                );
                assert!(create_codex_worker_run_dir(Some(session_id), Some(run_id)).is_err());
            }
            assert!(!home.path().join("agent").exists(), "nothing was created");

            let good = config();
            let target = codex_run_dir(&good).unwrap();
            assert!(target.ends_with(format!("codex-console/{}/{}", good.session_id, good.run_id)));
            let created = create_codex_worker_run_dir(Some(session), Some(run)).unwrap();
            assert!(created.ends_with(format!("codex-console/{session}/{run}")));
            // A warm worker with no session gets its own random directory.
            let warm = create_codex_worker_run_dir(None, None).unwrap();
            assert!(warm.parent().unwrap().ends_with("codex-console/workers"));
        });
    }

    #[tokio::test]
    async fn a_codex_console_turn_with_a_non_uuid_id_is_refused_before_it_starts() {
        let mut bad = config();
        bad.run_id = "../run".to_string();
        let error = start_codex_exec_once(bad).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("run_id must be a UUID"),
            "{error:#}"
        );
    }

    fn config() -> CodexExecRunConfig {
        CodexExecRunConfig {
            session_id: "11111111-1111-4111-8111-111111111111".to_string(),
            run_id: "22222222-2222-4222-8222-222222222222".to_string(),
            thread_id: Some("44444444-4444-4444-8444-444444444444".to_string()),
            turn_id: Some("55555555-5555-4555-8555-555555555555".to_string()),
            client_request_id: Some("request-1".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            cwd: PathBuf::from("/tmp/project"),
            api_url: "http://localhost:8080".to_string(),
            api_token: "token".to_string(),
            codex_bin: "codex".to_string(),
            approval_policy: Some(DEFAULT_CONSOLE_APPROVAL_POLICY.to_string()),
            sandbox: Some(DEFAULT_CONSOLE_SANDBOX.to_string()),
            model: None,
            effort: None,
            prompt: "Do one bounded turn".to_string(),
            image_paths: Vec::new(),
            launch_actor: None,
            launch_surface: None,
            resume_thread_id: None,
            fork_thread_id: None,
            fork_staged_rollout: None,
            machine_name: "cinder".to_string(),
            local_db_path: None,
            transcript_wake_socket: None,
        }
    }

    /// The daemon awaits this on its SIGTERM path, so it must return even when
    /// the pool never reports the outstanding work settled. Before the budget,
    /// a spawn that never notified left the engine running forever after
    /// SIGTERM: it broke its main loop, then blocked here and never exited.
    ///
    /// A short budget keeps this fast without paused time (tokio `test-util`
    /// as a dev-dependency splits the build graph and recompiles the engine);
    /// a regression still shows up as a hung test rather than a slow one.
    /// Only `spawning` is seeded. An active process group would make shutdown
    /// signal that group for real, and this pool is a process-wide global.
    #[tokio::test]
    async fn console_shutdown_returns_when_outstanding_work_never_reports() {
        let _agent_state = crate::console_adapter::agent_state_guard();
        {
            let mut pool = console_worker_pool().lock().await;
            pool.spawning = 1;
        }

        shutdown_codex_console_worker_pool_within(Duration::from_millis(50)).await;

        let mut pool = console_worker_pool().lock().await;
        assert!(pool.shutting_down, "shutdown must latch the pool closed");
        pool.spawning = 0;
        pool.shutting_down = false;
    }

    #[tokio::test]
    async fn shutdown_leaves_active_codex_workflow_running_without_claim_lookup() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let (mut child, _start) = spawn_fake_codex_process(temp.path());
        let pid = child.id();
        let pgid = i32::try_from(pid).unwrap();
        let unclaimed_dir = temp.path().join("unclaimed");
        fs::create_dir_all(&unclaimed_dir).unwrap();
        let (mut unclaimed_child, _start) = spawn_fake_codex_process(&unclaimed_dir);
        let unclaimed_pid = unclaimed_child.id();
        let unclaimed_pgid = i32::try_from(unclaimed_pid).unwrap();
        {
            let mut pool = console_worker_pool().lock().await;
            pool.shutting_down = false;
            pool.active_process_groups
                .insert(pid, (pgid, Some(std::sync::Arc::from("live-launch"))));
            pool.active_process_groups
                .insert(unclaimed_pid, (unclaimed_pgid, None));
        }

        shutdown_codex_console_worker_pool_within(Duration::from_secs(2)).await;

        assert!(
            crate::process_group::group_has_running_member(pgid),
            "an active Codex worker must survive a Machine Agent shutdown even without a claim lookup"
        );
        assert!(
            !unclaimed_child.wait().unwrap().success(),
            "a leased worker that never registered an invocation is stopped"
        );
        assert!(!crate::process_group::group_is_alive(unclaimed_pgid));
        child.kill().unwrap();
        child.wait().unwrap();
        let mut pool = console_worker_pool().lock().await;
        pool.active_process_groups.clear();
        pool.workers.clear();
        pool.spawning = 0;
        pool.spawn_started_at = None;
        pool.shutting_down = false;
    }

    #[test]
    fn five_hundred_sessions_reserve_only_machine_global_pool_target() {
        let mut pool = CodexConsoleWorkerPool::default();
        let reservations = (0..500).filter(|_| pool.reserve_spawn_slot()).count();

        assert_eq!(reservations, CONSOLE_WARM_POOL_TARGET);
        assert_eq!(pool.spawning, CONSOLE_WARM_POOL_TARGET);
    }

    #[tokio::test]
    async fn worker_shutdown_reaps_provider_owned_process_group_children() {
        let temp = tempfile::tempdir().unwrap();
        let fake_codex = temp.path().join("codex");
        let child_pid_path = temp.path().join("child.pid");
        fs::write(
            &fake_codex,
            format!(
                r#"#!/usr/bin/env python3
import json, os, subprocess, sys, time
child = subprocess.Popen(["sleep", "60"])
open({pid_path:?}, "w").write(str(child.pid))
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        print(json.dumps({{"id": msg["id"], "result": {{"userAgent": "fake/1"}}}}), flush=True)
    elif msg.get("method") == "initialized":
        time.sleep(60)
"#,
                pid_path = child_pid_path.display().to_string()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_codex, permissions).unwrap();

        let mut worker = spawn_initialized_codex_worker(
            fake_codex.to_str().unwrap(),
            Some("never"),
            Some("workspace-write"),
            temp.path(),
            None,
            None,
            None,
            None,
            TURN_INITIALIZE_BUDGET,
        )
        .await
        .unwrap();
        worker.ready_at = std::time::Instant::now() - Duration::from_secs(5 * 60);
        assert!(
            warm_worker_is_alive(&mut worker),
            "idle age must not evict the machine-global warm worker"
        );
        let child_pid: i32 = fs::read_to_string(&child_pid_path)
            .unwrap()
            .parse()
            .unwrap();

        shutdown_worker_process_group(&mut worker.child, worker.pgid)
            .await
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while unsafe { libc::kill(child_pid, 0) } == 0 && std::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        assert_ne!(unsafe { libc::kill(child_pid, 0) }, 0);
    }

    #[tokio::test]
    async fn a_turn_takes_the_worker_a_slow_prewarm_is_still_starting() {
        // Stranger run 10041621cd97: the first turn missed a prewarm that was
        // still starting and cold-started a second `codex` beside it.
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let fake_codex = temp.path().join("codex");
        fs::write(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        time.sleep(0.4)
        print(json.dumps({"id": msg["id"], "result": {"userAgent": "fake/1"}}), flush=True)
    elif msg.get("method") == "initialized":
        time.sleep(60)
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_codex, permissions).unwrap();

        let nothing_starting =
            lease_warm_worker_by(tokio::time::Instant::now() + Duration::from_secs(5)).await;
        assert!(
            matches!(nothing_starting, WarmLease::Cold),
            "no prewarm in flight: lease answers at once"
        );

        // A slot reserved longer ago than any prewarm can run is a leaked
        // counter: turns cold-start rather than all failing behind it.
        {
            let mut pool = console_worker_pool().lock().await;
            pool.spawning += 1;
            pool.spawn_started_at = Some(
                std::time::Instant::now() - PREWARM_INITIALIZE_BUDGET - Duration::from_secs(11),
            );
        }
        let leaked =
            lease_warm_worker_by(tokio::time::Instant::now() + Duration::from_secs(5)).await;
        assert!(matches!(leaked, WarmLease::Cold));

        // A prewarm that outlives the turn budget is reported, not raced.
        console_worker_pool().lock().await.spawn_started_at = Some(std::time::Instant::now());
        let late =
            lease_warm_worker_by(tokio::time::Instant::now() + Duration::from_millis(50)).await;
        assert!(matches!(late, WarmLease::StillStarting));

        // `spawning` stays reserved for the real prewarm below.
        let fake = fake_codex.to_str().unwrap().to_string();
        let cwd = temp.path().to_path_buf();
        let prewarm = tokio::spawn(async move {
            let worker = spawn_initialized_codex_worker(
                &fake,
                Some("never"),
                Some("workspace-write"),
                &cwd,
                None,
                None,
                None,
                None,
                PREWARM_INITIALIZE_BUDGET,
            )
            .await
            .unwrap();
            let mut pool = console_worker_pool().lock().await;
            pool.spawning -= 1;
            pool.spawn_started_at = None;
            pool.workers.push(worker);
            let finished = pool.spawn_finished.clone();
            drop(pool);
            finished.notify_waiters();
        });

        let leased =
            lease_warm_worker_by(tokio::time::Instant::now() + Duration::from_secs(5)).await;
        prewarm.await.unwrap();
        let WarmLease::Worker(mut worker) = leased else {
            panic!("the turn waits for the prewarm instead of missing it");
        };
        console_worker_pool()
            .lock()
            .await
            .active_process_groups
            .clear();
        shutdown_worker_process_group(&mut worker.child, worker.pgid)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_cold_start_after_a_failed_prewarm_gets_only_the_budget_left() {
        // Review rv-20261004T213524Z-7c287cb-e292 F1: a prewarm failing just
        // before the turn's deadline handed the cold start a fresh full budget,
        // so the start could outlast the Runtime Host's 10 s turn-start wait.
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let fake_codex = temp.path().join("codex");
        fs::write(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        time.sleep(1.5)
        print(json.dumps({"id": msg["id"], "result": {"userAgent": "fake/1"}}), flush=True)
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_codex, permissions).unwrap();
        let mut run = config();
        run.codex_bin = fake_codex.to_str().unwrap().to_string();
        run.cwd = temp.path().to_path_buf();

        {
            let mut pool = console_worker_pool().lock().await;
            pool.spawning += 1;
            pool.spawn_started_at = Some(std::time::Instant::now());
        }
        let prewarm_fails = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let mut pool = console_worker_pool().lock().await;
            pool.spawning -= 1;
            pool.spawn_started_at = None;
            let finished = pool.spawn_finished.clone();
            drop(pool);
            finished.notify_waiters();
        });

        let started = std::time::Instant::now();
        let result = start_console_worker_by(
            &run,
            true,
            tokio::time::Instant::now() + Duration::from_millis(400),
        )
        .await;
        let elapsed = started.elapsed();
        prewarm_fails.await.unwrap();
        console_worker_pool()
            .lock()
            .await
            .active_process_groups
            .clear();
        assert!(
            result.is_err(),
            "the cold start got more than the 150 ms the wait left"
        );
        // 400 ms budget plus the process-group cleanup grace, far short of
        // the 1.5 s a fresh budget would have allowed.
        assert!(elapsed < Duration::from_millis(1400), "took {elapsed:?}");
    }

    fn runtime_sink(transcript_wake_socket: Option<PathBuf>) -> CodexExecRuntimeSink {
        let config = config();
        CodexExecRuntimeSink {
            outbox_dir: crate::config::get_agent_runtime_events_outbox_dir().unwrap(),
            input_marker: Default::default(),
            session_id: config.session_id,
            run_id: config.run_id,
            thread_id: config.thread_id,
            turn_id: config.turn_id,
            client_request_id: config.client_request_id,
            machine_name: config.machine_name,
            local_db_path: None,
            transcript_wake_socket,
            event_tx: mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY).0,
            critical_event_tx: mpsc::channel(EVENT_PUMP_CRITICAL_CAPACITY).0,
            queued_events: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn completion_wake_carries_full_turn_correlation() {
        let sink = runtime_sink(None);
        let payload = transcript_wake_payload(
            &sink,
            "/tmp/rollout.jsonl",
            "provider-turn-7",
            "turn_completed",
            Some(321),
        );

        assert_eq!(payload["session_id"], sink.session_id);
        assert_eq!(payload["run_id"], sink.run_id);
        assert_eq!(payload["turn_id"], sink.turn_id.unwrap());
        assert_eq!(
            payload["client_request_id"],
            sink.client_request_id.unwrap()
        );
        assert_eq!(payload["provider_turn_id"], "provider-turn-7");
        assert_eq!(payload["wake_reason"], "turn_completed");
        assert_eq!(payload["file_len_hint"], 321);
    }

    #[test]
    fn completion_wake_targets_the_daemon_socket_not_the_db_directory() {
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut sink = runtime_sink(None);
        // `--db` outside the agent dir, as simlab and scratch harnesses run it.
        sink.local_db_path = Some(elsewhere.path().join("longhouse-shipper.db"));
        let resolved = temp_env::with_vars(
            [
                ("LONGHOUSE_HOME", Some(home.path().display().to_string())),
                ("CLAUDE_CONFIG_DIR", None),
            ],
            || sink.transcript_wake_socket_path(),
        );
        assert_eq!(
            resolved,
            Some(home.path().join("agent").join("transcript-wake.sock"))
        );
    }

    #[tokio::test]
    async fn completion_wake_reaches_the_resolved_socket() {
        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        let socket_path = agent_dir.join("transcript-wake.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let rollout = temp.path().join("rollout.jsonl");
        fs::write(&rollout, b"provider evidence").unwrap();
        let sink = runtime_sink(Some(socket_path.clone()));

        sink.wake_transcript_shipper(
            rollout.to_str().unwrap(),
            "provider-turn-8",
            "turn_completed",
        )
        .await;

        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["run_id"], sink.run_id);
        assert_eq!(payload["provider_turn_id"], "provider-turn-8");
        assert_eq!(payload["file_len_hint"], 17);
    }

    #[tokio::test]
    async fn runtime_event_pump_coalesces_adjacent_provider_events() {
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let (tx, rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
        let (critical_tx, critical_rx) = mpsc::channel(EVENT_PUMP_CRITICAL_CAPACITY);
        let queued = Arc::new(AtomicUsize::new(2));
        let pump = tokio::spawn(run_runtime_event_pump(
            api_url,
            "token".to_string(),
            "session-1".to_string(),
            "run-1".to_string(),
            rx,
            critical_rx,
            queued.clone(),
            tempfile::tempdir().unwrap().keep(),
        ));

        tx.try_send(vec![json!({"seq": 1})]).unwrap();
        tx.try_send(vec![json!({"seq": 2})]).unwrap();
        drop(tx);
        drop(critical_tx);

        let batch = tokio::time::timeout(Duration::from_secs(1), received.recv())
            .await
            .unwrap()
            .unwrap();
        pump.await.unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0]["seq"], 1);
        assert_eq!(batch[1]["seq"], 2);
        assert_eq!(queued.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn undelivered_terminal_signal_spills_to_the_durable_outbox() {
        // The hosted console turn only settles when the terminal signal lands.
        // If the pump exhausts its retries the batch must survive on disk for
        // the daemon's outbox drain, or the turn stays `active` forever.
        let outbox = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
        let (critical_tx, critical_rx) = mpsc::channel(EVENT_PUMP_CRITICAL_CAPACITY);
        let queued = Arc::new(AtomicUsize::new(1));
        let pump = tokio::spawn(run_runtime_event_pump(
            // Unroutable port: every attempt fails, exercising the spill path.
            "http://127.0.0.1:1".to_string(),
            "token".to_string(),
            "session-1".to_string(),
            "run-1".to_string(),
            rx,
            critical_rx,
            queued.clone(),
            outbox.path().to_path_buf(),
        ));

        critical_tx
            .send(vec![json!({
                "kind": "terminal_signal",
                "dedupe_key": "codex-exec:session-1:run-1:terminal",
                "payload": {"terminal_state": "run_completed"},
            })])
            .await
            .unwrap();
        // Preview traffic shares the batch but not the durability guarantee:
        // the archive ships the same content on its own path, so spilling it
        // would turn a long outage into thousands of redundant files.
        tx.send(vec![json!({
            "kind": "progress_signal",
            "dedupe_key": "console:live:run-1:item-1:1",
            "payload": {"progress_kind": "bridge_live_transcript_delta"},
        })])
        .await
        .unwrap();
        drop(tx);
        drop(critical_tx);
        tokio::time::timeout(EVENT_PUMP_DRAIN_BUDGET, pump)
            .await
            .expect("pump must finish within the drain budget it advertises")
            .unwrap();

        let spilled = crate::outbox::collect_runtime_event_outbox(outbox.path());
        assert_eq!(
            spilled.len(),
            1,
            "exactly the terminal signal must survive on disk",
        );
    }

    #[tokio::test]
    async fn provider_event_enqueue_never_waits_for_runtime_host() {
        let (tx, _rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
        let sink = CodexExecRuntimeSink {
            event_tx: tx,
            queued_events: Arc::new(AtomicUsize::new(0)),
            ..runtime_sink(None)
        };

        tokio::time::timeout(
            Duration::from_millis(10),
            sink.post_events(vec![json!({"kind": "progress_signal"})]),
        )
        .await
        .expect("provider reader must only enqueue, never perform HTTP");
        assert_eq!(sink.queued_events.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn bounded_preview_queue_preserves_critical_state_lane() {
        let (event_tx, _event_rx) = mpsc::channel(1);
        let (critical_event_tx, mut critical_event_rx) =
            mpsc::channel(EVENT_PUMP_CRITICAL_CAPACITY);
        let sink = CodexExecRuntimeSink {
            event_tx,
            critical_event_tx,
            queued_events: Arc::new(AtomicUsize::new(0)),
            ..runtime_sink(None)
        };

        sink.post_events(vec![json!({"kind": "progress_signal"})])
            .await;
        sink.post_events(vec![json!({"kind": "progress_signal"})])
            .await;
        sink.post_events(vec![json!({"kind": "terminal_signal"})])
            .await;
        sink.post_events(vec![json!({"kind": "wake_signal"})]).await;

        let terminal = critical_event_rx.recv().await.unwrap();
        assert_eq!(terminal[0]["kind"], "terminal_signal");
        let wake = critical_event_rx.recv().await.unwrap();
        assert_eq!(wake[0]["kind"], "wake_signal");
        // One queued preview plus both critical events remain in the sink.
        assert_eq!(sink.queued_events.load(Ordering::Relaxed), 3);
    }

    /// `RuntimeEventIngest.tool_name` caps at 128 characters and rejects the
    /// whole batch above it, so a long shell command in this field 422'd every
    /// event batched alongside it. Keep the wire field a token regardless of
    /// how long the command is.
    #[test]
    fn tool_phase_reports_a_token_not_the_command() {
        const WIRE_TOOL_NAME_LIMIT: usize = 128;
        let mut projection = AppServerProjection::default();
        let command = format!(
            "cd /Users/davidrose/git/zerg && {}",
            "git log --oneline ".repeat(20)
        );
        assert!(
            command.len() > WIRE_TOOL_NAME_LIMIT,
            "fixture must exceed the wire cap"
        );

        let projected = projection.apply(&json!({
            "method": "item/started",
            "params": {"item": {"id": "exec-1", "type": "commandExecution", "command": command}},
        }));

        let phase = projected
            .iter()
            .find_map(|event| match event {
                ProjectedAppServerEvent::Phase { phase, tool_name } => {
                    Some((*phase, tool_name.clone()))
                }
                _ => None,
            })
            .expect("a tool start must project a phase");
        assert_eq!(phase.0, "running");
        assert_eq!(phase.1.as_deref(), Some("shell"));

        // The command itself is not lost -- it rides the tool item's payload.
        let carried = projected.iter().any(|event| {
            matches!(event, ProjectedAppServerEvent::ToolItem { command: value, .. } if value == &command)
        });
        assert!(carried, "the command must still reach the tool item");
    }

    #[test]
    fn in_progress_tool_updates_use_bounded_preview_lane() {
        let in_progress = vec![json!({
            "kind": "progress_signal",
            "payload": {"progress_kind": "console_live_tool_item", "completed": false}
        })];
        let completed = vec![json!({
            "kind": "progress_signal",
            "payload": {"progress_kind": "console_live_tool_item", "completed": true}
        })];

        assert!(!events_are_critical(&in_progress));
        assert!(events_are_critical(&completed));
    }

    #[test]
    fn codex_app_server_args_omit_model_and_keep_console_defaults() {
        let mut config = config();
        config.model = Some("gpt-5.3-codex-low".to_string());
        let args = codex_exec_args(&config)
            .into_iter()
            .map(|value| value.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                "approval_policy=\"never\"",
                "-s",
                "danger-full-access",
                "app-server",
                "--listen",
                "stdio://",
            ]
        );
    }

    #[test]
    fn warm_pool_accepts_a_protocol_model_override() {
        let mut config = config();
        config.model = Some("gpt-5.3-codex-low".to_string());

        assert!(warm_pool_compatible(&config));
    }

    #[test]
    fn codex_app_server_resume_is_rpc_state_not_process_argv() {
        let mut config = config();
        config.resume_thread_id = Some("33333333-3333-4333-8333-333333333333".to_string());
        config.prompt = "Continue with one bounded follow-up".to_string();

        let args = codex_exec_args(&config)
            .into_iter()
            .map(|value| value.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                "approval_policy=\"never\"",
                "-s",
                "danger-full-access",
                "app-server",
                "--listen",
                "stdio://",
            ]
        );
    }

    #[test]
    fn terminal_payload_uses_run_terminal_state() {
        let session_id = "session-1".to_string();
        let run_id = "run-1".to_string();
        let machine_name = "cinder".to_string();
        let event = json!({
            "runtime_key": format!("codex:{}", session_id),
            "session_id": session_id,
            "run_id": run_id,
            "provider": "codex",
            "device_id": machine_name,
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "terminal_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": "test",
            "payload": {
                "managed_transport": CODEX_EXEC_RUNTIME_SOURCE,
                "execution_lifetime": "persistent",
                "terminal_state": "run_completed",
                "terminal_reason": "run_completed",
                "terminal_source": CODEX_EXEC_RUNTIME_SOURCE,
                "exit_code": 0,
            }
        });

        assert_eq!(event["payload"]["terminal_state"], "run_completed");
        assert_eq!(event["run_id"], "run-1");
    }

    #[test]
    fn progress_payload_marks_codex_app_server_transport() {
        let payload = json!({"progress_kind": "codex_app_server_jsonrpc"});
        let mut obj = payload.as_object().unwrap().clone();
        obj.insert(
            "managed_transport".to_string(),
            Value::String(CODEX_EXEC_RUNTIME_SOURCE.to_string()),
        );
        obj.insert(
            "execution_lifetime".to_string(),
            Value::String("persistent".to_string()),
        );
        assert_eq!(obj["managed_transport"], "codex_app_server");
        assert_eq!(obj["execution_lifetime"], "persistent");
    }

    #[test]
    fn codex_wake_output_tail_is_bounded() {
        let output = (0..100)
            .map(|line| format!("line-{line} {}\n", "x".repeat(100)))
            .collect::<String>();
        let tail = bounded_output_tail(&output);
        assert!(tail.len() <= 4 * 1024);
        assert!(tail.lines().count() <= 40);
        assert!(tail.contains("line-99"));
    }
    #[test]
    fn bounded_output_tail_counts_trailing_blank_line_within_cap() {
        let output = "old\nmiddle\nlast\n\n";
        let tail = bounded_output_tail_with_limits(output, 1024, 2);
        assert_eq!(tail, "last\n\n");
        assert_eq!(tail.lines().count(), 2);
    }
    #[test]
    fn a_context_compaction_item_reads_as_compacting_until_it_completes() {
        let mut projection = AppServerProjection::default();
        let item = json!({"id": "cmp-1", "type": "contextCompaction"});
        assert_eq!(
            projection.apply(&json!({"method": "item/started", "params": {"item": item}})),
            [ProjectedAppServerEvent::Phase {
                phase: "compacting",
                tool_name: None
            }]
        );
        assert_eq!(
            projection.apply(&json!({"method": "item/completed", "params": {"item": item}})),
            [ProjectedAppServerEvent::Phase {
                phase: "thinking",
                tool_name: None
            }]
        );
    }

    #[test]
    fn a_subagent_call_is_a_live_tool_item_named_spawn_agent() {
        let mut projection = AppServerProjection::default();
        let started = projection.apply(&json!({"method":"item/started","params":{"item":{"id":"c1","type":"collabAgentToolCall","tool":"spawnAgent","prompt":"count the files","status":"inProgress"}}}));
        assert!(started.contains(&ProjectedAppServerEvent::Phase {
            phase: "running",
            tool_name: Some("spawnAgent".to_string()),
        }));
        assert!(started.contains(&ProjectedAppServerEvent::ToolItem {
            item_id: "c1".to_string(),
            tool_name: "spawn_agent".to_string(),
            command: "count the files".to_string(),
            output: String::new(),
            status: "inProgress".to_string(),
            seq: 1,
            completed: false,
        }));
        let done = projection.apply(&json!({"method":"item/completed","params":{"item":{"id":"c1","type":"collabAgentToolCall","tool":"spawnAgent","prompt":"count the files","status":"completed"}}}));
        assert!(matches!(
            done.as_slice(),
            [ProjectedAppServerEvent::ToolItem {
                completed: true,
                seq: 2,
                ..
            }]
        ));
    }

    #[test]
    fn completed_agent_message_joins_all_text_parts() {
        let mut projection = AppServerProjection::default();
        let projected = projection.apply(&json!({
            "method": "item/completed",
            "params": {
                "item": {
                    "id": "call_q1",
                    "type": "agentMessage",
                    "delivery": "async",
                    "content": [
                        {"type": "Text", "text": "Line one."},
                        {"type": "Text", "text": "   "},
                        {"type": "text", "text": "Line two."}
                    ]
                }
            }
        }));
        assert_eq!(
            projected,
            vec![ProjectedAppServerEvent::AssistantItem {
                item_id: "call_q1".to_string(),
                item_seq: 1,
                seq: 1,
                delta: String::new(),
                text: "Line one.\nLine two.".to_string(),
                completed: true,
            }]
        );
    }

    #[test]
    fn real_app_server_shapes_keep_message_boundaries_and_failed_tools() {
        let mut projection = AppServerProjection::default();
        let events = [
            json!({"method":"item/agentMessage/delta","params":{"itemId":"msg_a","delta":"First"}}),
            json!({"method":"item/completed","params":{"item":{"id":"msg_a","type":"agentMessage"}}}),
            json!({"method":"item/agentMessage/delta","params":{"itemId":"msg_b","delta":"Second"}}),
            json!({"method":"item/completed","params":{"item":{"id":"msg_c","type":"assistantMessage","text":"Completed without delta"}}}),
            json!({"method":"item/started","params":{"item":{"id":"exec_a","type":"commandExecution","command":"printf ok","status":"inProgress"}}}),
            json!({"method":"item/completed","params":{"item":{"id":"exec_a","type":"commandExecution","command":"printf ok","aggregatedOutput":"parse error\n","status":"failed","exitCode":1}}}),
        ];
        let projected = events
            .iter()
            .flat_map(|event| projection.apply(event))
            .collect::<Vec<_>>();

        assert!(projected.contains(&ProjectedAppServerEvent::AssistantItem {
            item_id: "msg_a".to_string(),
            item_seq: 2,
            seq: 2,
            delta: String::new(),
            text: "First".to_string(),
            completed: true,
        }));
        assert!(projected.contains(&ProjectedAppServerEvent::AssistantItem {
            item_id: "msg_b".to_string(),
            item_seq: 1,
            seq: 3,
            delta: "Second".to_string(),
            text: "Second".to_string(),
            completed: false,
        }));
        assert!(projected.contains(&ProjectedAppServerEvent::ToolItem {
            item_id: "exec_a".to_string(),
            tool_name: "shell".to_string(),
            command: "printf ok".to_string(),
            output: "parse error\n".to_string(),
            status: "failed".to_string(),
            seq: 2,
            completed: true,
        }));
        assert!(projected.contains(&ProjectedAppServerEvent::AssistantItem {
            item_id: "msg_c".to_string(),
            item_seq: 1,
            seq: 4,
            delta: String::new(),
            text: "Completed without delta".to_string(),
            completed: true,
        }));
    }

    #[tokio::test]
    async fn bounded_app_server_turn_streams_binding_text_tool_and_terminal() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let fake_codex = temp.path().join("codex");
        fs::write(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys
def emit(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
    elif method == "initialized":
        pass
    elif method == "config/read":
        emit({"id": msg["id"], "result": {"config": {}, "origins": {}}})
    elif method == "thread/resume":
        if msg.get("params", {}).get("threadId") != "provider-thread":
            sys.exit(8)
        emit({"id": msg["id"], "result": {"thread": {"id": "provider-thread", "path": "/tmp/rollout-provider-thread.jsonl"}}})
    elif method == "thread/backgroundTerminals/list":
        emit({"id": msg["id"], "result": {"data": [], "nextCursor": None}})
    elif method == "turn/start":
        if msg.get("params", {}).get("model") != "gpt-5.3-codex-low":
            sys.exit(9)
        emit({"id": msg["id"], "result": {"turn": {"id": "provider-turn", "status": "inProgress"}}})
        emit({"method": "turn/started", "params": {"turn": {"id": "provider-turn", "status": "inProgress"}}})
        emit({"method": "item/agentMessage/delta", "params": {"threadId": "child", "itemId": "child-msg", "delta": "child output"}})
        emit({"method": "turn/completed", "params": {"threadId": "child", "turn": {"id": "other", "status": "completed"}}})
        emit({"method": "item/agentMessage/delta", "params": {"itemId": "msg-1", "delta": "Working now"}})
        emit({"method": "item/completed", "params": {"item": {"id": "msg-1", "type": "agentMessage"}}})
        emit({"method": "item/started", "params": {"item": {"id": "exec-1", "type": "commandExecution", "command": "pwd", "status": "inProgress"}}})
        emit({"method": "item/completed", "params": {"item": {"id": "exec-1", "type": "commandExecution", "command": "pwd", "aggregatedOutput": "/tmp\n", "status": "completed", "exitCode": 0}}})
        emit({"method": "turn/completed", "params": {"turn": {"id": "provider-turn", "status": "completed"}}})
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_codex, permissions).unwrap();

        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let mut run_config = config();
        run_config.session_id = uuid::Uuid::new_v4().to_string();
        run_config.run_id = uuid::Uuid::new_v4().to_string();
        run_config.thread_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.turn_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.client_request_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.cwd = temp.path().join("workspace");
        fs::create_dir_all(&run_config.cwd).unwrap();
        run_config.codex_bin = fake_codex.display().to_string();
        run_config.api_url = api_url;
        run_config.resume_thread_id = Some("provider-thread".to_string());
        run_config.transcript_wake_socket = Some(longhouse_home.join("agent/transcript-wake.sock"));
        run_config.model = Some("gpt-5.3-codex-low".to_string());
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_config.run_id,
                &run_config.session_id,
                run_config.thread_id.as_deref().unwrap(),
                run_config.turn_id.as_deref(),
                run_config.client_request_id.as_deref(),
                "codex",
            )
            .unwrap();
        let summary = start_codex_exec_once(run_config).await.unwrap();
        assert!(
            summary
                .argv
                .iter()
                .all(|argument| !argument.contains("model=")),
            "the selected model must not reach the provider process argv"
        );

        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(batch) = received.recv().await {
                events.extend(batch);
                if events.iter().any(|event: &Value| {
                    event.get("kind").and_then(Value::as_str) == Some("terminal_signal")
                }) {
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert!(summary.pid.is_some());
        assert!(!events
            .iter()
            .any(|event| event.to_string().contains("child output")));
        assert!(events.iter().any(|event| {
            event.get("kind").and_then(Value::as_str) == Some("binding_signal")
                && json_string(event, &["payload", "provider_thread_id"]).as_deref()
                    == Some("provider-thread")
        }));
        assert!(events.iter().any(|event| {
            json_string(event, &["payload", "progress_kind"]).as_deref()
                == Some("console_live_user_item")
                && json_string(event, &["payload", "input_origin", "authored_via"]).as_deref()
                    == Some("longhouse")
        }));
        assert!(events.iter().any(|event| {
            json_string(event, &["payload", "progress_kind"]).as_deref()
                == Some("bridge_live_transcript_delta")
                && json_string(event, &["payload", "live_text"]).as_deref() == Some("Working now")
        }));
        assert!(events.iter().any(|event| {
            json_string(event, &["payload", "progress_kind"]).as_deref()
                == Some("console_live_tool_item")
                && json_string(event, &["payload", "output"]).as_deref() == Some("/tmp\n")
        }));
        assert!(events.iter().any(|event| {
            event.get("kind").and_then(Value::as_str) == Some("terminal_signal")
                && json_string(event, &["payload", "terminal_state"]).as_deref()
                    == Some("run_completed")
        }));
        assert_eq!(
            crate::config::get_longhouse_home().unwrap(),
            longhouse_home,
            "default state roots resolve into this test's private Longhouse home"
        );
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&summary.run_id)
            .unwrap();
        let launch_id = claim.launch_id.clone().expect("invocation launch id");
        wait_for_codex_invocation_closed(&launch_id).await;
        assert_eq!(claim.invocation_state.as_deref(), Some("closed"));
        assert_eq!(claim.state, "terminal");
        assert_eq!(
            crate::config::get_agent_runtime_events_outbox_dir().unwrap(),
            longhouse_home.join("agent/runtime-events-outbox")
        );
        assert!(
            longhouse_home
                .join("managed-local/claims")
                .join(format!("{}.json", summary.session_id))
                .exists(),
            "source bindings are private to this run"
        );
        assert!(
            !crate::status_slot::slot_path(
                &crate::status_slot::status_slot_dir(&longhouse_home.join("agent"),),
                &summary.session_id,
            )
            .exists(),
            "the closed fake run leaves no current status"
        );
        assert!(
            !longhouse_home.join("agent/transcript-wake.sock").exists(),
            "the completion wake socket is private and not left behind"
        );
    }

    fn fake_app_server_for_scenario(temp: &Path, scenario: &str) -> (PathBuf, PathBuf) {
        let codex_bin = temp.join("codex");
        let input_log = temp.join("turn-inputs.txt");
        let script = r#"#!/usr/bin/env python3
import json, subprocess, sys, time
scenario = "__SCENARIO__"
input_log = __INPUT_LOG__
pending = {}
turn_count = 0
list_count = 0

def emit(value):
    print(json.dumps(value), flush=True)

def start_item(item_id, command):
    pending[item_id] = command
    emit({"method": "item/started", "params": {"item": {
        "id": item_id, "type": "commandExecution", "command": command,
        "status": "inProgress"
    }}})

def complete_item(item_id):
    command = pending.pop(item_id, None)
    if command is None:
        return
    emit({"method": "item/completed", "params": {"item": {
        "id": item_id, "type": "commandExecution", "command": command,
        "aggregatedOutput": "completed output for " + item_id + "\n",
        "status": "completed", "exitCode": 0
    }}})

for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
    elif method == "initialized":
        pass
    elif method == "config/read":
        emit({"id": msg["id"], "result": {"config": {}, "origins": {}}})
    elif method in ("thread/start", "thread/resume", "thread/fork"):
        thread_result = {"thread": {
            "id": "provider-thread", "path": "/tmp/fake-codex-rollout.jsonl"
        }}
        if scenario in ("PlainWithModel", "UserSendWithModel"):
            thread_result["model"] = "gpt-5.4"
            thread_result["reasoningEffort"] = "high"
        emit({"id": msg["id"], "result": thread_result})
    elif method == "turn/start":
        turn_count += 1
        turn_id = "provider-turn-" + str(turn_count)
        input_text = "\n".join(
            item.get("text", "") for item in msg.get("params", {}).get("input", [])
            if item.get("type") == "text"
        )
        with open(input_log, "a", encoding="utf-8") as stream:
            stream.write(input_text + "\n")
        emit({"id": msg["id"], "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
        emit({"method": "turn/started", "params": {"turn": {"id": turn_id, "status": "inProgress"}}})
        if scenario == "Plain":
            for method, status in [("turn/started", "inProgress"), ("turn/completed", "completed")]:
                emit({"method": method, "params": {"threadId": "child", "turn": {
                    "id": "child-turn", "status": status
                }}})
        if scenario == "TurnFailure":
            print("old startup warning", file=sys.stderr, flush=True)
            emit({"method": "turn/completed", "params": {"turn": {
                "id": turn_id, "status": "failed", "error": {"message": "request rejected"}
            }}})
            continue
        if scenario == "DieMidTurn":
            import os, signal
            os.kill(os.getpid(), signal.SIGKILL)
        fresh_stop_resume = scenario == "StopWhileParked" and input_text == "fresh turn after stop"
        if scenario.startswith("Goal"):
            assert turn_count == 1
            if scenario != "GoalAfterReply":
                emit({"method":"thread/goal/updated","params":{"goal":{"status":"active"}}})
            emit({"method":"thread/status/changed","params":{"status":{"type":"idle"}}})
            emit({"method":"turn/completed","params":{"turn":{"id":turn_id,"status":"completed"}}})
            if scenario in ("GoalInFlight", "GoalAfterReply"):
                continue
            time.sleep(0.6)
            print("{truncated", flush=True)
            emit({"method":"thread/status/changed","params":{"status":{"type":"active"}}})
            emit({"method":"turn/started","params":{"turn":{"id":"B","status":"inProgress"}}})
            emit({"method":"item/agentMessage/delta","params":{"itemId":"B-text","delta":"working on B"}})
            continue
        if turn_count == 1 and scenario not in ("Plain", "PlainWithModel") and not fresh_stop_resume:
            start_item("exec-1", "python3 -c 'print(\"first\")'")
            if scenario == "StopWhileParked":
                background = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
                with open(input_log + ".pid", "w", encoding="utf-8") as stream:
                    stream.write(str(background.pid))
            if scenario == "WakePending":
                start_item("exec-2", "python3 -c 'print(\"second\")'")
        elif scenario in ("Background", "UserSend", "UserSendWithModel") or (scenario == "WakePending" and turn_count >= 3):
            for item_id in list(pending):
                complete_item(item_id)
        emit({"method": "item/agentMessage/delta", "params": {
            "itemId": "message-" + str(turn_count), "delta": "fake response"
        }})
        emit({"method": "item/completed", "params": {"item": {
            "id": "message-" + str(turn_count), "type": "agentMessage"
        }}})
        emit({"method": "turn/completed", "params": {
            "turn": {"id": turn_id, "status": "completed"}
        }})
    elif method == "thread/goal/clear":
        with open(input_log, "a", encoding="utf-8") as stream:
            stream.write("goal cleared\n")
        emit({"id": msg["id"], "result": {}})
    elif method in ("thread/compact/start", "review/start", "thread/goal/set"):
        with open(input_log, "a", encoding="utf-8") as stream:
            stream.write(method + "\n")
        emit({"id": msg["id"], "result": {}})
    elif method == "turn/steer":
        if scenario == "NativeWakeSlow":
            with open(input_log, "a", encoding="utf-8") as stream:
                stream.write("UNEXPECTED_STEER\n")
        assert msg["params"]["expectedTurnId"] == "B"
        emit({"id":msg["id"],"result":{}})
        emit({"method":"thread/goal/updated","params":{"goal":{"status":"complete"}}})
        emit({"method":"thread/status/changed","params":{"status":{"type":"idle"}}})
        emit({"method":"turn/completed","params":{"turn":{"id":"B","status":"completed"}}})
    elif method == "thread/backgroundTerminals/list":
        if scenario in ("GoalInFlight", "GoalAfterReply") and list_count == 0:
            if scenario == "GoalAfterReply":
                emit({"id":msg["id"],"result":{"data":[],"nextCursor":None}})
            emit({"method":"thread/status/changed","params":{"status":{"type":"active"}}})
            emit({"method":"turn/started","params":{"turn":{"id":"B","status":"inProgress"}}})
            emit({"method":"item/agentMessage/delta","params":{"itemId":"B-text","delta":"working on B"}})
            if scenario == "GoalAfterReply":
                list_count += 1
                continue
        if scenario.startswith("Goal") and list_count == 1:
            list_count += 1
            emit({"id":msg["id"],"error":{"code":-32000,"message":"temporarily unavailable"}})
            continue
        if scenario.startswith("Goal") and list_count == 2:
            list_count += 1
            emit({"id":msg["id"],"result":{"data":[],"nextCursor":"more"}})
            continue
        if scenario.startswith("Goal") and list_count >= 3:
            with open(input_log, "a") as stream:
                stream.write("inventory recovered\n")
        list_count += 1
        if scenario == "NativeWake" and list_count == 2:
            complete_item("exec-1")
            emit({"method":"turn/started","params":{"turn":{"id":"B","status":"inProgress"}}})
            emit({"method":"turn/completed","params":{"turn":{"id":"B","status":"completed"}}})
        if scenario == "NativeWakeSlow" and list_count == 2:
            complete_item("exec-1")
            emit({"method":"turn/started","params":{"turn":{"id":"B","status":"inProgress"}}})
            time.sleep(0.35)
            emit({"method":"turn/completed","params":{"turn":{"id":"B","status":"completed"}}})
        if scenario == "WakePending" and list_count == 2:
            complete_item("exec-1")
        elif scenario == "WakeDrained" and list_count == 2:
            complete_item("exec-1")
        elif scenario == "WakePending" and list_count == 3:
            complete_item("exec-2")
        data = [{
            "itemId": item_id, "processId": "process-" + item_id,
            "command": command, "cwd": "/tmp"
        } for item_id, command in pending.items()]
        emit({"id": msg["id"], "result": {"data": data, "nextCursor": None}})
"#
            .replace("__SCENARIO__", scenario)
            .replace(
                "__INPUT_LOG__",
                &serde_json::to_string(&input_log.display().to_string()).unwrap(),
            );
        fs::write(&codex_bin, script).unwrap();
        let mut permissions = fs::metadata(&codex_bin).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&codex_bin, permissions).unwrap();
        (codex_bin, input_log)
    }

    fn claim_codex_test_run(config: &CodexExecRunConfig) {
        let registry = crate::turn_claims::default_registry().unwrap();
        assert!(matches!(
            registry
                .claim(
                    &config.run_id,
                    &config.session_id,
                    config.thread_id.as_deref().unwrap(),
                    config.turn_id.as_deref(),
                    config.client_request_id.as_deref(),
                    "codex",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
    }

    fn scenario_run_config(
        root: &Path,
        api_url: &str,
        codex_bin: &Path,
        prompt: &str,
    ) -> CodexExecRunConfig {
        let mut run_config = config();
        run_config.session_id = uuid::Uuid::new_v4().to_string();
        run_config.run_id = uuid::Uuid::new_v4().to_string();
        run_config.thread_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.turn_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.client_request_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.cwd = root.to_path_buf();
        run_config.api_url = api_url.to_string();
        run_config.codex_bin = codex_bin.display().to_string();
        run_config.prompt = prompt.to_string();
        run_config.resume_thread_id = None;
        run_config.fork_thread_id = None;
        run_config.transcript_wake_socket = Some(root.join("longhouse/agent/transcript-wake.sock"));
        run_config
    }

    async fn wait_for_captured_event(
        receiver: &mut mpsc::UnboundedReceiver<Vec<Value>>,
        events: &mut Vec<Value>,
        predicate: impl Fn(&Value) -> bool,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(event) = events.iter().find(|event| predicate(event)).cloned() {
                    return event;
                }
                let batch = receiver.recv().await.expect("runtime event stream closed");
                events.extend(batch);
            }
        })
        .await
        .expect("timed out waiting for Codex runtime event")
    }

    async fn wait_for_codex_invocation_closed(launch_id: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while crate::console_lifecycle::lookup_launch(launch_id).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Codex invocation did not close");
    }

    fn runtime_outbox_events() -> Vec<Value> {
        let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
        fs::read_dir(outbox)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .filter_map(|path| fs::read(path).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect()
    }

    /// A turn started the moment the previous one reports its terminal must
    /// not find the conversation still locked by the previous monitor, which
    /// is still shutting its app-server down. Repeated, because the window
    /// is short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_started_right_after_the_last_one_ends_is_never_refused_for_the_lock() {
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let (fake_codex, _input_log) = fake_app_server_for_scenario(temp.path(), "Plain");
        let (api_url, _received) = spawn_runtime_capture_server().await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        let mut refused = Vec::new();
        let mut previous: Option<String> = None;
        for round in 0..8 {
            if let Some(run_id) = previous.as_ref() {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                while registry.read(run_id).unwrap().state != "terminal" {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "round {round} never ended"
                    );
                    tokio::task::yield_now().await;
                }
            }
            let mut config = scenario_run_config(temp.path(), &api_url, &fake_codex, "plain turn");
            config.session_id = session_id.clone();
            claim_codex_test_run(&config);
            match start_codex_exec_once(config.clone()).await {
                Ok(_) => previous = Some(config.run_id),
                Err(error) => {
                    refused.push(format!("round {round}: {error:#}"));
                    break;
                }
            }
        }
        if let Some(run_id) = previous {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let claim = registry.read(&run_id).unwrap();
                if claim.state == "terminal" {
                    if let Some(launch_id) = claim.launch_id.as_deref() {
                        wait_for_codex_invocation_closed(launch_id).await;
                    }
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_whose_app_server_dies_fails_as_a_crash() {
        assert_turn_failure("DieMidTurn", "exited before the turn ended").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_failure_takes_precedence_over_worker_stderr() {
        assert_turn_failure("TurnFailure", "request rejected").await;
    }

    async fn assert_turn_failure(scenario: &str, expected: &str) {
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let (fake_codex, _input_log) = fake_app_server_for_scenario(temp.path(), scenario);
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let config = scenario_run_config(temp.path(), &api_url, &fake_codex, "say hello");
        claim_codex_test_run(&config);
        start_codex_exec_once(config.clone()).await.unwrap();
        let registry = crate::turn_claims::default_registry().unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let claim = loop {
            let claim = registry.read(&config.run_id).unwrap();
            if claim.state == "terminal" {
                break claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the turn of a dead app-server never ended"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let result = claim.result.unwrap();
        assert_eq!(result["terminal_state"], "run_failed", "{result}");
        let mut events = Vec::new();
        let terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["kind"] == "terminal_signal"
        })
        .await;
        let detail = terminal["payload"]["stderr_tail"].as_str().unwrap();
        assert!(detail.contains(expected), "{terminal}");
        assert!(!detail.contains("old startup warning"), "{terminal}");
        if let Some(launch_id) = claim.launch_id.as_deref() {
            wait_for_codex_invocation_closed(launch_id).await;
        }
    }

    fn run_codex_scenario(
        scenario: crate::console_lifecycle::conformance::LifecycleScenario,
    ) -> crate::console_lifecycle::conformance::ScenarioFuture {
        Box::pin(async move { run_codex_scenario_inner(scenario).await })
    }

    async fn run_codex_scenario_inner(
        scenario: crate::console_lifecycle::conformance::LifecycleScenario,
    ) -> crate::console_lifecycle::conformance::ScenarioOutcome {
        use crate::console_lifecycle::conformance::{LifecycleScenario, ScenarioOutcome};

        // Decide support before launching a fake worker. Returning while it
        // is parked leaves the provider thread owned across tests.
        match scenario {
            LifecycleScenario::Restart => {
                run_codex_restart_scenario(false).await;
                return ScenarioOutcome::Passed;
            }
            LifecycleScenario::WakeUserSend
            | LifecycleScenario::WakeUnboundDrained
            | LifecycleScenario::WakeImmediateUnbound
            | LifecycleScenario::CompletionDuringReply => {
                return ScenarioOutcome::Unsupported(
                    "Codex uses explicit background terminal polling",
                );
            }
            _ => {}
        }
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let scenario_name = format!("{scenario:?}");
        let (fake_codex, input_log) = fake_app_server_for_scenario(temp.path(), &scenario_name);
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let mut first_config =
            scenario_run_config(temp.path(), &api_url, &fake_codex, "scenario=background");
        first_config.prompt = if scenario == LifecycleScenario::Plain {
            "plain turn".to_string()
        } else {
            "start a background command".to_string()
        };
        claim_codex_test_run(&first_config);
        let first = start_codex_exec_once(first_config.clone()).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == first.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let first_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&first.run_id)
            .unwrap();
        let launch_id = first_claim.launch_id.clone().unwrap();
        match scenario {
            LifecycleScenario::Plain => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("closed"));
                assert_eq!(first_claim.pending_count, 0);
                assert_fake_process_group_gone(first.process_group_id.unwrap()).await;
                return ScenarioOutcome::Passed;
            }
            LifecycleScenario::Background
            | LifecycleScenario::UserSend
            | LifecycleScenario::WakePending
            | LifecycleScenario::WakeDrained
            | LifecycleScenario::StopWhileParked => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let expected_pending = if scenario == LifecycleScenario::WakePending {
                    2
                } else {
                    1
                };
                assert_eq!(first_claim.pending_count, expected_pending);
                let delegation = wait_for_captured_event(&mut received, &mut events, |event| {
                    event["run_id"] == first.run_id && event["kind"] == "delegation_signal"
                })
                .await;
                assert_eq!(
                    delegation["payload"]["delegation"]["count"],
                    expected_pending
                );
                assert_eq!(
                    delegation["payload"]["delegation"]["items"][0]["kind"],
                    "shell"
                );
                assert!(crate::process_group::group_is_alive(
                    first.process_group_id.unwrap()
                ));
                assert!(
                    !crate::status_slot::slot_path(
                        &crate::status_slot::status_slot_dir(&longhouse_home.join("agent")),
                        &first.session_id,
                    )
                    .exists(),
                    "parked background work retains its claim but not foreground thinking"
                );
            }
            _ => unreachable!("handled before launching the worker"),
        }
        if scenario == LifecycleScenario::StopWhileParked {
            let background_pid: u32 = fs::read_to_string(format!("{}.pid", input_log.display()))
                .unwrap()
                .parse()
                .unwrap();
            assert!(crate::process_identity::try_collect_process_fact(background_pid).is_some());
            let invocation = crate::console_lifecycle::lookup_launch(&launch_id).unwrap();
            let stopped =
                close_parked_codex_invocation(&first_claim, invocation, "codex-lifecycle-test")
                    .await
                    .unwrap()
                    .expect("parked Codex invocation should close");
            assert_eq!(stopped.stopped.len(), 1);
            assert_eq!(stopped.stopped[0].id, "exec-1");
            crate::process_group::assert_group_gone(first.process_group_id.unwrap(), "stopped")
                .await;
            assert!(crate::process_identity::try_collect_process_fact(background_pid).is_none());
            wait_for_codex_invocation_closed(&launch_id).await;

            let close_events = runtime_outbox_events()
                .into_iter()
                .filter(|event| event["session_id"] == first.session_id)
                .collect::<Vec<_>>();
            let closed = close_events
                .iter()
                .find(|event| event["kind"] == "invocation_closed")
                .expect("Codex user-stop close event");
            assert_eq!(closed["run_id"], first.run_id);
            assert_eq!(closed["provider"], "codex");
            assert_eq!(closed["source"], CODEX_EXEC_RUNTIME_SOURCE);
            assert_eq!(closed["payload"]["invocation_id"], launch_id);
            assert_eq!(closed["payload"]["reason"], "user_stop");
            assert_eq!(closed["payload"]["stopped"][0]["id"], "exec-1");
            let empty = close_events
                .iter()
                .find(|event| {
                    event["kind"] == "delegation_signal"
                        && event["dedupe_key"] == format!("close:{launch_id}:delegation")
                })
                .expect("empty delegation snapshot after close");
            assert_eq!(empty["payload"]["delegation"]["count"], 0);

            let mut resumed_config =
                scenario_run_config(temp.path(), &api_url, &fake_codex, "fresh turn after stop");
            resumed_config.session_id = first.session_id.clone();
            resumed_config.thread_id = first_config.thread_id.clone();
            resumed_config.resume_thread_id = Some("provider-thread".to_string());
            resumed_config.origin = "user".to_string();
            claim_codex_test_run(&resumed_config);
            let resumed = start_codex_exec_once(resumed_config).await.unwrap();
            assert_ne!(resumed.pid, first.pid);
            assert_ne!(resumed.process_group_id, first.process_group_id);
            let resumed_terminal = wait_for_captured_event(&mut received, &mut events, |event| {
                event["run_id"] == resumed.run_id && event["kind"] == "terminal_signal"
            })
            .await;
            assert_eq!(
                resumed_terminal["payload"]["terminal_state"],
                "run_completed"
            );
            let resumed_claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&resumed.run_id)
                .unwrap();
            assert_eq!(resumed_claim.invocation_state.as_deref(), Some("closed"));
            assert_eq!(resumed_claim.pending_count, 0);
            wait_for_codex_invocation_closed(&resumed_claim.launch_id.clone().unwrap()).await;
            assert_fake_process_group_gone(resumed.process_group_id.unwrap()).await;
            return ScenarioOutcome::Passed;
        }

        if matches!(
            scenario,
            LifecycleScenario::WakePending | LifecycleScenario::WakeDrained
        ) {
            wait_for_codex_invocation_closed(&launch_id).await;
            assert_fake_process_group_gone(first.process_group_id.unwrap()).await;
            while let Ok(batch) = received.try_recv() {
                events.extend(batch);
            }
            assert!(!events.iter().any(|e| e["kind"] == "wake_signal"));
            assert_eq!(fs::read_to_string(input_log).unwrap().lines().count(), 1);
            return ScenarioOutcome::Passed;
        }

        let mut user_config = scenario_run_config(
            temp.path(),
            &api_url,
            &fake_codex,
            "continue from the parked invocation",
        );
        user_config.session_id = first.session_id.clone();
        user_config.thread_id = first_config.thread_id.clone();
        user_config.resume_thread_id = Some("provider-thread".to_string());
        user_config.origin = "user".to_string();
        claim_codex_test_run(&user_config);
        let user_run = start_codex_exec_once(user_config.clone()).await.unwrap();
        assert_eq!(user_run.pid, first.pid);
        assert_eq!(user_run.process_group_id, first.process_group_id);
        let user_terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == user_run.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let user_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&user_run.run_id)
            .unwrap();
        assert_eq!(user_claim.origin.as_deref(), Some("user"));
        assert!(user_claim.adopted_parked_invocation);
        assert_eq!(user_claim.invocation_state.as_deref(), Some("closed"));
        assert_eq!(user_terminal["payload"]["invocation"]["state"], "closed");
        assert!(fs::read_to_string(input_log)
            .unwrap()
            .contains("continue from the parked invocation"));
        wait_for_codex_invocation_closed(&launch_id).await;
        assert_fake_process_group_gone(first.process_group_id.unwrap()).await;
        ScenarioOutcome::Passed
    }

    /// A turn the host sent without the provider thread id (it had not
    /// recorded the binding yet) belongs to the session's live worker. It used
    /// to start a second `codex app-server`, which failed on the session's
    /// conversation lock: "already has an active Longhouse owner on this
    /// machine" (self-host stranger run, 2026-12-08).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_without_the_provider_thread_goes_to_the_sessions_live_worker() {
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let (fake_codex, input_log) = fake_app_server_for_scenario(temp.path(), "UserSend");
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let first_config = scenario_run_config(
            temp.path(),
            &api_url,
            &fake_codex,
            "start a background command",
        );
        claim_codex_test_run(&first_config);
        let first = start_codex_exec_once(first_config.clone()).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == first.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let first_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&first.run_id)
            .unwrap();
        assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
        let launch_id = first_claim.launch_id.clone().unwrap();

        let mut user_config = scenario_run_config(
            temp.path(),
            &api_url,
            &fake_codex,
            "a turn with no thread id",
        );
        user_config.session_id = first.session_id.clone();
        user_config.thread_id = first_config.thread_id.clone();
        user_config.resume_thread_id = None;
        user_config.origin = "user".to_string();
        claim_codex_test_run(&user_config);
        let user_run = start_codex_exec_once(user_config.clone()).await.unwrap();
        assert_eq!(user_run.pid, first.pid, "the live worker took the turn");
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == user_run.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let user_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&user_run.run_id)
            .unwrap();
        assert!(user_claim.adopted_parked_invocation);
        assert!(fs::read_to_string(input_log)
            .unwrap()
            .contains("a turn with no thread id"));
        wait_for_codex_invocation_closed(&launch_id).await;
        assert_fake_process_group_gone(first.process_group_id.unwrap()).await;
    }

    async fn assert_fake_process_group_gone(process_group_id: i32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while crate::process_group::group_is_alive(process_group_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fake Codex process group survived lifecycle close");
    }

    #[tokio::test]
    async fn parked_native_wake_finishes_even_if_the_host_never_binds_it() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "NativeWake");
        let (url, mut received) = spawn_runtime_capture_server().await;
        let config = scenario_run_config(temp.path(), &url, &fake, "only prompt");
        claim_codex_test_run(&config);
        let run = start_codex_exec_once(config).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["kind"] == "wake_signal"
        })
        .await;
        assert_fake_process_group_gone(run.process_group_id.unwrap()).await;
        assert_eq!(fs::read_to_string(log).unwrap(), "only prompt\n");
    }

    async fn native_goal_turn_accepts_a_steer_without_a_second_prompt(scenario: &str) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (fake, log) = fake_app_server_for_scenario(temp.path(), scenario);
        let (url, mut received) = spawn_runtime_capture_server().await;
        let config = scenario_run_config(temp.path(), &url, &fake, "only prompt");
        claim_codex_test_run(&config);
        let run = start_codex_exec_once(config).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |e| {
            e["payload"]["live_text"] == "working on B"
        })
        .await;
        assert!(events
            .iter()
            .all(|e| e["kind"] != "terminal_signal" && e["kind"] != "wake_signal"));
        assert_eq!(
            steer_codex_console_turn(&run.run_id, "steer B", &[]).await,
            Ok(())
        );
        let terminal = wait_for_captured_event(&mut received, &mut events, |e| {
            e["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
        assert_fake_process_group_gone(run.process_group_id.unwrap()).await;
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "only prompt\ninventory recovered\n"
        );
    }

    #[tokio::test]
    async fn native_goal_turn_in_flight_preempts_inventory_and_accepts_steer() {
        native_goal_turn_accepts_a_steer_without_a_second_prompt("GoalInFlight").await;
    }

    #[tokio::test]
    async fn native_goal_turn_delayed_preempts_inventory_and_accepts_steer() {
        native_goal_turn_accepts_a_steer_without_a_second_prompt("GoalDelayed").await;
    }

    #[tokio::test]
    async fn native_goal_turn_after_the_reply_preempts_inventory_and_accepts_steer() {
        native_goal_turn_accepts_a_steer_without_a_second_prompt("GoalAfterReply").await;
    }

    /// `/goal clear` sent while a Console turn runs goes into that turn, as
    /// Codex's terminal runs it, and the turn carries on; a command that may
    /// start a turn of its own is refused so it waits for the turn's end.
    #[tokio::test]
    async fn a_command_codex_runs_mid_turn_goes_into_the_running_turn() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "GoalInFlight");
        let (url, mut received) = spawn_runtime_capture_server().await;
        let config = scenario_run_config(temp.path(), &url, &fake, "only prompt");
        claim_codex_test_run(&config);
        let run = start_codex_exec_once(config).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |e| {
            e["payload"]["live_text"] == "working on B"
        })
        .await;
        let clear = crate::slash_input::command("/goal clear").unwrap();
        assert_eq!(run_codex_console_command(&run.run_id, clear).await, Ok(()));
        let set = crate::slash_input::command("/goal ship it").unwrap();
        assert_eq!(
            run_codex_console_command(&run.run_id, set).await,
            Err("turn_not_steerable".to_string())
        );
        assert!(events.iter().all(|e| e["kind"] != "terminal_signal"));
        assert_eq!(
            steer_codex_console_turn(&run.run_id, "steer B", &[]).await,
            Ok(())
        );
        let terminal = wait_for_captured_event(&mut received, &mut events, |e| {
            e["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
        assert_fake_process_group_gone(run.process_group_id.unwrap()).await;
        let lines = fs::read_to_string(log).unwrap();
        assert_eq!(
            lines.lines().filter(|l| *l == "goal cleared").count(),
            1,
            "{lines}"
        );
        assert_eq!(lines.lines().next(), Some("only prompt"));
    }

    async fn run_codex_restart_scenario(exit_after_steer: bool) {
        run_codex_restart_case(exit_after_steer, false).await;
    }

    #[tokio::test]
    async fn restart_with_unread_goal_boundary_adopts_the_continuation() {
        run_codex_restart_case(false, true).await;
    }

    async fn run_codex_restart_case(exit_after_steer: bool, crosses_boundary: bool) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let fake_codex = temp.path().join("codex");
        let steer_log = temp.path().join("steer.txt");
        let script = r#"#!/usr/bin/env python3
import json, sys
steer_log = __STEER_LOG__

def emit(value):
    print(json.dumps(value), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
    elif method == "initialized":
        pass
    elif method == "config/read":
        emit({"id": msg["id"], "result": {"config": {}, "origins": {}}})
    elif method == "thread/start":
        emit({"id": msg["id"], "result": {"thread": {
            "id": "provider-thread", "path": "/tmp/fake-codex-rollout.jsonl"
        }}})
    elif method == "turn/start":
        emit({"id": msg["id"], "result": {"turn": {
            "id": "provider-turn", "status": "inProgress"
        }}})
        emit({"method": "turn/started", "params": {"turn": {
            "id": "provider-turn", "status": "inProgress"
        }}})
        emit({"method": "item/agentMessage/delta", "params": {
            "itemId": "before-restart", "delta": "before-restart"
        }})
    elif method == "test/advance":
        emit({"method":"thread/goal/updated","params":{"goal":{"status":"active"}}})
        emit({"method":"turn/completed","params":{"turn":{"id":"provider-turn","status":"completed"}}})
        emit({"method":"turn/started","params":{"turn":{"id":"continued","status":"inProgress"}}})
        emit({"method":"item/agentMessage/delta","params":{"itemId":"continued","delta":"native continuation"}})
    elif method == "turn/steer":
        assert msg["params"]["expectedTurnId"] == __EXPECTED__
        text = "".join(
            item.get("text", "") for item in msg.get("params", {}).get("input", [])
            if item.get("type") == "text"
        )
        images = ",".join(
            item.get("path", "") for item in msg.get("params", {}).get("input", [])
            if item.get("type") == "localImage"
        )
        with open(steer_log, "a", encoding="utf-8") as stream:
            stream.write(text + "|" + images + "\n")
        emit({"id": msg["id"], "result": {}})
        emit({"method": "item/agentMessage/delta", "params": {
            "itemId": "after-restart", "delta": "after-recovery-steer"
        }})
        if __EXIT_AFTER_STEER__:
            break
    elif method == "turn/interrupt":
        emit({"id": msg["id"], "result": {}})
        emit({"method": "turn/completed", "params": {"turn": {
            "id": __EXPECTED__, "status": "interrupted"
        }}})
        break
    elif method == "thread/backgroundTerminals/list":
        emit({"id": msg["id"], "result": {"data": [], "nextCursor": None}})
"#
        .replace("__EXPECTED__", if crosses_boundary { "'continued'" } else { "'provider-turn'" })
        .replace(
            "__EXIT_AFTER_STEER__",
            if exit_after_steer { "True" } else { "False" },
        )
        .replace(
            "__STEER_LOG__",
            &serde_json::to_string(&steer_log.display().to_string()).unwrap(),
        );
        fs::write(&fake_codex, script).unwrap();
        let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_codex, permissions).unwrap();

        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let mut run_config =
            scenario_run_config(temp.path(), &api_url, &fake_codex, "keep working");
        run_config.machine_name = "fake-box".to_string();
        run_config.model = None;
        claim_codex_test_run(&run_config);
        let started = start_codex_exec_once(run_config.clone()).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == started.run_id
                && event["payload"]["progress_kind"] == "bridge_live_transcript_delta"
                && event["payload"]["live_text"] == "before-restart"
        })
        .await;
        let registry = crate::turn_claims::default_registry().unwrap();
        let claim = registry.read(&started.run_id).unwrap();
        let launch_id = claim.launch_id.clone().unwrap();
        let stdout_path = PathBuf::from(claim.stdout_path.as_deref().unwrap());
        let pid = claim.pid.unwrap();
        let process_group_id = claim.process_group_id.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let claim = registry.read(&started.run_id).unwrap();
                let output_len = fs::metadata(&stdout_path).unwrap().len();
                if claim.projected_stdout_offset == output_len {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Codex output checkpoint did not reach the complete file");

        crate::console_lifecycle::stop_test_monitor(&launch_id).await;
        crate::console_lifecycle::unregister(&launch_id);
        codex_console_input_registry()
            .lock()
            .unwrap()
            .remove(&launch_id);
        assert!(
            crate::process_group::group_is_alive(process_group_id),
            "simulated engine restart must leave the provider running"
        );

        if crosses_boundary {
            crate::console_rpc::write_command(
                &stdout_path.with_file_name(crate::console_rpc::RPC_STDIN),
                &json!({"method":"test/advance"}),
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !fs::read_to_string(&stdout_path)
                    .unwrap()
                    .contains("native continuation")
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(
            recover_codex_exec_turns_with_credentials(
                "fake-box",
                Some(temp.path().join("agent.db")),
                api_url,
                run_config.api_token.clone(),
            )
            .await
            .unwrap(),
            1
        );
        if crosses_boundary {
            wait_for_captured_event(&mut received, &mut events, |e| {
                e["payload"]["live_text"] == "native continuation"
            })
            .await;
            assert!(crate::process_group::group_is_alive(process_group_id));
        }
        assert_eq!(
            steer_codex_console_turn(
                &started.run_id,
                "append after recovery",
                &[PathBuf::from("/staged/shot.png")]
            )
            .await,
            Ok(())
        );
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == started.run_id
                && event["payload"]["progress_kind"] == "bridge_live_transcript_delta"
                && event["payload"]["live_text"] == "after-recovery-steer"
        })
        .await;
        if !exit_after_steer {
            assert_eq!(interrupt_codex_console_turn(&started.run_id).await, Ok(()));
        }
        let terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == started.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        wait_for_codex_invocation_closed(&launch_id).await;

        let claim = registry.read(&started.run_id).unwrap();
        assert_eq!(claim.state, "terminal");
        let state = &claim.result.as_ref().unwrap()["terminal_state"];
        if exit_after_steer {
            assert_eq!(state, "run_failed");
            assert!(terminal["payload"]["stderr_tail"]
                .as_str()
                .unwrap()
                .contains("exited before the turn ended"));
        } else {
            assert_eq!(state, "run_cancelled");
        }
        assert_eq!(claim.invocation_state.as_deref(), Some("closed"));
        // The staged image reaches `turn/steer` as a native `localImage` item.
        assert!(fs::read_to_string(steer_log)
            .unwrap()
            .contains("append after recovery|/staged/shot.png"));
        let output = fs::read_to_string(&stdout_path).unwrap();
        assert!(output.contains("before-restart"));
        assert!(output.contains("after-recovery-steer"));
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event["run_id"] == started.run_id
                        && event["payload"]["progress_kind"] == "bridge_live_transcript_delta"
                        && event["payload"]["live_text"] == "before-restart"
                })
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event["run_id"] == started.run_id
                        && event["payload"]["progress_kind"] == "bridge_live_transcript_delta"
                        && event["payload"]["live_text"] == "after-recovery-steer"
                })
                .count(),
            1
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut status = 0;
                let result =
                    unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if result == pid as libc::pid_t
                    || (result < 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovered fake Codex process was not reaped");
        assert_fake_process_group_gone(process_group_id).await;

        assert_reused_codex_pid_is_not_adopted(temp.path()).await;
    }

    async fn assert_reused_codex_pid_is_not_adopted(temp: &Path) {
        let root = temp.join("reused-pid");
        fs::create_dir_all(&root).unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(root.join("claims"));
        let (mut child, _) = spawn_fake_codex_process(&root);
        let pid = child.id();
        let process_group_id = i32::try_from(pid).unwrap();
        let old_start = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%a %b %e %H:%M:%S %Y")
            .to_string();
        let run_id = uuid::Uuid::new_v4().to_string();
        seed_codex_claim(&registry, &run_id, Some(pid), Some(old_start));
        let outbox = root.join("outbox");
        let process_facts = crate::process_identity::try_collect_process_facts_by_pid().unwrap();
        assert_eq!(
            recover_live_codex_exec_claims(
                &registry,
                &outbox,
                "fake-box",
                &process_facts,
                None,
                "http://127.0.0.1:1",
                "token",
            )
            .await
            .unwrap(),
            0
        );
        assert!(
            crate::process_group::group_is_alive(process_group_id),
            "a reused PID must be neither adopted nor signalled"
        );
        assert_eq!(registry.read(&run_id).unwrap().state, "spawned");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn codex_console_lifecycle_conformance_runs_phase_one_scenarios() {
        let adapters: [(
            &'static str,
            crate::console_lifecycle::conformance::ScenarioRunner,
        ); 1] = [("codex", run_codex_scenario)];
        crate::console_lifecycle::conformance::run_phase_one(&adapters).await;
    }
    /// Drive one real turn and return (provider thread id, assistant text).
    async fn run_installed_codex_turn(
        run_config: CodexExecRunConfig,
        needle: &str,
    ) -> (String, bool) {
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let mut run_config = run_config;
        run_config.api_url = api_url;
        run_config.codex_bin =
            std::env::var("LONGHOUSE_TEST_CODEX_BIN").unwrap_or_else(|_| "codex".to_string());
        start_codex_exec_once(run_config).await.unwrap();

        let mut provider_thread_id = None;
        let mut saw_needle = false;
        let mut saw_terminal = false;
        tokio::time::timeout(Duration::from_secs(180), async {
            while let Some(batch) = received.recv().await {
                for event in batch {
                    if event.get("kind").and_then(Value::as_str) == Some("binding_signal") {
                        provider_thread_id =
                            json_string(&event, &["payload", "provider_thread_id"]);
                    }
                    saw_needle |= json_string(&event, &["payload", "live_text"])
                        .is_some_and(|text| text.contains(needle));
                    saw_terminal |=
                        event.get("kind").and_then(Value::as_str) == Some("terminal_signal");
                }
                if saw_terminal && provider_thread_id.is_some() {
                    break;
                }
            }
        })
        .await
        .expect("installed Codex turn did not reach a terminal signal");

        (
            provider_thread_id.expect("adapter never bound a provider thread"),
            saw_needle,
        )
    }

    /// The premise the whole branching design rests on: a fork produces a
    /// *second* thread that still remembers the parent, and the child's later
    /// turns continue the child rather than the parent.
    ///
    /// Unit tests cover the method choice and the fail-closed identity check
    /// against a stub. This is the part only the installed binary can answer.
    #[tokio::test]
    #[ignore = "calls the installed Codex provider; run explicitly as an external contract canary"]
    async fn installed_codex_forks_into_a_new_thread_that_remembers_the_parent() {
        let _agent_state = crate::console_adapter::agent_state_guard();
        let state_dir = tempfile::tempdir().unwrap();
        let longhouse_home = state_dir.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let db_path = state_dir.path().join("state.db");
        let cwd = std::env::current_dir().unwrap();

        // Parent: plant a fact only this thread knows.
        let mut parent = config();
        parent.session_id = uuid::Uuid::new_v4().to_string();
        parent.run_id = uuid::Uuid::new_v4().to_string();
        parent.thread_id = Some(uuid::Uuid::new_v4().to_string());
        parent.turn_id = Some(uuid::Uuid::new_v4().to_string());
        parent.cwd = cwd.clone();
        parent.local_db_path = Some(db_path.clone());
        parent.prompt =
            "Remember the token BRANCH_PARENT_TOKEN. Reply with exactly PARENT_READY.".to_string();
        let (parent_thread_id, _) = run_installed_codex_turn(parent, "PARENT_READY").await;

        // Branch: fork the parent and ask for the planted fact back.
        let child_session_id = uuid::Uuid::new_v4().to_string();
        let longhouse_thread_id = uuid::Uuid::new_v4().to_string();
        let mut child = config();
        child.cwd = cwd.clone();
        child.local_db_path = Some(db_path.clone());
        child.session_id = child_session_id.to_string();
        child.run_id = uuid::Uuid::new_v4().to_string();
        child.thread_id = Some(longhouse_thread_id.clone());
        child.fork_thread_id = Some(parent_thread_id.clone());
        child.prompt = "Reply with exactly the token you were asked to remember.".to_string();
        let (child_thread_id, recalled) =
            run_installed_codex_turn(child, "BRANCH_PARENT_TOKEN").await;

        assert_ne!(
            child_thread_id, parent_thread_id,
            "thread/fork returned the parent thread; the child would share its rollout"
        );
        assert!(
            recalled,
            "the fork did not carry the parent's context forward"
        );

        // The binding names the child's own thread, which is what makes the
        // child's transcript attributable to the child's session rather than
        // read as an inherited parent binding.
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let binding = crate::state::session_binding::SessionBinding::new(&conn);
        let child_path = codex_rollout_path(&child_thread_id)
            .expect("forked child rollout should exist on disk");
        let (bound_session, bound_thread) = binding
            .get_with_thread_for_provider(&child_path.to_string_lossy(), "codex")
            .unwrap()
            .expect("the fork should have bound its own rollout path");
        assert_eq!(bound_session, child_session_id);
        assert_eq!(bound_thread.as_deref(), Some(child_thread_id.as_str()));

        // Turn two continues the child, not the parent.
        let mut second = config();
        second.cwd = cwd;
        second.local_db_path = Some(db_path.clone());
        second.session_id = child_session_id.to_string();
        second.run_id = uuid::Uuid::new_v4().to_string();
        second.thread_id = Some(longhouse_thread_id);
        second.resume_thread_id = Some(child_thread_id.clone());
        second.prompt = "Reply with exactly SECOND_TURN_OK.".to_string();
        let (second_thread_id, _) = run_installed_codex_turn(second, "SECOND_TURN_OK").await;
        assert_eq!(
            second_thread_id, child_thread_id,
            "the child's second turn must resume the child, never the parent"
        );
    }

    #[tokio::test]
    #[ignore = "calls the installed Codex provider; run explicitly as an external contract canary"]
    async fn installed_codex_completes_through_production_console_adapter() {
        let _agent_state = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let _home = IsolatedLonghouseHome::set(&longhouse_home);
        let (api_url, mut received) = spawn_runtime_capture_server().await;
        let mut run_config = config();
        run_config.session_id = uuid::Uuid::new_v4().to_string();
        run_config.run_id = uuid::Uuid::new_v4().to_string();
        run_config.thread_id = Some(uuid::Uuid::new_v4().to_string());
        run_config.cwd = std::env::current_dir().unwrap();
        run_config.api_url = api_url;
        run_config.codex_bin =
            std::env::var("LONGHOUSE_TEST_CODEX_BIN").unwrap_or_else(|_| "codex".to_string());
        run_config.transcript_wake_socket = Some(longhouse_home.join("agent/transcript-wake.sock"));
        run_config.prompt = "Reply with exactly PRODUCTION_ADAPTER_CANARY_OK.".to_string();
        prewarm_codex_console_workers().await;
        let summary = start_codex_exec_once(run_config).await.unwrap();

        let mut saw_text = false;
        let mut saw_terminal = false;
        let mut warm_lease_to_turn_write_ms = None;
        tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(batch) = received.recv().await {
                for event in batch {
                    if json_string(&event, &["payload", "progress_kind"]).as_deref()
                        == Some("console_latency_stage")
                        && json_string(&event, &["payload", "stage"]).as_deref()
                            == Some("turn_start_write")
                        && event["payload"]["metrics"]["warm_hit"].as_bool() == Some(true)
                    {
                        warm_lease_to_turn_write_ms =
                            event["payload"]["metrics"]["lease_to_write_ms"].as_u64();
                    }
                    saw_text |= json_string(&event, &["payload", "live_text"])
                        .is_some_and(|text| text.contains("PRODUCTION_ADAPTER_CANARY_OK"));
                    saw_terminal |= event.get("kind").and_then(Value::as_str)
                        == Some("terminal_signal")
                        && json_string(&event, &["payload", "terminal_state"]).as_deref()
                            == Some("run_completed");
                }
                if saw_text && saw_terminal && warm_lease_to_turn_write_ms.is_some() {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(summary.pid.is_some());
        assert!(
            warm_lease_to_turn_write_ms.is_some_and(|elapsed| elapsed < 500),
            "warm lease did not write turn/start within 500ms: {warm_lease_to_turn_write_ms:?}"
        );
        assert!(saw_text, "installed Codex emitted no live assistant text");
        assert!(
            saw_terminal,
            "installed Codex turn did not settle successfully"
        );
    }

    async fn spawn_runtime_capture_server() -> (String, mpsc::UnboundedReceiver<Vec<Value>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut bytes = Vec::new();
                let body = loop {
                    let mut chunk = [0u8; 4096];
                    let read = stream.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break Vec::new();
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                    let Some(header_end) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&bytes[..header_end]);
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    if bytes.len() >= body_start + content_length {
                        break bytes[body_start..body_start + content_length].to_vec();
                    }
                };
                if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                    let events = value
                        .get("events")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let _ = tx.send(events);
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await
                    .unwrap();
            }
        });
        (format!("http://{address}"), rx)
    }

    #[test]
    fn finds_codex_rollout_by_provider_thread_id() {
        let temp = tempfile::tempdir().unwrap();
        let thread_id = "019f6b93-edf6-7bd0-a757-b5195a61abdd";
        let day = temp.path().join("2026/07/16");
        std::fs::create_dir_all(&day).unwrap();
        let rollout = day.join(format!("rollout-2026-07-16T11-38-04-{thread_id}.jsonl"));
        std::fs::write(&rollout, "{}\n").unwrap();

        assert_eq!(
            find_codex_rollout_path(temp.path(), thread_id),
            Some(rollout)
        );
    }

    #[test]
    fn codex_exec_process_gone_claim_is_closed_at_registry_and_outbox() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let run_id = "22222222-2222-4222-8222-222222222222";
        registry
            .claim(
                run_id,
                "11111111-1111-4111-8111-111111111111",
                "44444444-4444-4444-8444-444444444444",
                Some("55555555-5555-4555-8555-555555555555"),
                None,
                "codex",
            )
            .unwrap();
        registry
            .mark_spawned(
                run_id,
                Some(u32::MAX),
                Some(i32::MAX),
                Some("Mon Jan  1 00:00:00 2024".to_string()),
                "codex_exec",
                json!({"transport": "codex_app_server"}),
            )
            .unwrap();
        registry.record_prompt_accepted(run_id).unwrap();

        assert_eq!(
            reconcile_codex_exec_claims(
                &registry,
                &outbox,
                "cinder",
                crate::process_identity::try_collect_process_facts_by_pid(),
            )
            .unwrap(),
            1
        );
        let claim = registry.read(run_id).unwrap();
        assert_eq!(claim.state, "terminal");
        assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
        let event_path = fs::read_dir(&outbox)
            .unwrap()
            .flatten()
            .find(|entry| entry.path().extension().and_then(|value| value.to_str()) == Some("json"))
            .expect("recovered terminal must be durably queued")
            .path();
        let event: Value = serde_json::from_slice(&fs::read(event_path).unwrap()).unwrap();
        assert_eq!(event["kind"], "terminal_signal");
        assert_eq!(event["payload"]["terminal_state"], "run_cancelled");
        assert_eq!(event["payload"]["terminal_reason"], "machine_agent_restart");
    }

    #[tokio::test]
    async fn crash_cleanup_only_reaps_an_unclaimed_anonymous_spare() {
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let pool = root.path().join("workers");
        let dir = pool.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let (mut child, _) = spawn_fake_codex_process(root.path());
        let pid = child.id();
        let mut facts = crate::process_identity::try_collect_process_facts_by_pid().unwrap();
        facts.get_mut(&pid).unwrap().command = "codex app-server".into();
        record_idle_worker(&dir, pid).unwrap();
        let marker = dir.join("idle.json");
        let mut idle: IdleWorker = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        let none = HashSet::new();
        reap_abandoned_spares(&pool, &facts, &none).await;
        assert!(child.try_wait().unwrap().is_none(), "live parent");
        idle.owner = u32::MAX;
        let start = std::mem::take(&mut idle.start);
        fs::write(&marker, serde_json::to_vec(&idle).unwrap()).unwrap();
        reap_abandoned_spares(&pool, &facts, &none).await;
        assert!(child.try_wait().unwrap().is_none(), "unverified start");
        idle.start = start;
        fs::write(&marker, serde_json::to_vec(&idle).unwrap()).unwrap();
        reap_abandoned_spares(&pool, &facts, &HashSet::from([pid])).await;
        assert!(child.try_wait().unwrap().is_none(), "claimed worker");
        let leased = root.path().join("session");
        fs::rename(&dir, &leased).unwrap();
        reap_abandoned_spares(&pool, &facts, &none).await;
        assert!(child.try_wait().unwrap().is_none(), "leased worker");
        fs::rename(&leased, &dir).unwrap();
        reap_abandoned_spares(&pool, &facts, &none).await;
        let gone = child.try_wait().unwrap().is_some();
        if !gone {
            child.kill().unwrap();
        }
        child.wait().unwrap();
        assert!(gone, "anonymous spare survived parent loss");
    }

    fn spawn_fake_codex_process(temp: &Path) -> (std::process::Child, String) {
        let fake_codex = temp.join("codex");
        std::os::unix::fs::symlink("/bin/sleep", &fake_codex).unwrap();
        let mut command = std::process::Command::new(&fake_codex);
        command.arg("60");
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let start = (0..20)
            .find_map(|_| {
                let start = crate::turn_claims::process_start_time_for_pid(Some(child.id()));
                if start.is_none() {
                    thread::sleep(Duration::from_millis(10));
                }
                start
            })
            .expect("fake Codex process must expose a start time");
        (child, start)
    }

    fn seed_codex_claim(
        registry: &crate::turn_claims::TurnClaimRegistry,
        run_id: &str,
        pid: Option<u32>,
        process_start_time: Option<String>,
    ) {
        registry
            .claim(
                run_id,
                "11111111-1111-4111-8111-111111111111",
                "44444444-4444-4444-8444-444444444444",
                Some("55555555-5555-4555-8555-555555555555"),
                None,
                "codex",
            )
            .unwrap();
        registry
            .mark_spawned(
                run_id,
                pid,
                pid.and_then(|value| i32::try_from(value).ok()),
                process_start_time,
                CODEX_EXEC_ADAPTER,
                json!({"transport": CODEX_EXEC_RUNTIME_SOURCE}),
            )
            .unwrap();
        registry.record_prompt_accepted(run_id).unwrap();
    }

    #[tokio::test]
    async fn recovery_settles_unadoptable_live_worker_from_prompt_fence() {
        let _guard = crate::console_adapter::agent_state_guard();
        for (fence, expected_reason) in [
            (
                crate::turn_claims::PromptFence::Unsent,
                "provider_launch_failed",
            ),
            (
                crate::turn_claims::PromptFence::WriteIntended,
                "delivery_unknown",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
            let outbox = temp.path().join("outbox");
            let (mut child, start) = spawn_fake_codex_process(temp.path());
            let pid = child.id();
            let pgid = i32::try_from(pid).unwrap();
            let run_id = uuid::Uuid::new_v4().to_string();
            let launch_id = uuid::Uuid::new_v4().to_string();
            registry
                .claim(
                    &run_id,
                    "11111111-1111-4111-8111-111111111111",
                    "44444444-4444-4444-8444-444444444444",
                    Some("55555555-5555-4555-8555-555555555555"),
                    None,
                    "codex",
                )
                .unwrap();
            let run_dir = temp.path().join("run");
            fs::create_dir_all(&run_dir).unwrap();
            let stdout_path = run_dir.join("stdout.log");
            let stderr_path = run_dir.join("stderr.log");
            let fifo_path = run_dir.join(crate::console_rpc::RPC_STDIN);
            fs::write(&stdout_path, b"").unwrap();
            fs::write(&stderr_path, b"").unwrap();
            crate::console_rpc::create_fifo(&fifo_path).unwrap();
            registry
                .mark_spawned_invocation(
                    &run_id,
                    pid,
                    pgid,
                    Some(start),
                    CODEX_EXEC_ADAPTER,
                    &launch_id,
                    None,
                    &stdout_path.to_string_lossy(),
                    &stderr_path.to_string_lossy(),
                    json!({
                        "argv": ["codex"],
                        "thread_path": null,
                        "rpc_stdin": fifo_path.display().to_string(),
                        "cwd": temp.path().display().to_string(),
                    }),
                )
                .unwrap();
            registry
                .record_invocation_turn(&run_id, "user", false)
                .unwrap();
            if fence == crate::turn_claims::PromptFence::WriteIntended {
                registry.record_prompt_write_intended(&run_id).unwrap();
            }

            // Reap the fake child in the background so it does not linger as a
            // zombie after recovery sends SIGTERM to its process group.
            let reaper = tokio::task::spawn_blocking(move || child.wait());
            let facts = crate::process_identity::try_collect_process_facts_by_pid().unwrap();
            assert_eq!(
                recover_live_codex_exec_claims(
                    &registry,
                    &outbox,
                    "cinder",
                    &facts,
                    None,
                    "http://127.0.0.1:1",
                    "token",
                )
                .await
                .unwrap(),
                1
            );
            let _ = reaper.await;
            let settled = registry.read(&run_id).unwrap();
            assert_eq!(settled.state, "terminal");
            let term = settled
                .terminal_event
                .as_ref()
                .expect("expected terminal_event");
            assert_eq!(term["payload"]["terminal_state"], "run_failed");
            assert_eq!(term["payload"]["terminal_reason"], expected_reason);
            assert!(term["payload"].get("prompt_delivered").is_none());
        }
    }

    #[tokio::test]
    async fn recovery_skips_in_process_starting_codex_worker() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let (mut child, start) = spawn_fake_codex_process(temp.path());
        let pid = child.id();
        let pgid = i32::try_from(pid).unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let launch_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(
                &run_id,
                "11111111-1111-4111-8111-111111111111",
                "44444444-4444-4444-8444-444444444444",
                Some("55555555-5555-4555-8555-555555555555"),
                None,
                "codex",
            )
            .unwrap();
        let run_dir = temp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let stdout_path = run_dir.join("stdout.log");
        let stderr_path = run_dir.join("stderr.log");
        let fifo_path = run_dir.join(crate::console_rpc::RPC_STDIN);
        fs::write(&stdout_path, b"").unwrap();
        fs::write(&stderr_path, b"").unwrap();
        crate::console_rpc::create_fifo(&fifo_path).unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                pgid,
                Some(start),
                CODEX_EXEC_ADAPTER,
                &launch_id,
                None,
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                json!({
                    "argv": ["codex"],
                    "thread_path": null,
                    "rpc_stdin": fifo_path.display().to_string(),
                    "cwd": temp.path().display().to_string(),
                }),
            )
            .unwrap();
        let _starting = ConsoleStartingGuard::new(&run_id);
        let facts = crate::process_identity::try_collect_process_facts_by_pid().unwrap();
        assert_eq!(
            recover_live_codex_exec_claims(
                &registry,
                &outbox,
                "cinder",
                &facts,
                None,
                "http://127.0.0.1:1",
                "token",
            )
            .await
            .unwrap(),
            0
        );
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(registry.read(&run_id).unwrap().state, "spawned");
        child.kill().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn reconcile_does_not_attach_live_codex_exec_workers() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let (mut child, start) = spawn_fake_codex_process(temp.path());
        seed_codex_claim(
            &registry,
            "22222222-2222-4222-8222-222222222222",
            Some(child.id()),
            Some(start),
        );

        assert_eq!(
            reconcile_codex_exec_claims(
                &registry,
                &outbox,
                "cinder",
                crate::process_identity::try_collect_process_facts_by_pid(),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            registry
                .read("22222222-2222-4222-8222-222222222222")
                .unwrap()
                .state,
            "spawned"
        );
        assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn console_restart_contract() {
        run_codex_restart_scenario(false).await;
    }

    #[tokio::test]
    async fn recovered_worker_exit_ends_the_turn_without_a_completion_frame() {
        run_codex_restart_scenario(true).await;
    }

    #[test]
    fn rebooted_codex_exec_claim_is_process_gone_even_if_pid_is_alive() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let claims_dir = temp.path().join("claims");
        let registry = crate::turn_claims::TurnClaimRegistry::new(claims_dir.clone());
        let outbox = temp.path().join("outbox");
        let (mut child, start) = spawn_fake_codex_process(temp.path());
        let run_id = "22222222-2222-4222-8222-222222222222";
        seed_codex_claim(&registry, run_id, Some(child.id()), Some(start));

        let path = claims_dir.join(format!("{run_id}.json"));
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["boot_id"] = json!("different-boot");
        fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        assert_eq!(
            reconcile_codex_exec_claims(
                &registry,
                &outbox,
                "cinder",
                crate::process_identity::try_collect_process_facts_by_pid(),
            )
            .unwrap(),
            1
        );
        assert_eq!(registry.read(run_id).unwrap().state, "terminal");
        assert_eq!(
            registry.read(run_id).unwrap().result.unwrap()["terminal_state"],
            "run_cancelled"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn recycled_codex_exec_pid_is_process_gone_when_start_time_changes() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let (child, _actual_start) = spawn_fake_codex_process(temp.path());
        // Killed on every exit, a failed assert included, so a failure is not also a leak.
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = KillOnDrop(child);
        let pid = child.0.id();
        seed_codex_claim(
            &registry,
            "22222222-2222-4222-8222-222222222222",
            Some(pid),
            Some("Mon Jan  1 00:00:00 2024".to_string()),
        );
        // Only this test's own process: the whole table also holds every other
        // test's short-lived children, which come and go while it is read.
        let facts = crate::process_identity::try_collect_process_facts_for_pids(&[pid])
            .expect("the fake Codex process is readable");
        assert!(
            facts.contains_key(&pid),
            "fake Codex process missing from {facts:?}"
        );

        assert_eq!(
            reconcile_codex_exec_claims(&registry, &outbox, "cinder", Some(facts)).unwrap(),
            1
        );
        assert_eq!(
            registry
                .read("22222222-2222-4222-8222-222222222222")
                .unwrap()
                .result
                .unwrap()["terminal_state"],
            "run_cancelled"
        );
    }

    /// A terminal is an actuator: settling a console turn dispatches the next
    /// queued one. So an inventory we could not read must never read as "gone",
    /// or one failed `ps` at daemon start runs turn N+1 against a turn N that
    /// never stopped.
    #[test]
    fn unreadable_process_inventory_never_terminalizes_a_claim() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let run_id = "88888888-8888-4888-8888-888888888888";
        registry
            .claim(
                run_id,
                "11111111-1111-4111-8111-111111111111",
                "44444444-4444-4444-8444-444444444444",
                Some("55555555-5555-4555-8555-555555555555"),
                None,
                "codex",
            )
            .unwrap();
        registry
            .mark_spawned(
                run_id,
                Some(u32::MAX),
                Some(i32::MAX),
                Some("Mon Jan  1 00:00:00 2024".to_string()),
                "codex_exec",
                json!({"transport": "codex_app_server"}),
            )
            .unwrap();
        registry.record_prompt_accepted(run_id).unwrap();

        // `None` is what `try_collect_process_facts_by_pid` returns when `ps`
        // fails to run or returns an incoherent scan -- not when the machine
        // genuinely has no such process.
        assert_eq!(
            reconcile_codex_exec_claims(&registry, &outbox, "cinder", None).unwrap(),
            0,
            "an unreadable inventory must recover nothing"
        );

        let claims = registry.list_nonterminal().unwrap();
        assert!(
            claims.iter().any(|claim| claim.run_id == run_id),
            "the claim must survive for a later scan"
        );
        assert!(
            crate::outbox::collect_runtime_event_outbox(&outbox).is_empty(),
            "no terminal may be published from an unreadable inventory"
        );
    }

    #[test]
    fn codex_exec_claim_without_start_identity_is_left_ambiguous() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let (mut child, _start) = spawn_fake_codex_process(temp.path());
        seed_codex_claim(
            &registry,
            "22222222-2222-4222-8222-222222222222",
            Some(child.id()),
            None,
        );

        assert_eq!(
            reconcile_codex_exec_claims(
                &registry,
                &outbox,
                "cinder",
                crate::process_identity::try_collect_process_facts_by_pid(),
            )
            .unwrap(),
            0
        );
        assert_eq!(
            registry
                .read("22222222-2222-4222-8222-222222222222")
                .unwrap()
                .state,
            "spawned"
        );
        assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }
    #[test]
    fn terminal_handoff_failure_keeps_status_and_pending_invocation_until_durable() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let run_id = uuid::Uuid::new_v4().to_string();
        let invocation_id = uuid::Uuid::new_v4().to_string();
        let successor_run_id = uuid::Uuid::new_v4().to_string();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let agent_dir = crate::config::get_agent_dir().unwrap();
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                std::fs::create_dir_all(outbox.parent().unwrap()).unwrap();
                std::fs::write(&outbox, b"outbox path is a file").unwrap();
                let registry = crate::turn_claims::default_registry().unwrap();
                registry
                    .claim(&run_id, &session_id, &thread_id, None, None, "codex")
                    .unwrap();
                let mut sink = runtime_sink(None);
                sink.session_id = session_id.clone();
                sink.run_id = run_id.clone();
                sink.thread_id = Some(thread_id);

                sink.post_phase("thinking", None).await;
                sink.post_terminal(
                    "run_completed",
                    Some(0),
                    None,
                    &invocation_id,
                    InvocationState::Parked,
                    2,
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
                sink.post_terminal(
                    "run_completed",
                    Some(0),
                    None,
                    &invocation_id,
                    InvocationState::Parked,
                    2,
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
                    "codex",
                    CODEX_EXEC_RUNTIME_SOURCE,
                    &session_id,
                    &successor_run_id,
                    &Utc::now().to_rfc3339(),
                    "thinking",
                    None,
                    json!({}),
                );
                crate::status_slot::retire_console_run(
                    "codex",
                    CODEX_EXEC_RUNTIME_SOURCE,
                    &session_id,
                    &run_id,
                );
                assert!(crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id && slot.run_id == successor_run_id));
            });
        });
    }
    #[test]
    fn completed_parked_response_closes_on_restart_without_replacing_its_outcome() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let outbox = temp.path().join("outbox");
        let run_id = uuid::Uuid::new_v4().to_string();
        seed_codex_claim(&registry, &run_id, Some(u32::MAX), Some("old-birth".into()));
        registry
            .record_invocation_state(&run_id, "parked", 2)
            .unwrap();
        let original = json!({
            "runtime_key": "codex:11111111-1111-4111-8111-111111111111",
            "session_id": "11111111-1111-4111-8111-111111111111",
            "run_id": run_id,
            "thread_id": "44444444-4444-4444-8444-444444444444",
            "provider": "codex",
            "device_id": "cinder",
            "source": CODEX_EXEC_RUNTIME_SOURCE,
            "kind": "terminal_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("codex-exec:response:{run_id}:terminal"),
            "payload": {
                "terminal_state": "run_completed",
                "invocation": {"id": "invocation", "state": "parked", "pending_count": 2}
            }
        });
        assert!(
            crate::outbox::retain_and_enqueue_terminal_event(
                &registry,
                &outbox,
                &run_id,
                "run_completed",
                None,
                original.clone(),
            )
            .unwrap()
            .1
        );
        let completed = registry.read(&run_id).unwrap();
        let blocked = temp.path().join("blocked-outbox");
        fs::write(&blocked, b"not a directory").unwrap();
        assert!(!settle_codex_restart_claim(
            &registry,
            &blocked,
            "cinder",
            &completed,
            "Machine Agent restarted",
            false,
        ));
        assert_eq!(
            registry.read(&run_id).unwrap().invocation_state.as_deref(),
            Some("parked")
        );
        fs::remove_file(&blocked).unwrap();
        assert!(settle_codex_restart_claim(
            &registry,
            &blocked,
            "cinder",
            &completed,
            "Machine Agent restarted",
            false,
        ));
        let reloaded = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"))
            .read(&run_id)
            .unwrap();
        assert_eq!(
            reloaded.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(reloaded.terminal_event.as_ref(), Some(&original));
        assert_eq!(reloaded.invocation_state.as_deref(), Some("closed"));
        assert_eq!(reloaded.pending_count, 2);
        let events = fs::read_dir(&blocked)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("json")
            })
            .map(|entry| serde_json::from_slice::<Value>(&fs::read(entry.path()).unwrap()).unwrap())
            .collect::<Vec<_>>();
        let closing = events
            .iter()
            .find(|event| event["kind"] == "invocation_closed")
            .expect("restart closure must be durably queued");
        assert!(events.iter().any(|event| {
            event["kind"] == "delegation_signal" && event["payload"]["delegation"]["count"] == 0
        }));
        assert_eq!(closing["payload"]["reason"], "machine_agent_restart");
        assert!(closing["payload"].get("terminal_state").is_none());
        assert_ne!(closing["dedupe_key"], original["dedupe_key"]);
        assert!(codex_recovery_claims(&registry).unwrap().is_empty());
    }
    #[test]
    fn one_unwritable_restart_claim_does_not_abort_later_settlement() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let claims_dir = temp.path().join("claims");
        let registry = crate::turn_claims::TurnClaimRegistry::new(claims_dir.clone());
        let good = uuid::Uuid::new_v4().to_string();
        let bad = uuid::Uuid::new_v4().to_string();
        for run_id in [&good, &bad] {
            seed_codex_claim(&registry, run_id, Some(u32::MAX), Some("old-birth".into()));
            registry
                .record_invocation_state(run_id, "parked", 2)
                .unwrap();
            registry
                .mark_terminal(run_id, "run_completed", None)
                .unwrap();
        }
        let lock_path = claims_dir.join(format!(".{bad}.lock"));
        fs::remove_file(&lock_path).unwrap();
        fs::create_dir(&lock_path).unwrap();
        let settled = reconcile_codex_exec_claims(
            &registry,
            &temp.path().join("outbox"),
            "cinder",
            Some(std::collections::HashMap::new()),
        )
        .unwrap();
        assert_eq!(settled, 1);
        assert_eq!(
            registry.read(&bad).unwrap().invocation_state.as_deref(),
            Some("parked")
        );
        assert_eq!(
            registry.read(&good).unwrap().invocation_state.as_deref(),
            Some("closed")
        );
    }
    #[test]
    fn late_terminal_stays_in_the_original_turn_outbox() {
        let _guard = crate::console_adapter::agent_state_guard();
        let original = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut sink = temp_env::with_var("LONGHOUSE_HOME", Some(original.path()), || {
            runtime_sink(None)
        });
        sink.run_id = uuid::Uuid::new_v4().to_string();
        temp_env::with_var("LONGHOUSE_HOME", Some(other.path()), || {
            runtime.block_on(sink.post_terminal(
                "run_failed",
                None,
                None,
                "invocation",
                InvocationState::Closed,
                0,
            ));
            assert!(!crate::config::get_agent_runtime_events_outbox_dir()
                .unwrap()
                .exists());
        });
        assert_eq!(fs::read_dir(&sink.outbox_dir).unwrap().count(), 1);
    }

    #[test]
    fn missing_terminal_claim_preserves_the_outcome_in_the_independent_outbox() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let mut sink = runtime_sink(None);
                sink.session_id = uuid::Uuid::new_v4().to_string();
                sink.run_id = uuid::Uuid::new_v4().to_string();
                sink.post_phase("thinking", None).await;
                sink.post_terminal(
                    "run_completed",
                    Some(0),
                    None,
                    "invocation",
                    InvocationState::Parked,
                    2,
                )
                .await;
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                let terminal = fs::read_dir(&outbox)
                    .unwrap()
                    .flatten()
                    .filter_map(|entry| fs::read(entry.path()).ok())
                    .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .find(|event| {
                        event["kind"] == "terminal_signal" && event["run_id"] == sink.run_id
                    })
                    .unwrap();
                assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
                assert_eq!(terminal["payload"]["invocation"]["state"], "parked");
                assert_eq!(terminal["payload"]["invocation"]["pending_count"], 2);
                assert!(
                    crate::status_slot::read_all(&crate::status_slot::status_slot_dir(
                        &crate::config::get_agent_dir().unwrap()
                    ),)
                    .iter()
                    .all(|slot| slot.run_id != sink.run_id)
                );
            });
        });
    }

    #[test]
    fn surviving_codex_worker_remains_eligible_for_restart_recovery() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            let registry = crate::turn_claims::default_registry().unwrap();
            let run_id = uuid::Uuid::new_v4().to_string();
            let launch_id = uuid::Uuid::new_v4().to_string();
            seed_codex_claim(&registry, &run_id, Some(424242), Some("known-birth".into()));
            registry
                .mark_spawned_invocation(
                    &run_id,
                    424242,
                    424242,
                    Some("known-birth".into()),
                    CODEX_EXEC_ADAPTER,
                    &launch_id,
                    None,
                    "",
                    "",
                    json!({}),
                )
                .unwrap();
            registry
                .record_invocation_state(&run_id, "closed", 2)
                .unwrap();
            registry
                .mark_terminal(&run_id, "run_completed", None)
                .unwrap();
            retain_surviving_codex_invocation(&launch_id);
            let survivor = registry.read(&run_id).unwrap();
            assert_eq!(survivor.invocation_state.as_deref(), Some("parked"));
            assert_eq!(
                survivor.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            assert!(codex_recovery_claims(&registry)
                .unwrap()
                .iter()
                .any(|claim| claim.run_id == run_id));
        });
    }
    #[test]
    fn conflicting_terminal_fallback_delivers_only_the_retained_response_and_acknowledges_it() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let registry = crate::turn_claims::default_registry().unwrap();
                let mut sink = runtime_sink(None);
                sink.session_id = uuid::Uuid::new_v4().to_string();
                sink.run_id = uuid::Uuid::new_v4().to_string();
                registry.claim(
                    &sink.run_id, &sink.session_id, &uuid::Uuid::new_v4().to_string(),
                    None, None, "codex",
                ).unwrap();
                let original = json!({
                    "runtime_key": format!("codex:{}", sink.session_id),
                    "session_id": sink.session_id,
                    "run_id": sink.run_id,
                    "provider": "codex",
                    "device_id": "cinder",
                    "source": CODEX_EXEC_RUNTIME_SOURCE,
                    "kind": "terminal_signal",
                    "occurred_at": Utc::now().to_rfc3339(),
                    "dedupe_key": format!("codex-exec:{}:{}:terminal", sink.session_id, sink.run_id),
                    "payload": {"terminal_state": "run_completed"}
                });
                registry.mark_terminal_with_event(
                    &sink.run_id, "run_completed", None, original.clone(),
                ).unwrap();
                sink.post_phase("thinking", None).await;
                sink.post_terminal(
                    "run_cancelled", None, None, "invocation",
                    InvocationState::Closed, 0,
                ).await;
                let saved = registry.read(&sink.run_id).unwrap();
                assert_eq!(saved.result.as_ref().unwrap()["terminal_state"], "run_completed");
                assert!(saved.terminal_event_handed_off);
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                let outcomes = fs::read_dir(&outbox).unwrap().flatten()
                    .filter_map(|entry| fs::read(entry.path()).ok())
                    .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .filter(|event| event["kind"] == "terminal_signal")
                    .collect::<Vec<_>>();
                assert_eq!(outcomes, vec![original]);
                assert!(crate::status_slot::read_all(
                    &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
                ).iter().all(|slot| slot.run_id != sink.run_id));
            });
        });
    }

    const GOLDEN_CONSOLE_FAKE: &str = r#"
REQUESTS = [
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/permissions/requestApproval",
    "item/tool/requestUserInput",
    "mcpServer/elicitation/request",
    "applyPatchApproval",
    "execCommandApproval",
]
PARAMS = {"threadId": "thr-golden", "questions": [{"id": "color", "options": [{"label": "blue"}]}], "permissions": {"network": {"hosts": ["example.com"]}}}
if "turns" not in globals():
    turns = 0
if method == "initialize":
    emit({"id": 900, "method": "item/commandExecution/requestApproval", "params": PARAMS})
    emit({"method": "golden/beforeInitialized", "params": {}})
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
elif method is None:
    pass
elif method in ("golden/serverRequests", "golden/quiet"):
    for index, name in enumerate(REQUESTS):
        emit({"id": "srv-" + str(index), "method": name, "params": PARAMS})
    emit({"method": "thread/status/changed", "params": {"threadId": "thr-golden"}})
    emit({"id": 4242, "result": {"stray": True}})
    emit({"id": msg["id"], "result": {"ok": method}})
elif method == "golden/error":
    emit({"id": msg["id"], "error": {"code": -32000, "message": "nope"}})
elif method == "golden/noResult":
    emit({"id": msg["id"]})
elif method == "golden/unsupported":
    emit({"id": "srv-bad", "method": "bogus/request", "params": {}})
    emit({"id": msg["id"], "result": None})
elif method == "golden/badJson":
    sys.stdout.write("{not json\n")
    sys.stdout.flush()
    emit({"id":msg["id"], "result":{"ok":"recovered"}})
elif method == "config/read":
    emit({"id": msg["id"], "result": {"config": {"developer_instructions": "Prefer Bun."}, "origins": {}}})
elif method == "thread/start":
    emit({"method": "thread/started", "params": {"thread": {"id": "thr-golden"}}})
    emit({"id": msg["id"], "result": {"thread": {"id": "thr-golden", "path": "/tmp/golden-rollout.jsonl"}}})
elif method == "turn/start":
    turns += 1
    turn_id = "turn-" + str(turns)
    emit({"id": msg["id"], "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
    emit({"method": "turn/started", "params": {"turn": {"id": turn_id, "status": "inProgress"}}})
elif method == "turn/steer":
    emit({"id": msg["id"], "result": {}})
    emit({"id": "srv-turn", "method": "item/tool/requestUserInput", "params": PARAMS})
    emit({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "steered"}})
    emit({"method": "turn/completed", "params": {"turn": {"id": "turn-" + str(turns), "status": "completed"}}})
elif method == "turn/interrupt":
    emit({"id": msg["id"], "result": {}})
    emit({"id": "srv-turn", "method": "item/permissions/requestApproval", "params": PARAMS})
    emit({"method": "turn/completed", "params": {"turn": {"id": "turn-" + str(turns), "status": "interrupted"}}})
elif method == "golden/bye":
    emit({"id": msg["id"], "result": {}})
    sys.exit(0)
"#;

    #[tokio::test]
    async fn codex_rpc_golden_console_worker() {
        use crate::codex_rpc_golden::{
            assert_golden, outcome, recorded_lines, write_recording_fake,
        };
        let temp = tempfile::tempdir().unwrap();
        let scratch = [temp.path()];
        let (bin, raw_log) = write_recording_fake(temp.path(), GOLDEN_CONSOLE_FAKE);
        let mut worker = spawn_initialized_codex_worker(
            &bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path().join("lh"));
        let sink = runtime_sink(None);
        let claim_registry = crate::turn_claims::default_registry().unwrap();
        claim_registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                sink.thread_id
                    .as_deref()
                    .unwrap_or("33333333-3333-4333-8333-333333333333"),
                sink.turn_id.as_deref(),
                sink.client_request_id.as_deref(),
                "codex",
            )
            .unwrap();
        let mut projection = AppServerProjection::default();
        let mut steps = Vec::new();

        let result = worker
            .rpc
            .request(
                "golden/serverRequests",
                json!({"a": 1}),
                &sink,
                &mut projection,
            )
            .await;
        steps.push(json!({"step": "request", "outcome": outcome(&result, &scratch), "seq": worker.rpc.seq}));
        let result = worker
            .rpc
            .request("golden/quiet", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "request_quiet", "outcome": outcome(&result, &scratch), "seq": worker.rpc.seq}));
        let result = worker
            .rpc
            .request("golden/error", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "request error", "outcome": outcome(&result, &scratch)}));
        let result = worker
            .rpc
            .request("golden/error", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "request_quiet error", "outcome": outcome(&result, &scratch)}));
        let result = worker
            .rpc
            .request("golden/noResult", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "request no result", "outcome": outcome(&result, &scratch)}));
        let result = worker
            .rpc
            .request("golden/unsupported", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "request unsupported", "outcome": outcome(&result, &scratch)}));
        let result = worker
            .rpc
            .notify("golden/notify", json!({"n": 1}))
            .await
            .map(|()| Value::Null);
        steps.push(json!({"step": "notify", "outcome": outcome(&result, &scratch)}));

        let mut thread_config = config();
        thread_config.cwd = temp.path().to_path_buf();
        thread_config.approval_policy = Some("never".to_string());
        thread_config.sandbox = Some("read-only".to_string());
        let result =
            start_app_server_thread(&mut worker.rpc, &sink, &mut projection, &thread_config)
                .await
                .map(|(thread, path, _, _)| json!({"thread": thread, "path": path}));
        steps.push(json!({"step": "thread/start", "outcome": outcome(&result, &scratch)}));

        for control in ["steer", "interrupt"] {
            let run_id = sink.run_id.clone();
            let starting = ConsoleStartingGuard::new(&run_id);
            let controller = tokio::spawn(async move {
                if control == "steer" {
                    steer_codex_console_turn(&run_id, "steer text", &[]).await
                } else {
                    interrupt_codex_console_turn(&run_id).await
                }
            });
            let result = run_app_server_turn(
                &mut worker.rpc,
                "thr-golden",
                None,
                &sink,
                &format!("prompt for {control}"),
                &[],
                Some("gpt-golden"),
                None,
                &mut projection,
                false,
                std::time::Instant::now(),
                None,
                Some(starting),
                None,
                None,
            )
            .await
            .map(|_| Value::Null);
            let control_result = controller
                .await
                .unwrap()
                .map(|()| Value::Null)
                .map_err(|error| anyhow::anyhow!(error));
            steps.push(json!({
                "step": format!("turn with {control}"),
                "outcome": outcome(&result, &scratch),
                "control": outcome(&control_result, &scratch),
            }));
        }

        let result = worker
            .rpc
            .request("golden/badJson", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "bad json", "outcome": outcome(&result, &scratch)}));
        let result = worker
            .rpc
            .request("golden/bye", json!({}), &sink, &mut projection)
            .await;
        steps.push(json!({"step": "bye", "outcome": outcome(&result, &scratch)}));
        let _ = tokio::time::timeout(Duration::from_secs(5), worker.child.wait()).await;
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        match prev_home {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }

        assert_golden(
            "console_worker",
            &json!({"steps": steps, "wire": recorded_lines(&raw_log, &scratch)}),
        );
    }

    const SLASH_CONSOLE_FAKE: &str = r#"
if "turns" not in globals():
    turns = 0
if method == "initialize":
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
elif method == "thread/name/set":
    emit({"id": msg["id"], "result": {}})
elif method == "thread/compact/start":
    emit({"id": msg["id"], "result": {}})
    emit({"method": "turn/started", "params": {"turn": {"id": "turn-compact", "status": "inProgress"}}})
    emit({"method": "turn/completed", "params": {"turn": {"id": "turn-compact", "status": "completed"}}})
elif method == "turn/start":
    turns += 1
    turn_id = "turn-" + str(turns)
    emit({"id": msg["id"], "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
    emit({"method": "turn/completed", "params": {"turn": {"id": turn_id, "status": "completed"}}})
"#;

    #[tokio::test]
    async fn a_console_slash_command_runs_its_app_server_request_and_a_literal_is_a_message() {
        use crate::codex_rpc_golden::write_recording_fake;
        let temp = tempfile::tempdir().unwrap();
        let (bin, raw_log) = write_recording_fake(temp.path(), SLASH_CONSOLE_FAKE);
        let mut worker = spawn_initialized_codex_worker(
            &bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        // A run id of its own: the steer registry is keyed by run id, and the
        // golden worker test steers the shared fixture's.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path().join("lh"));
        let mut sink = runtime_sink(None);
        sink.run_id = uuid::Uuid::new_v4().to_string();
        let claim_registry = crate::turn_claims::default_registry().unwrap();
        claim_registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                sink.thread_id
                    .as_deref()
                    .unwrap_or("33333333-3333-4333-8333-333333333333"),
                sink.turn_id.as_deref(),
                sink.client_request_id.as_deref(),
                "codex",
            )
            .unwrap();
        let mut projection = AppServerProjection::default();
        // The fake logs each line as it reads it, and the handshake's last line
        // (the `initialized` notification) has no reply, so the worker is ready
        // before the fake has necessarily logged it. Counting a baseline then
        // sometimes left `initialized` in the first turn's lines. Leave the
        // handshake out instead: by the time a turn's reply arrives, the fake has
        // read every line written before that turn's request.
        let sent = |since: usize| -> Vec<Value> {
            std::fs::read_to_string(&raw_log)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|line| {
                    !matches!(line["method"].as_str(), Some("initialize" | "initialized"))
                })
                .skip(since)
                .collect()
        };
        let mut seen = 0;
        for (prompt, method) in [
            ("/rename Proof run", "thread/name/set"),
            ("/compact", "thread/compact/start"),
            ("//rename is a word", "turn/start"),
        ] {
            run_app_server_turn(
                &mut worker.rpc,
                "thr-1",
                None,
                &sink,
                prompt,
                &[],
                None,
                None,
                &mut projection,
                false,
                std::time::Instant::now(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_or_else(|error| panic!("{prompt}: {error:#}"));
            let lines = sent(seen);
            seen += lines.len();
            let methods: Vec<&str> = lines.iter().filter_map(|l| l["method"].as_str()).collect();
            assert_eq!(methods, vec![method], "{prompt}");
            if method == "turn/start" {
                assert_eq!(lines[0]["params"]["input"][0]["text"], "/rename is a word");
            } else {
                assert_eq!(lines[0]["params"]["threadId"], "thr-1");
            }
        }
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        match prev_home {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }

    #[tokio::test]
    async fn codex_thread_start_captures_initial_default_model_and_effort() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let fake_bin = temp.path().join("fake-codex-defaults");
        std::fs::write(
            &fake_bin,
            r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    rid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif method == "config/read":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"config": {}, "origins": {}}}), flush=True)
    elif method == "thread/start":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "thread": {"id": "thr-def-1"},
                "model": "gpt-5.4",
                "reasoningEffort": "low",
            }
        }), flush=True)
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = config();
        cfg.cwd = temp.path().to_path_buf();
        cfg.codex_bin = fake_bin.to_string_lossy().to_string();
        let mut worker = spawn_initialized_codex_worker(
            &cfg.codex_bin,
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        let mut sink = runtime_sink(None);
        sink.run_id = uuid::Uuid::new_v4().to_string();
        let mut projection = AppServerProjection::default();
        let (tid, _, model, effort) =
            start_app_server_thread(&mut worker.rpc, &sink, &mut projection, &cfg)
                .await
                .unwrap();
        assert_eq!(tid, "thr-def-1");
        assert_eq!(model.as_deref(), Some("gpt-5.4"));
        assert_eq!(effort.as_deref(), Some("low"));
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
    }

    #[test]
    fn codex_reset_to_default_resolves_configured_default_and_refuses_when_unknown() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&codex_home).unwrap();

        // Without config.toml and with no initial_default_effort, resetting an
        // explicit effort override back to Default fails cleanly (so the parked
        // Start handler rejects without killing background work).
        temp_env::with_var("CODEX_HOME", Some(&codex_home), || {
            let applied = crate::console_rpc::AppliedSettings {
                model: crate::console_rpc::AppliedSetting::Known(Some("gpt-5.4-mini".to_string())),
                effort: crate::console_rpc::AppliedSetting::Known(Some("high".to_string())),
                initial_default_model: Some("gpt-5.4".to_string()),
                initial_default_effort: None,
                active_model: Some("gpt-5.4-mini".to_string()),
                active_effort: Some("high".to_string()),
            };
            let err = resolve_codex_turn_settings(&applied, None, None).unwrap_err();
            assert!(format!("{err:#}").contains("reasoning effort"), "{err:#}");

            // With an initial default effort, resetting passes both defaults explicitly.
            let mut with_defaults = applied.clone();
            with_defaults.initial_default_effort = Some("low".to_string());
            let (m, e) = resolve_codex_turn_settings(&with_defaults, None, None).unwrap();
            assert_eq!(m.as_deref(), Some("gpt-5.4"));
            assert_eq!(e.as_deref(), Some("low"));

            // With config.toml defaults, even an Unknown (cold-resume) state passes them.
            std::fs::write(
                codex_home.join("config.toml"),
                "model = \"gpt-5.4\"\nmodel_reasoning_effort = \"medium\"\n",
            )
            .unwrap();
            let resumed = crate::console_rpc::AppliedSettings::default();
            let (rm, re) = resolve_codex_turn_settings(&resumed, None, None).unwrap();
            assert_eq!(rm.as_deref(), Some("gpt-5.4"));
            assert_eq!(re.as_deref(), Some("medium"));
        });
    }

    #[tokio::test]
    async fn parked_codex_refuses_unknown_default_reset_without_killing_worker_and_accepts_followup(
    ) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let empty_codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&empty_codex_home).unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        unsafe {
            std::env::set_var("CODEX_HOME", &empty_codex_home);
        }

        let (fake, log) = fake_app_server_for_scenario(temp.path(), "UserSend");
        let (url, mut received) = spawn_runtime_capture_server().await;

        let mut turn1 = scenario_run_config(temp.path(), &url, &fake, "turn one");
        turn1.model = Some("gpt-5.4-mini".to_string());
        turn1.effort = Some("high".to_string());
        let session_id = turn1.session_id.clone();
        let thread_id = turn1.thread_id.clone();
        claim_codex_test_run(&turn1);
        let run1 = start_codex_exec_once(turn1).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run1.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let first_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&run1.run_id)
            .unwrap();
        assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));

        // Turn 2 asks to reset to Default (None/None), which cannot be honored
        // because neither thread/start nor CODEX_HOME provided defaults.
        let mut turn2 = scenario_run_config(temp.path(), &url, &fake, "turn two reset");
        turn2.session_id = session_id.clone();
        turn2.thread_id = thread_id.clone();
        turn2.resume_thread_id = Some("provider-thread".to_string());
        turn2.model = None;
        turn2.effort = None;
        claim_codex_test_run(&turn2);
        let err = start_codex_exec_once(turn2).await.unwrap_err();
        assert!(format!("{err:#}").contains("default model"), "{err:#}");

        // The parked worker must still be live and parked, and must accept a
        // subsequent turn with explicit settings on the same PID.
        let live_invocation = crate::console_lifecycle::lookup("codex", "provider-thread")
            .expect("parked Codex worker should stay registered after reset refusal");
        assert_eq!(live_invocation.state(), InvocationState::Parked);

        let mut turn3 = scenario_run_config(temp.path(), &url, &fake, "turn three explicit");
        turn3.session_id = session_id;
        turn3.thread_id = thread_id;
        turn3.resume_thread_id = Some("provider-thread".to_string());
        turn3.model = Some("gpt-5.4-mini".to_string());
        turn3.effort = Some("medium".to_string());
        claim_codex_test_run(&turn3);
        let run3 = start_codex_exec_once(turn3).await.unwrap();
        assert_eq!(run3.pid, run1.pid, "must reuse the same live parked worker");
        let final_terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run3.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(final_terminal["payload"]["terminal_state"], "run_completed");
        assert_fake_process_group_gone(run1.process_group_id.unwrap()).await;
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "turn one\nturn three explicit\n"
        );

        match previous_codex_home {
            Some(value) => unsafe { std::env::set_var("CODEX_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_HOME") },
        }
    }

    #[tokio::test]
    async fn codex_user_send_with_changed_model_during_pending_wake_never_steers_old_model() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "NativeWakeSlow");
        let (url, mut received) = spawn_runtime_capture_server().await;

        let mut turn1 = scenario_run_config(temp.path(), &url, &fake, "turn one");
        turn1.model = Some("gpt-5.4-mini".to_string());
        turn1.effort = Some("high".to_string());
        let session_id = turn1.session_id.clone();
        let thread_id = turn1.thread_id.clone();
        claim_codex_test_run(&turn1);
        let run1 = start_codex_exec_once(turn1).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["kind"] == "wake_signal"
        })
        .await;

        // While the native wake is actively running on `gpt-5.4-mini`/`high`,
        // send a user turn asking for a DIFFERENT model (`gpt-5.4`). It must
        // NEVER steer into the wake turn on `gpt-5.4-mini`; it waits for the
        // wake to finish and runs as a fresh turn on `gpt-5.4`.
        let mut turn2 = scenario_run_config(temp.path(), &url, &fake, "user changed model");
        turn2.session_id = session_id;
        turn2.thread_id = thread_id;
        turn2.resume_thread_id = Some("provider-thread".to_string());
        turn2.model = Some("gpt-5.4".to_string());
        turn2.effort = Some("high".to_string());
        claim_codex_test_run(&turn2);
        let run2 = start_codex_exec_once(turn2).await.unwrap();
        let final_terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run2.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(final_terminal["payload"]["terminal_state"], "run_completed");
        assert_fake_process_group_gone(run1.process_group_id.unwrap()).await;
        assert_fake_process_group_gone(run2.process_group_id.unwrap()).await;
        let recorded = fs::read_to_string(log).unwrap();
        assert!(
            !recorded.contains("UNEXPECTED_STEER"),
            "changed-model user send must never steer into a pending wake: {recorded}"
        );
        assert_eq!(recorded, "turn one\nuser changed model\n");
    }

    #[tokio::test]
    async fn codex_slash_command_preserves_applied_settings_and_refuses_model_turn_command_on_mismatch(
    ) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (fake, _log) = fake_app_server_for_scenario(temp.path(), "UserSend");
        let (url, mut received) = spawn_runtime_capture_server().await;

        // Turn 1: park on explicit `gpt-5.4-mini` / `high`.
        let mut turn1 = scenario_run_config(temp.path(), &url, &fake, "turn one");
        turn1.model = Some("gpt-5.4-mini".to_string());
        turn1.effort = Some("high".to_string());
        let session_id = turn1.session_id.clone();
        let thread_id = turn1.thread_id.clone();
        claim_codex_test_run(&turn1);
        let run1 = start_codex_exec_once(turn1).await.unwrap();
        let mut events = Vec::new();
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run1.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let claim1 = crate::turn_claims::default_registry()
            .unwrap()
            .read(&run1.run_id)
            .unwrap();
        assert_eq!(claim1.invocation_state.as_deref(), Some("parked"));
        let run_dir = PathBuf::from(claim1.stdout_path.as_deref().unwrap())
            .parent()
            .unwrap()
            .to_path_buf();

        // Turn 2: `/goal clear` with DIFFERENT model/effort (`gpt-5.4` / `low`)
        // skips `turn/start`, so `applied-settings.json` must remain
        // `gpt-5.4-mini` / `high` (never clobbered by the unsent model).
        let mut turn2 = scenario_run_config(temp.path(), &url, &fake, "/goal clear");
        turn2.session_id = session_id.clone();
        turn2.thread_id = thread_id.clone();
        turn2.resume_thread_id = Some("provider-thread".to_string());
        turn2.model = Some("gpt-5.4".to_string());
        turn2.effort = Some("low".to_string());
        claim_codex_test_run(&turn2);
        let run2 = start_codex_exec_once(turn2).await.unwrap();
        assert_eq!(run2.pid, run1.pid);
        wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run2.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        let saved_after_cmd = crate::console_rpc::AppliedSettings::load_or_fallback(
            &run_dir,
            crate::console_rpc::AppliedSettings::default,
        );
        assert_eq!(
            saved_after_cmd.model,
            crate::console_rpc::AppliedSetting::Known(Some("gpt-5.4-mini".to_string()))
        );
        assert_eq!(
            saved_after_cmd.effort,
            crate::console_rpc::AppliedSetting::Known(Some("high".to_string()))
        );

        // Turn 3: `/goal finish audit` CAN start a model turn without
        // `turn/start`, so requesting a different model must refuse cleanly
        // without killing the parked worker.
        let mut turn3 = scenario_run_config(temp.path(), &url, &fake, "/goal finish audit");
        turn3.session_id = session_id.clone();
        turn3.thread_id = thread_id.clone();
        turn3.resume_thread_id = Some("provider-thread".to_string());
        turn3.model = Some("gpt-5.4".to_string());
        turn3.effort = Some("high".to_string());
        claim_codex_test_run(&turn3);
        let err = start_codex_exec_once(turn3).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Codex commands cannot change model or effort"),
            "{err:#}"
        );
        let live_invocation = crate::console_lifecycle::lookup("codex", "provider-thread")
            .expect("parked Codex worker should stay live after command mismatch refusal");
        assert_eq!(live_invocation.state(), InvocationState::Parked);

        // Turn 4: normal message with `gpt-5.4` / `low` runs `turn/start`,
        // updates applied settings, and completes cleanly on the same worker.
        let mut turn4 = scenario_run_config(temp.path(), &url, &fake, "final message");
        turn4.session_id = session_id;
        turn4.thread_id = thread_id;
        turn4.resume_thread_id = Some("provider-thread".to_string());
        turn4.model = Some("gpt-5.4".to_string());
        turn4.effort = Some("low".to_string());
        claim_codex_test_run(&turn4);
        let run4 = start_codex_exec_once(turn4).await.unwrap();
        assert_eq!(run4.pid, run1.pid);
        let final_terminal = wait_for_captured_event(&mut received, &mut events, |event| {
            event["run_id"] == run4.run_id && event["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(final_terminal["payload"]["terminal_state"], "run_completed");
        let saved_after_turn4 = crate::console_rpc::AppliedSettings::load_or_fallback(
            &run_dir,
            crate::console_rpc::AppliedSettings::default,
        );
        assert_eq!(
            saved_after_turn4.model,
            crate::console_rpc::AppliedSetting::Known(Some("gpt-5.4".to_string()))
        );
        assert_eq!(
            saved_after_turn4.effort,
            crate::console_rpc::AppliedSetting::Known(Some("low".to_string()))
        );
        assert_fake_process_group_gone(run1.process_group_id.unwrap()).await;
    }

    /// Cold resume on Default (the fake omits model and effort on
    /// `thread/resume`): the turn closes its worker, then `/compact` succeeds.
    #[tokio::test]
    async fn codex_compact_works_on_cold_resume_on_default_settings() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (url, mut received) = spawn_runtime_capture_server().await;
        let mut events = Vec::new();
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "Plain");
        let first = scenario_run_config(temp.path(), &url, &fake, "normal turn");
        let mut compact = scenario_run_config(temp.path(), &url, &fake, "/compact");
        compact.session_id = first.session_id.clone();
        compact.thread_id = first.thread_id.clone();
        compact.resume_thread_id = Some("provider-thread".to_string());
        run_codex_turn_to_its_end(first, &mut received, &mut events).await;
        let terminal = run_codex_turn_to_its_end(compact, &mut received, &mut events).await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "normal turn\nthread/compact/start\n"
        );
    }

    /// Start `config`, wait for its terminal signal and for its worker to go.
    async fn run_codex_turn_to_its_end(
        config: CodexExecRunConfig,
        received: &mut mpsc::UnboundedReceiver<Vec<Value>>,
        events: &mut Vec<Value>,
    ) -> Value {
        claim_codex_test_run(&config);
        let run = start_codex_exec_once(config).await.unwrap();
        let terminal = wait_for_captured_event(received, events, |e| {
            e["run_id"] == run.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        assert_fake_process_group_gone(run.process_group_id.unwrap()).await;
        terminal
    }

    /// Cold resume with an explicit model and effort: the turn closes its
    /// worker, then `command` succeeds with the same `gpt-5.4`/`high`, and one
    /// that names another model is refused before it reaches Codex.
    async fn codex_command_works_on_cold_resume_with_matching_settings(
        command: &str,
        request: &str,
    ) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (url, mut received) = spawn_runtime_capture_server().await;
        let mut events = Vec::new();
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "PlainWithModel");
        let mut first = scenario_run_config(temp.path(), &url, &fake, "first explicit");
        first.model = Some("gpt-5.4".to_string());
        first.effort = Some("high".to_string());
        let resume = |model: &str| {
            let mut config = scenario_run_config(temp.path(), &url, &fake, command);
            config.session_id = first.session_id.clone();
            config.thread_id = first.thread_id.clone();
            config.resume_thread_id = Some("provider-thread".to_string());
            config.model = Some(model.to_string());
            config.effort = Some("high".to_string());
            config
        };
        let matching = resume("gpt-5.4");
        let mismatch = resume("gpt-5.4-mini");
        run_codex_turn_to_its_end(first, &mut received, &mut events).await;

        let terminal = run_codex_turn_to_its_end(matching, &mut received, &mut events).await;
        assert_eq!(
            terminal["payload"]["terminal_state"], "run_completed",
            "cold resume {command} with matching settings should succeed: {terminal:?}"
        );

        let terminal = run_codex_turn_to_its_end(mismatch, &mut received, &mut events).await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
        assert!(
            terminal["payload"]["stderr_tail"]
                .as_str()
                .unwrap_or("")
                .contains("Codex commands cannot change model or effort"),
            "{terminal:?}"
        );
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            format!("first explicit\n{request}\n")
        );
    }

    #[tokio::test]
    async fn codex_compact_works_on_cold_resume_with_matching_settings() {
        codex_command_works_on_cold_resume_with_matching_settings(
            "/compact",
            "thread/compact/start",
        )
        .await;
    }

    #[tokio::test]
    async fn codex_review_works_on_cold_resume_with_matching_settings() {
        codex_command_works_on_cold_resume_with_matching_settings(
            "/review check the diff",
            "review/start",
        )
        .await;
    }

    #[tokio::test]
    async fn codex_goal_resume_works_on_cold_resume_with_matching_settings() {
        codex_command_works_on_cold_resume_with_matching_settings(
            "/goal resume",
            "thread/goal/set",
        )
        .await;
    }

    #[tokio::test]
    async fn codex_review_works_as_the_first_message_of_a_thread_with_explicit_settings() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let (url, mut received) = spawn_runtime_capture_server().await;
        let (fake, log) = fake_app_server_for_scenario(temp.path(), "PlainWithModel");
        let mut review = scenario_run_config(temp.path(), &url, &fake, "/review check the diff");
        review.model = Some("gpt-5.4".to_string());
        review.effort = Some("high".to_string());
        let terminal = run_codex_turn_to_its_end(review, &mut received, &mut Vec::new()).await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
        assert_eq!(fs::read_to_string(log).unwrap(), "review/start\n");
    }

    #[tokio::test]
    async fn parked_codex_cold_resume_default_turn_checks_active_model_across_defaults_and_recovery(
    ) {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let _home = IsolatedLonghouseHome::set(&temp.path().join("longhouse"));
        let empty_codex_home = temp.path().join("codex-home-empty");
        std::fs::create_dir_all(&empty_codex_home).unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        struct RestoreCodexHome(Option<std::ffi::OsString>);
        impl Drop for RestoreCodexHome {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("CODEX_HOME", value),
                        None => std::env::remove_var("CODEX_HOME"),
                    }
                }
            }
        }
        let _restore = RestoreCodexHome(previous_codex_home);
        unsafe {
            std::env::set_var("CODEX_HOME", &empty_codex_home);
        }

        let (url, mut received) = spawn_runtime_capture_server().await;
        let mut events = Vec::new();

        // Case 1: Cold resume on thread reporting `gpt-5.4`/`high` with NO
        // configured default. Normal Default turn parks; mismatched `/review`
        // (`gpt-5.4-mini`) is refused BEFORE adoption, stays `Parked`, and
        // accepts the next normal Default turn on the same worker.
        let dir1 = temp.path().join("case1");
        std::fs::create_dir_all(&dir1).unwrap();
        let (fake1, log1) = fake_app_server_for_scenario(&dir1, "UserSendWithModel");
        let mut c1_t1 = scenario_run_config(&dir1, &url, &fake1, "resume default");
        c1_t1.resume_thread_id = Some("provider-thread".to_string());
        let s1 = c1_t1.session_id.clone();
        let th1 = c1_t1.thread_id.clone();
        claim_codex_test_run(&c1_t1);
        let r1 = start_codex_exec_once(c1_t1).await.unwrap();
        wait_for_captured_event(&mut received, &mut events, |e| {
            e["run_id"] == r1.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        let live1 = crate::console_lifecycle::lookup("codex", "provider-thread").unwrap();
        assert_eq!(live1.state(), InvocationState::Parked);

        let mut c1_bad = scenario_run_config(&dir1, &url, &fake1, "/review check the diff");
        c1_bad.session_id = s1.clone();
        c1_bad.thread_id = th1.clone();
        c1_bad.resume_thread_id = Some("provider-thread".to_string());
        c1_bad.model = Some("gpt-5.4-mini".to_string());
        claim_codex_test_run(&c1_bad);
        let err = start_codex_exec_once(c1_bad).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Codex commands cannot change model or effort"),
            "{err:#}"
        );
        // Must NOT wedge into `Responding`.
        assert_eq!(live1.state(), InvocationState::Parked);

        let mut c1_next = scenario_run_config(&dir1, &url, &fake1, "after refused review");
        c1_next.session_id = s1;
        c1_next.thread_id = th1;
        c1_next.resume_thread_id = Some("provider-thread".to_string());
        claim_codex_test_run(&c1_next);
        let r1_next = start_codex_exec_once(c1_next).await.unwrap();
        assert_eq!(r1_next.pid, r1.pid);
        let term1 = wait_for_captured_event(&mut received, &mut events, |e| {
            e["run_id"] == r1_next.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(term1["payload"]["terminal_state"], "run_completed");
        assert_fake_process_group_gone(r1.process_group_id.unwrap()).await;
        assert_eq!(
            fs::read_to_string(log1).unwrap(),
            "resume default\nafter refused review\n"
        );

        // Case 2 + 3: Cold resume on thread reporting `gpt-5.4`/`high`, with
        // configured default `gpt-5.5`/`low` in CODEX_HOME/config.toml.
        // Default turn moves the thread to `gpt-5.5`/`low` and parks.
        // - `/review` with stale `gpt-5.4`/`high` is refused and stays `Parked`.
        // - `/review` with active `gpt-5.5`/`low` succeeds.
        // - Persisted `applied-settings.json` carries `active_model = gpt-5.5`
        //   and `active_effort = low` so a recovered worker enforces the exact
        //   same rule.
        let configured_codex_home = temp.path().join("codex-home-configured");
        std::fs::create_dir_all(&configured_codex_home).unwrap();
        std::fs::write(
            configured_codex_home.join("config.toml"),
            "model = \"gpt-5.5\"\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var("CODEX_HOME", &configured_codex_home);
        }

        let dir2 = temp.path().join("case2");
        std::fs::create_dir_all(&dir2).unwrap();
        let (fake2, log2) = fake_app_server_for_scenario(&dir2, "UserSendWithModel");
        let mut c2_t1 = scenario_run_config(&dir2, &url, &fake2, "move to configured default");
        c2_t1.resume_thread_id = Some("provider-thread".to_string());
        let s2 = c2_t1.session_id.clone();
        let th2 = c2_t1.thread_id.clone();
        claim_codex_test_run(&c2_t1);
        let r2 = start_codex_exec_once(c2_t1).await.unwrap();
        wait_for_captured_event(&mut received, &mut events, |e| {
            e["run_id"] == r2.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        let claim2 = crate::turn_claims::default_registry()
            .unwrap()
            .read(&r2.run_id)
            .unwrap();
        let run_dir2 = PathBuf::from(claim2.stdout_path.as_deref().unwrap())
            .parent()
            .unwrap()
            .to_path_buf();
        let live2 = crate::console_lifecycle::lookup("codex", "provider-thread").unwrap();
        assert_eq!(live2.state(), InvocationState::Parked);

        // Stale resumed model (`gpt-5.4`) must be refused and stay `Parked`.
        let mut c2_stale = scenario_run_config(&dir2, &url, &fake2, "/review check the diff");
        c2_stale.session_id = s2.clone();
        c2_stale.thread_id = th2.clone();
        c2_stale.resume_thread_id = Some("provider-thread".to_string());
        c2_stale.model = Some("gpt-5.4".to_string());
        c2_stale.effort = Some("high".to_string());
        claim_codex_test_run(&c2_stale);
        let err_stale = start_codex_exec_once(c2_stale.clone()).await.unwrap_err();
        assert!(
            format!("{err_stale:#}").contains("Codex commands cannot change model or effort"),
            "{err_stale:#}"
        );
        assert_eq!(live2.state(), InvocationState::Parked);

        // Active configured default (`gpt-5.5` / `low`) succeeds on the parked worker.
        let mut c2_ok = scenario_run_config(&dir2, &url, &fake2, "/review check the diff");
        c2_ok.session_id = s2.clone();
        c2_ok.thread_id = th2.clone();
        c2_ok.resume_thread_id = Some("provider-thread".to_string());
        c2_ok.model = Some("gpt-5.5".to_string());
        c2_ok.effort = Some("low".to_string());
        claim_codex_test_run(&c2_ok);
        let r2_ok = start_codex_exec_once(c2_ok.clone()).await.unwrap();
        assert_eq!(r2_ok.pid, r2.pid);
        let term2_ok = wait_for_captured_event(&mut received, &mut events, |e| {
            e["run_id"] == r2_ok.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        assert_eq!(term2_ok["payload"]["terminal_state"], "run_completed");

        // Verify persisted `applied-settings.json` survives recovery with the
        // updated active model/effort (`gpt-5.5`/`low`) and still rejects
        // stale `gpt-5.4` while allowing `gpt-5.5`.
        let recovered_settings = crate::console_rpc::AppliedSettings::load_or_fallback(
            &run_dir2,
            crate::console_rpc::AppliedSettings::default,
        );
        assert_eq!(recovered_settings.active_model.as_deref(), Some("gpt-5.5"));
        assert_eq!(recovered_settings.active_effort.as_deref(), Some("low"));
        assert!(resolve_codex_turn_settings_for_config(
            "provider-thread",
            &recovered_settings,
            &c2_stale
        )
        .is_err());
        assert!(resolve_codex_turn_settings_for_config(
            "provider-thread",
            &recovered_settings,
            &c2_ok
        )
        .is_ok());

        // Close worker cleanly via a normal turn.
        let mut c2_finish = scenario_run_config(&dir2, &url, &fake2, "finish case 2");
        c2_finish.session_id = s2;
        c2_finish.thread_id = th2;
        c2_finish.resume_thread_id = Some("provider-thread".to_string());
        claim_codex_test_run(&c2_finish);
        let r2_fin = start_codex_exec_once(c2_finish).await.unwrap();
        assert_eq!(r2_fin.pid, r2.pid);
        wait_for_captured_event(&mut received, &mut events, |e| {
            e["run_id"] == r2_fin.run_id && e["kind"] == "terminal_signal"
        })
        .await;
        assert_fake_process_group_gone(r2.process_group_id.unwrap()).await;
        assert_eq!(
            fs::read_to_string(log2).unwrap(),
            "move to configured default\nreview/start\nfinish case 2\n"
        );
    }

    #[test]
    fn pending_steer_drain_code_is_unknown_on_monitor_error() {
        assert_eq!(pending_steer_drain_code(true, "turn/steer"), "turn_ended");
        assert_eq!(
            pending_steer_drain_code(true, "turn/interrupt"),
            "turn_ended"
        );
        assert_eq!(
            pending_steer_drain_code(true, "thread/goal/clear"),
            "steer_outcome_unknown"
        );
        assert_eq!(
            pending_steer_drain_code(false, "turn/steer"),
            "steer_outcome_unknown"
        );
        assert_eq!(
            pending_steer_drain_code(false, "turn/interrupt"),
            "steer_outcome_unknown"
        );
    }

    #[test]
    fn replay_codex_output_ignores_prior_turn_id_on_reused_worker() {
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout.log");
        let prior_turn_lines = concat!(
            "{\"id\":4,\"result\":{\"turn\":{\"id\":\"turn-old\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thr-1\",\"turn\":{\"id\":\"turn-old\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thr-1\",\"turn\":{\"id\":\"turn-old\",\"status\":\"completed\"}}}\n"
        );
        let run2_resume = "{\"id\":6,\"result\":{\"thread\":{\"id\":\"thr-1\"}}}\n";
        std::fs::write(&stdout_path, format!("{prior_turn_lines}{run2_resume}")).unwrap();

        let run_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let start_offset = prior_turn_lines.len() as u64;
        let registry = crate::turn_claims::TurnClaimRegistry::new(dir.path().join("claims"));
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "codex")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                1234,
                1234,
                None,
                CODEX_EXEC_ADAPTER,
                "launch-1",
                Some("thr-1"),
                &stdout_path.to_string_lossy(),
                "",
                json!({}),
            )
            .unwrap();
        registry
            .record_turn_start_window(&run_id, start_offset, Some(7))
            .unwrap();
        registry
            .mark_projection_checkpoint(&run_id, start_offset, 0)
            .unwrap();
        let claim = registry.read(&run_id).unwrap();

        // Before Turn 2's `turn/start` response arrives, replay must NOT adopt
        // Turn 1's `turn-old` ID from before `start_offset`.
        let (_proj, turn_id) = replay_codex_output(&claim, &stdout_path).unwrap();
        assert_eq!(turn_id, None);

        // A response with a different JSON-RPC ID must also be ignored.
        let wrong_id = "{\"id\":99,\"result\":{\"turn\":{\"id\":\"turn-wrong\"}}}\n";
        let right_id = "{\"id\":7,\"result\":{\"turn\":{\"id\":\"turn-new\"}}}\n";
        std::fs::write(
            &stdout_path,
            format!("{prior_turn_lines}{run2_resume}{wrong_id}{right_id}"),
        )
        .unwrap();
        let (_proj, turn_id) = replay_codex_output(&claim, &stdout_path).unwrap();
        assert_eq!(turn_id.as_deref(), Some("turn-new"));

        // A parked-worker adoption that restarted before recording its start
        // offset must never fall back to offset 0 and adopt Turn 1's ID.
        let mut parked_without_offset = claim.clone();
        parked_without_offset.adopted_parked_invocation = true;
        parked_without_offset.start_stdout_offset = None;
        parked_without_offset.prompt_fence = crate::turn_claims::PromptFence::Unsent;
        let (_proj, turn_id) = replay_codex_output(&parked_without_offset, &stdout_path).unwrap();
        assert_eq!(turn_id, None);

        // An accepted wake turn (adopted=true, no start_stdout_offset, fence=Accepted)
        // MUST still recover its latest turn ID across restart.
        let mut accepted_wake = parked_without_offset.clone();
        accepted_wake.prompt_fence = crate::turn_claims::PromptFence::Accepted;
        accepted_wake.turn_start_request_id = None;
        let (_proj, turn_id) = replay_codex_output(&accepted_wake, &stdout_path).unwrap();
        assert_eq!(turn_id.as_deref(), Some("turn-old"));
    }

    #[tokio::test]
    async fn codex_user_wake_completing_before_steer_fails_and_accepted_steer_delivers() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path().join("lh"));
        let registry = crate::turn_claims::default_registry().unwrap();

        // 1. User-bound wake whose steer never ran (Unsent) or never acked (WriteIntended)
        //    must produce `run_failed` instead of `run_completed`.
        for (fence, expected_reason) in [
            (
                crate::turn_claims::PromptFence::Unsent,
                "provider_launch_failed",
            ),
            (
                crate::turn_claims::PromptFence::WriteIntended,
                "delivery_unknown",
            ),
        ] {
            let run_id = uuid::Uuid::new_v4().to_string();
            registry
                .claim(
                    &run_id,
                    "11111111-1111-4111-8111-111111111111",
                    "33333333-3333-4333-8333-333333333333",
                    None,
                    None,
                    "codex",
                )
                .unwrap();
            registry
                .record_invocation_turn(&run_id, "user", true)
                .unwrap();
            if fence == crate::turn_claims::PromptFence::WriteIntended {
                registry.record_prompt_write_intended(&run_id).unwrap();
            }
            let signal = codex_idle_signal_for_run(&run_id);
            assert_eq!(signal.terminal_state, "run_failed");
            assert_eq!(signal.terminal_reason.as_deref(), Some(expected_reason));
        }

        // 2. When the user wake's `turn/steer` succeeds in the run loop right before
        //    `turn/completed`, the loop records `Accepted` and posts `prompt_delivered`,
        //    so idle settles cleanly as `run_completed`.
        use crate::codex_rpc_golden::write_recording_fake;
        let fake = r#"
if method == "initialize":
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
elif method == "turn/steer":
    emit({"id": msg["id"], "result": {}})
    emit({"method": "turn/completed", "params": {"turn": {"id": "turn-wake", "status": "completed"}}})
"#;
        let (bin, _raw_log) = write_recording_fake(temp.path(), fake);
        let mut worker = spawn_initialized_codex_worker(
            &bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        let (event_tx, mut event_rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
        let mut sink = runtime_sink(None);
        sink.run_id = uuid::Uuid::new_v4().to_string();
        sink.event_tx = event_tx;
        registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                "33333333-3333-4333-8333-333333333333",
                None,
                None,
                "codex",
            )
            .unwrap();
        registry
            .record_invocation_turn(&sink.run_id, "user", true)
            .unwrap();
        registry.record_prompt_write_intended(&sink.run_id).unwrap();

        let starting = ConsoleStartingGuard::new(&sink.run_id);
        let steer_run_id = sink.run_id.clone();
        let steer_task = tokio::spawn(async move {
            steer_codex_console_turn(&steer_run_id, "steered user message", &[]).await
        });
        let mut projection = AppServerProjection::default();
        run_app_server_turn(
            &mut worker.rpc,
            "thr-wake",
            None,
            &sink,
            "steered user message",
            &[],
            None,
            None,
            &mut projection,
            false,
            std::time::Instant::now(),
            None,
            Some(starting),
            Some("turn-wake".to_string()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(steer_task.await.unwrap(), Ok(()));
        assert_eq!(
            registry.read(&sink.run_id).unwrap().prompt_fence,
            crate::turn_claims::PromptFence::Accepted
        );
        let signal = codex_idle_signal_for_run(&sink.run_id);
        assert_eq!(signal.terminal_state, "run_completed");
        let mut saw_delivered = false;
        while let Ok(batch) = event_rx.try_recv() {
            if batch.iter().any(|ev| {
                ev["payload"]["progress_kind"] == json!(crate::omp_print::PROMPT_DELIVERED_PROGRESS)
            }) {
                saw_delivered = true;
            }
        }
        assert!(saw_delivered, "expected prompt_delivered on wake steer ack");

        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        match prev_home {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }

    #[tokio::test]
    async fn turn_start_rpc_refusal_resets_fence_to_unsent() {
        use crate::codex_rpc_golden::write_recording_fake;
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path().join("lh"));
        let registry = crate::turn_claims::default_registry().unwrap();

        let refusal_fake = r#"
if method == "initialize":
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
elif method == "turn/start":
    emit({"id": msg["id"], "error": {"code": -32600, "message": "model quota refused"}})
"#;
        let (bin, _raw_log) = write_recording_fake(temp.path(), refusal_fake);
        let mut worker = spawn_initialized_codex_worker(
            &bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        let mut sink = runtime_sink(None);
        sink.run_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                "33333333-3333-4333-8333-333333333333",
                None,
                None,
                "codex",
            )
            .unwrap();
        let mut projection = AppServerProjection::default();
        let err = run_app_server_turn(
            &mut worker.rpc,
            "thr-refuse",
            None,
            &sink,
            "hello",
            &[],
            None,
            None,
            &mut projection,
            false,
            std::time::Instant::now(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.chain().any(|cause| cause.is::<CodexRpcRefusal>()));
        assert_eq!(
            registry.read(&sink.run_id).unwrap().prompt_fence,
            crate::turn_claims::PromptFence::Unsent,
            "explicit JSON-RPC refusal must reset WriteIntended back to Unsent"
        );
        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;

        // Contrast: worker exiting without replying leaves the fence at WriteIntended.
        let crash_dir = temp.path().join("crash");
        fs::create_dir_all(&crash_dir).unwrap();
        let crash_fake = r#"
import sys
if method == "initialize":
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
elif method == "turn/start":
    sys.exit(1)
"#;
        let (crash_bin, _) = write_recording_fake(&crash_dir, crash_fake);
        let mut crash_worker = spawn_initialized_codex_worker(
            &crash_bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            &crash_dir,
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        sink.run_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                "33333333-3333-4333-8333-333333333333",
                None,
                None,
                "codex",
            )
            .unwrap();
        let err = run_app_server_turn(
            &mut crash_worker.rpc,
            "thr-crash",
            None,
            &sink,
            "hello",
            &[],
            None,
            None,
            &mut projection,
            false,
            std::time::Instant::now(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(!err.chain().any(|cause| cause.is::<CodexRpcRefusal>()));
        assert_eq!(
            registry.read(&sink.run_id).unwrap().prompt_fence,
            crate::turn_claims::PromptFence::WriteIntended,
            "worker crash after turn/start write must stay WriteIntended"
        );
        let _ = shutdown_worker_process_group(&mut crash_worker.child, crash_worker.pgid).await;

        match prev_home {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }

    #[tokio::test]
    async fn recovered_parked_write_intended_turn_confirms_delivery() {
        use crate::codex_rpc_golden::write_recording_fake;
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", temp.path().join("lh"));
        let registry = crate::turn_claims::default_registry().unwrap();

        let fake = r#"
if method == "initialize":
    emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
    emit({"method": "turn/completed", "params": {"turn": {"id": "turn-recovered", "status": "completed"}}})
"#;
        let (bin, _raw_log) = write_recording_fake(temp.path(), fake);
        let mut worker = spawn_initialized_codex_worker(
            &bin.display().to_string(),
            Some("never"),
            Some("read-only"),
            temp.path(),
            None,
            None,
            None,
            None,
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        let (event_tx, mut event_rx) = mpsc::channel(EVENT_PUMP_QUEUE_CAPACITY);
        let mut sink = runtime_sink(None);
        sink.run_id = uuid::Uuid::new_v4().to_string();
        sink.event_tx = event_tx;
        registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                "33333333-3333-4333-8333-333333333333",
                None,
                None,
                "codex",
            )
            .unwrap();
        registry
            .mark_spawned_invocation(
                &sink.run_id,
                1234,
                1234,
                None,
                CODEX_EXEC_ADAPTER,
                "launch-rec",
                Some("thr-rec"),
                "",
                "",
                json!({}),
            )
            .unwrap();
        registry
            .record_invocation_turn(&sink.run_id, "user", true)
            .unwrap();
        // A parked turn records `start_stdout_offset` before writing `turn/start`.
        registry
            .record_turn_start_window(&sink.run_id, 128, Some(7))
            .unwrap();
        registry.record_prompt_write_intended(&sink.run_id).unwrap();

        let mut projection = AppServerProjection::default();
        run_app_server_turn(
            &mut worker.rpc,
            "thr-rec",
            None,
            &sink,
            "follow-up after restart",
            &[],
            None,
            None,
            &mut projection,
            false,
            std::time::Instant::now(),
            None,
            None,
            Some("turn-recovered".to_string()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            registry.read(&sink.run_id).unwrap().prompt_fence,
            crate::turn_claims::PromptFence::Accepted
        );
        let mut saw_delivered = false;
        while let Ok(batch) = event_rx.try_recv() {
            if batch.iter().any(|ev| {
                ev["payload"]["progress_kind"] == json!(crate::omp_print::PROMPT_DELIVERED_PROGRESS)
            }) {
                saw_delivered = true;
            }
        }
        assert!(
            saw_delivered,
            "recovered parked WriteIntended turn must emit prompt_delivered"
        );

        let _ = shutdown_worker_process_group(&mut worker.child, worker.pgid).await;
        match prev_home {
            Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
            None => std::env::remove_var("LONGHOUSE_HOME"),
        }
    }
}
