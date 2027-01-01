use crate::request_id::TagRequest;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::connect_async;
use tracing::info;
use uuid::Uuid;

use crate::codex_app_server_rpc::{
    self as rpc, extract_string, is_retryable_thread_subscription_error, thread_rollout_is_ready,
    RequestIds, StreamEvent, WebSocketEnd,
};
use crate::codex_source::{
    codex_rollout_file_is_subagent, codex_thread_value_has_primary_source,
    codex_thread_value_is_subagent, codex_thread_value_subagent_source,
};
use crate::text::truncate_tail_chars;

const BRIDGE_RUNTIME_SOURCE: &str =
    crate::state::session_phase::PhaseSource::CodexBridgeWs.as_str();
// Spacing of the per-frame `codex_app_server_jsonrpc` progress event. Measured
// on six live Console turns: 23-25 workspace frames per turn, 4-6 per second in
// bursts. At 1500 ms previews cannot meet a 100-300 ms paint target and only
// about half of Console's frames are removed; a 250 ms leading-edge plus
// trailing latest-wins throttle (cap 4 workspace wakes per second per session,
// lifecycle, binding and terminal never throttled) was proposed instead and is
// not built. The raw mirror doubles as Console's liveness heartbeat (every frame
// bumps `last_progress_at`), so deleting it needs a throttled heartbeat in its
// place or a long silent tool call flaps to stale.
const DEFAULT_PROGRESS_THROTTLE_MS: u64 = 1500;
const LIVE_RUNTIME_EVENT_TIMEOUT: Duration = Duration::from_millis(1500);
const LIVE_RUNTIME_EVENT_SLOW_LOG_MS: u128 = 500;
/// Pauses between attempts to send the newest live snapshot after a failed POST (see `run_live_runtime_event_worker`).
const LIVE_RUNTIME_EVENT_RETRY_DELAYS_MS: &[u64] =
    &[100, 250, 500, 1_000, 1_000, 1_000, 1_000, 1_000];
// Runtime events are the live transcript/control signal. A transient Runtime
// Host restart must not turn into a permanent blank mobile transcript. Keep a
// batch in the bridge for a bounded retry window, while non-retryable 4xx
// responses still fail fast.
const RUNTIME_EVENT_RETRY_DELAYS_MS: &[u64] = &[
    100, 500, 1_000, 2_500, 5_000, 10_000, 20_000, 30_000, 30_000, 30_000, 30_000, 30_000,
];
const ACTIVE_PHASE_KEEPALIVE_MS: u64 = 30_000;
const APP_SERVER_EXIT_CHECK_MS: u64 = 100;
pub const APP_SERVER_EXIT_RECONCILE_MS: u64 = 500;
// Stall detection. A running command is not evidence of progress: the motivating
// incident wedged inside an in-flight `exec` that never returned. Silence alone is
// only suspicion, so a short clock requires process-level corroboration and an
// uncorroborated stall must outlast this repo's legitimate multi-minute builds and
// CI waits.
// Incident: a Codex 0.144.6 `exec` whose child shell was signal-stopped (state T,
// reparented to PID 1) was never reaped; no output, no rollout growth, bridge
// still connected, and the wedge cost 9h41m. Longhouse cannot fix the hang, so
// it refuses to report it as running: the served label is `Stalled`, claims no
// cause, and clears on any real progress. Deliberately absent: automatic
// recovery (SIGCONT bypasses Codex's process manager, interrupt destroys
// legitimate work, T can be a provider-managed pause), a generic quiet-thinking
// stall (Codex spends minutes in model-only work), and a catalogd-side
// watchdog (the projector only sees facts this bridge refreshes every 30s, so
// it would trust synthetic freshness). 30 minutes can flag a legitimate
// `sleep 3600`; accepted because the state is reversible and kills nothing.
// Not progress: keepalives, unchanged thread status, state-file writes, delivery
// success, app-server liveness. Process corroboration needs a verified
// app-server PID and start identity and counts descendants and members of its
// dedicated PGID; a failed scan or identity mismatch is unknown, never
// corroboration. `blocked` and `needs_user` never stall.
const CORROBORATED_STALL_MS: u64 = 120_000;
const PROLONGED_SILENCE_STALL_MS: u64 = 1_800_000;
// A keepalive tick this far past its 30s schedule means the machine slept or the
// event loop was starved. Wall-clock silence across that gap is not a stall.
const KEEPALIVE_LATE_TICK_MS: u64 = 90_000;
const THREAD_SUBSCRIBE_BACKGROUND_RETRY_MS: u64 = 500;
const THREAD_SUBSCRIBE_RETRY_ATTEMPTS: usize = 8;
const THREAD_SUBSCRIBE_RETRY_DELAY_MS: u64 = 250;
const TUI_OWNED_RESUME_TIMEOUT_SECS: u64 = 30;
const TUI_OWNED_RESUME_PROBE_TIMEOUT_SECS: u64 = 2;
const CODEX_DISABLE_UPDATE_CHECK_CONFIG: &str = crate::codex_config::DISABLE_UPDATE_CHECK;
/// Provider-private variable Codex reads the relay bearer token from, so the
/// token stays out of the TUI's argv. Named for Codex, not Longhouse: the
/// managed-identity overlay owns `LONGHOUSE_*` and scrubs it.
const CODEX_REMOTE_TOKEN_ENV: &str = "CODEX_REMOTE_AUTH_TOKEN";
const LONGHOUSE_COORDINATION_TOOLS: &[&str] = &[
    "search_sessions",
    "recall",
    "peers",
    "tail",
    "send",
    "inbox",
    "reply",
];
pub const CODEX_BRIDGE_TOKEN_ENV: &str = "LONGHOUSE_CODEX_BRIDGE_TOKEN";
pub const BRIDGE_STATE_SCHEMA_VERSION: u32 = 5;
pub const LAUNCH_MODE_DETACHED_UI: &str = "detached_ui";
pub const LAUNCH_MODE_TUI: &str = "tui";
const PAUSE_KIND_STRUCTURED_QUESTION: &str = "structured_question";
const PAUSE_KIND_PERMISSION_PROMPT: &str = "permission_prompt";
const PAUSE_KIND_PLAN_APPROVAL: &str = "plan_approval";
const REPLY_TRANSPORT_MANAGED_PUSH: &str = "managed_push";
const BRIDGE_OPT_OUT_NOTIFICATION_METHODS: &[&str] = &[
    "item/plan/delta",
    "item/reasoning/textDelta",
    "turn/plan/updated",
    "turn/diff/updated",
    "thread/tokenUsage/updated",
    "rawResponseItem/completed",
];
const PROVIDER_THREAD_SWITCHED_REASON: &str = "provider_thread_switched";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeLaunchMode {
    Tui,
    DetachedUi,
}

impl BridgeLaunchMode {
    pub fn persisted_state_value(self) -> &'static str {
        match self {
            Self::Tui => LAUNCH_MODE_TUI,
            Self::DetachedUi => LAUNCH_MODE_DETACHED_UI,
        }
    }

    pub fn cli_value(self) -> &'static str {
        match self {
            Self::Tui => LAUNCH_MODE_TUI,
            Self::DetachedUi => "detached-ui",
        }
    }

    pub fn from_cli_value(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case(LAUNCH_MODE_TUI) {
            return Some(Self::Tui);
        }
        if value.eq_ignore_ascii_case(LAUNCH_MODE_DETACHED_UI)
            || value.eq_ignore_ascii_case("detached-ui")
        {
            return Some(Self::DetachedUi);
        }
        None
    }
}

#[derive(Debug, Clone)]
pub struct BridgeStartConfig {
    pub session_id: String,
    pub run_id: Option<String>,
    pub cwd: PathBuf,
    pub api_url: String,
    pub api_token: String,
    pub codex_bin: String,
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
    pub model: Option<String>,
    pub model_reasoning_effort: Option<String>,
    pub machine_name: Option<String>,
    pub auto_approve: bool,
    /// Debug/canary flag. When true, structured user-input app-server
    /// requests are held open for Longhouse to answer over bridge IPC.
    pub hold_user_input_requests: bool,
    /// Debug/canary flag. When true, permission-approval app-server requests
    /// are held open for Longhouse to answer over bridge IPC instead of the
    /// immediate auto-accept/decline fallback.
    pub hold_permission_requests: bool,
    pub state_root: Option<PathBuf>,
    pub longhouse_home: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub start_timeout_secs: u64,
    /// When true, the bridge's run loop invokes `thread/start` itself before
    /// marking the bridge ready. Only detached-ui launches may prestart a
    /// thread; TUI launches let the provider TUI create the startup thread.
    pub create_initial_thread: bool,
    /// Existing Codex thread id to resume instead of creating a fresh thread.
    pub resume_thread_id: Option<String>,
    /// Existing Codex rollout/transcript path paired with `resume_thread_id`.
    pub resume_thread_path: Option<String>,
    pub launch_mode: BridgeLaunchMode,
    /// Pid of the CLI wrapper launching this bridge. Recorded so the bridge can
    /// exit when nothing owns it. See codex_bridge_ownership.
    pub owner_pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct BridgeRunConfig {
    pub session_id: String,
    /// Launch-scoped identity passed by `codex-bridge start`. Direct `run`
    /// invocations leave both fields unset and receive a fresh identity.
    pub connection_id: Option<String>,
    pub lease_generation: Option<String>,
    pub run_id: Option<String>,
    pub cwd: PathBuf,
    pub api_url: String,
    pub api_token: String,
    pub codex_bin: String,
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
    pub model: Option<String>,
    pub model_reasoning_effort: Option<String>,
    pub machine_name: Option<String>,
    pub auto_approve: bool,
    /// Debug/canary flag. Normal managed sessions start detection-only until
    /// the held-request path is proven by provider canaries.
    pub hold_user_input_requests: bool,
    /// Debug/canary flag. When true, permission-approval requests are held
    /// open for Longhouse to answer over bridge IPC instead of immediate
    /// auto-accept/decline fallback.
    pub hold_permission_requests: bool,
    pub longhouse_home: Option<PathBuf>,
    pub state_file: PathBuf,
    pub log_file: PathBuf,
    /// When true, the bridge calls `thread/start` itself instead of waiting
    /// for a TUI attach. Only valid for detached-ui launches.
    pub create_initial_thread: bool,
    /// Existing Codex thread id to resume instead of creating a fresh thread.
    pub resume_thread_id: Option<String>,
    /// Existing Codex rollout/transcript path paired with `resume_thread_id`.
    pub resume_thread_path: Option<String>,
    pub launch_mode: BridgeLaunchMode,
    /// Pid of the CLI wrapper that launched this bridge, if any. The bridge
    /// watches it and commits terminal state once neither it nor a terminal
    /// remains. See codex_bridge_ownership.
    pub owner_pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct BridgeSendConfig {
    pub session_id: String,
    pub text: String,
    pub state_root: Option<PathBuf>,
    pub allow_direct_ws_fallback: bool,
    pub attachments: Vec<crate::codex_attachments::AttachmentRef>,
}

#[derive(Debug, Clone)]
pub struct BridgeInterruptConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct BridgeSteerConfig {
    pub session_id: String,
    pub text: String,
    pub state_root: Option<PathBuf>,
    pub attachments: Vec<crate::codex_attachments::AttachmentRef>,
}

#[derive(Debug, Clone)]
pub struct BridgePauseResponseConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
    pub request_key: String,
    pub decision: String,
    pub answers: Option<Value>,
    pub content: Option<Value>,
    pub message: Option<String>,
}

/// Failure modes specific to the steer IPC path. Distinguishes "the turn
/// we would have steered into has already ended" (a product concept the
/// backend must surface) from generic protocol errors.
#[derive(Debug, thiserror::Error)]
pub enum BridgeSteerError {
    #[error("bridge state does not have an active turn to steer")]
    NoActiveTurn,
    #[error("bridge state is missing required field: {0}")]
    MissingState(&'static str),
    #[error("codex app-server rejected turn/steer: {0}")]
    TurnEnded(String),
    #[error("codex steer outcome unknown after send: {0}")]
    DeliveryUnknown(anyhow::Error),
    #[error(transparent)]
    Protocol(#[from] anyhow::Error),
}

#[derive(Debug, Clone)]
pub struct BridgeStopConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
    pub terminal_reason: Option<String>,
    /// Required acknowledgement that this operation terminates the provider
    /// app-server, not merely the Longhouse relay/control attachment.
    pub force: bool,
}

#[derive(Debug, Clone)]
pub struct BridgeAttachConfig {
    pub session_id: String,
    pub state_root: Option<PathBuf>,
    pub codex_bin: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BridgeStateFile {
    #[serde(default = "default_bridge_state_schema_version")]
    pub schema_version: u32,
    pub session_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub lease_generation: Option<String>,
    pub cwd: String,
    pub codex_bin: String,
    /// Managed Codex launch mode. `detached_ui` means long-running app-server
    /// control without a visible terminal TUI; it is not one-shot/batch
    /// prompt-and-exit execution.
    #[serde(default)]
    pub launch_mode: Option<String>,
    pub ws_url: Option<String>,
    /// Bearer token the app-server relay requires. Loopback TCP carries no
    /// permission bits, so this file — mode 0600 — is what actually scopes
    /// `ws_url` to its owner.
    #[serde(default)]
    pub ws_auth_token: Option<String>,
    pub thread_id: Option<String>,
    pub thread_path: Option<String>,
    pub pid: u32,
    /// OS process-start identity for the bridge daemon itself. Paired with
    /// `pid` and the machine boot id so scanners can reject PID reuse after a
    /// cold restart.
    #[serde(default)]
    pub bridge_process_start_time: Option<String>,
    /// Pid of the CLI wrapper that launched this bridge, when one did.
    ///
    /// A `tui` bridge is owned by this wrapper whenever no terminal is
    /// attached. Absent for headless launches and for bridges started by a CLI
    /// predating the flag; see codex_bridge_ownership.
    #[serde(default)]
    pub owner_pid: Option<u32>,
    /// OS process-start identity for `owner_pid`, so a recycled pid cannot
    /// masquerade as a live wrapper.
    #[serde(default)]
    pub owner_process_start_time: Option<String>,
    #[serde(default)]
    pub app_server_pid: Option<u32>,
    #[serde(default)]
    pub app_server_process_start_time: Option<String>,
    #[serde(default)]
    pub app_server_pgid: Option<i32>,
    #[serde(default)]
    pub app_server_ws_url: Option<String>,
    pub status: String,
    pub log_file: String,
    pub active_turn_id: Option<String>,
    pub last_turn_status: Option<String>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub thread_subscription_status: Option<String>,
    #[serde(default)]
    pub thread_subscription_attempts: u32,
    #[serde(default)]
    pub thread_subscription_last_error: Option<String>,
    pub updated_at: String,
    /// Terminal lifecycle identity, minted once at teardown commit and
    /// persisted so the daemon can regenerate a byte-identical terminal event
    /// if the bridge dies between the state commit and the outbox enqueue.
    ///
    /// Hosted only ends a run when it receives a `terminal_signal` runtime
    /// event; managed-lease withdrawal reports that control disappeared, not
    /// that the run ended. So the stopped fact has to carry enough to
    /// reconstruct that event rather than relying on lease omission.
    #[serde(default)]
    pub terminal_state: Option<String>,
    #[serde(default)]
    pub terminal_reason: Option<String>,
    #[serde(default)]
    pub terminal_reason_raw: Option<String>,
    #[serde(default)]
    pub first_failure_kind: Option<String>,
    #[serde(default)]
    pub first_failure_at: Option<String>,
    #[serde(default)]
    pub first_failure_detail: Option<String>,
    #[serde(default)]
    pub app_server_exit_code: Option<i32>,
    #[serde(default)]
    pub app_server_exit_signal: Option<i32>,
    #[serde(default)]
    pub owner_detached: bool,
    #[serde(default)]
    pub terminal_disconnected_at: Option<String>,
    #[serde(default)]
    pub stopped_at: Option<String>,
    /// Stable across the original enqueue and any reconciliation republish, so
    /// duplicate delivery collapses server-side on the existing dedupe
    /// contract.
    #[serde(default)]
    pub terminal_dedupe_key: Option<String>,
    /// The fully-formed terminal runtime event, persisted at commit. Storing
    /// the event itself rather than its parts makes reconciliation republish a
    /// byte-identical payload with no reconstruction logic to drift.
    #[serde(default)]
    pub terminal_event: Option<Value>,
    /// `false` while the terminal event is committed but not yet handed to the
    /// outbox. Drives daemon reconciliation.
    #[serde(default)]
    pub terminal_published: bool,
}

fn default_bridge_state_schema_version() -> u32 {
    0
}

#[derive(Debug, Clone, Serialize)]
pub struct BridgeStartSummary {
    pub session_id: String,
    pub state_file: String,
    pub log_file: String,
    pub pid: u32,
    pub ws_url: String,
    /// Bearer token the relay requires. Whoever drives `ws_url` needs it.
    pub ws_auth_token: String,
    /// None until a thread exists, either from TUI attach or detached-UI `thread/start`.
    pub thread_id: Option<String>,
    pub thread_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BridgeSendSummary {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub turn_status: String,
    /// The owner's slash command, when the send was one (see
    /// [`crate::codex_slash`]); `turn_id` is then empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// For a command: whether a model turn follows (None: it may).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_turn_started: Option<bool>,
    /// The id the bridge gave the message (`clientUserMessageId`); Codex
    /// records it on the message's `user_message` event in the rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_user_message_id: Option<String>,
    /// The rollout row the message became, read back once Codex wrote it
    /// ([`rollout_user_row`]); the Runtime Host links the send by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_event_id: Option<String>,
}

#[derive(Debug)]
enum RpcOutbound {
    WebSocket(mpsc::UnboundedSender<String>),
}

#[derive(Debug)]
struct RpcClient {
    child: Option<Child>,
    child_pid: Option<u32>,
    child_pgid: Option<i32>,
    child_ws_url: Option<String>,
    outbound: RpcOutbound,
    events_rx: mpsc::UnboundedReceiver<StreamEvent>,
    ids: RequestIds,
    ws_url: String,
    /// Bearer token the relay in front of the app-server requires. Absent for
    /// clients that talk to a relay someone else spawned.
    ws_auth_token: Option<String>,
    /// 0600 secret files held for the app-server's lifetime; dropping them
    /// removes the files.
    #[allow(dead_code)]
    token_files: Vec<PrivateTokenFile>,
}

#[derive(Debug, Clone)]
struct BridgeRuntimeSink {
    http: reqwest::Client,
    api_url: String,
    api_token: String,
    session_id: String,
    /// Existing launch identity. A bridge turn stays on this run for its
    /// lifetime; phase and pause publications must not mint per-update owners.
    run_id: Option<String>,
    machine_name: Option<String>,
    thread_id: Option<String>,
    local_db_path: Option<PathBuf>,
    runtime_tx: Option<mpsc::UnboundedSender<Vec<Value>>>,
    live_runtime_tx: Option<mpsc::UnboundedSender<Vec<Value>>>,
}

#[derive(Debug)]
struct BridgeContext {
    conversation: crate::conversation_lock::ConversationLock,
    state_file: PathBuf,
    state: BridgeStateFile,
    runtime: BridgeRuntimeSink,
    last_progress_emit: Option<Instant>,
    live_transcript_seq: u64,
    live_transcript_item_seq: u64,
    live_transcript_item_id: Option<String>,
    live_transcript_item_hint: Option<String>,
    live_transcript_text: String,
    /// What the live lane carries besides reply text: reasoning, tools and subagents.
    live_kinds: LiveKindsState,
    runtime_tracker: CodexRuntimeTracker,
    subscribed_thread_id: Option<String>,
    /// The stock TUI is performing the first resume so it can hydrate visible
    /// history. The bridge waits until app-server reports that thread loaded,
    /// then performs its own cheap running-thread resume to subscribe this
    /// connection and recover the runtime snapshot.
    tui_owned_resume_pending: bool,
    tui_owned_resume_deadline: Option<Instant>,
    rejected_thread_ids: BTreeSet<String>,
    pending_pause_requests: PendingPauseRequests,
}

type PendingPauseRequests = Arc<Mutex<BTreeMap<String, PendingProviderRequest>>>;

#[derive(Debug, Clone)]
struct PendingProviderRequest {
    request_key: String,
    provider_request_id: String,
    method: String,
    request_id: Value,
    params: Value,
}

#[derive(Clone)]
struct PauseRequestResponder {
    pending: PendingPauseRequests,
    outbound: mpsc::UnboundedSender<String>,
    runtime: BridgeRuntimeSink,
}

#[derive(Debug, Clone)]
struct ResolvedBridgePaths {
    state_file: PathBuf,
    log_file: PathBuf,
}

#[derive(Debug, Default)]
struct CodexRuntimeTracker {
    /// Provider-assigned turn id. May be absent even while a turn is in progress:
    /// `turn/started` assigns id and status independently, so a partial
    /// notification yields `active_turn_id: None` with an in-progress status.
    /// Stall detection therefore keys off `turn_epoch`, never this field.
    active_turn_id: Option<String>,
    /// Local monotonic turn identity. Present whenever the bridge believes a turn
    /// is running, regardless of whether the provider supplied an id.
    turn_epoch: Option<u64>,
    next_turn_epoch: u64,
    active_turn_started_at: Option<Instant>,
    last_provider_progress_at: Option<Instant>,
    stall_episode: Option<StallEpisode>,
    last_keepalive_at: Option<Instant>,
    last_rollout_len: Option<u64>,
    attention_state: Option<CodexAttentionState>,
    active_items: BTreeMap<String, ActiveCodexItem>,
    next_item_sequence: u64,
    /// The `contextCompaction` item Codex has started and not completed: the
    /// turn waits on a summary, so the phase is compacting.
    compaction_item: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallTrigger {
    /// Silence corroborated by an owned command subprocess in `T`/`Z`.
    StoppedProcess,
    /// Silence long enough to outlast any legitimate quiet command.
    ProlongedSilence,
}

impl StallTrigger {
    fn as_str(self) -> &'static str {
        match self {
            StallTrigger::StoppedProcess => "stopped_process",
            StallTrigger::ProlongedSilence => "prolonged_silence",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StallEpisode {
    turn_epoch: u64,
    trigger: StallTrigger,
    silent_ms: u64,
    oldest_item: Option<ActiveCodexItem>,
    oldest_item_id: Option<String>,
    stopped_process: Option<StoppedProcessFact>,
}

/// An owned subprocess found stopped or zombied while a command was in flight.
/// Ownership is established by exact app-server identity plus either descent or
/// membership in the app-server's recorded process group — the incident's wedged
/// shell had been reparented to PID 1, so descent alone would have missed it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoppedProcessFact {
    pid: u32,
    ppid: u32,
    pgid: i32,
    stat: String,
    command: String,
    matched_by: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexAttentionState {
    Approval { tool_name: Option<String> },
    UserInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveCodexItem {
    item_type: String,
    tool_name: Option<String>,
    sequence: u64,
    started_at: Instant,
    last_event_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BridgeRuntimeUpdate {
    Phase {
        phase: &'static str,
        tool_name: Option<String>,
    },
    Progress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadSubscriptionStatus {
    WaitingForThread,
    WaitingForTurn,
    WaitingForRollout,
    ReadyToSubscribe,
    Subscribing,
    Retrying,
    Subscribed,
    Failed,
    ProviderThreadSwitched,
}

impl ThreadSubscriptionStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForThread => "waiting_for_thread",
            Self::WaitingForTurn => "waiting_for_turn",
            Self::WaitingForRollout => "waiting_for_rollout",
            Self::ReadyToSubscribe => "ready_to_subscribe",
            Self::Subscribing => "subscribing",
            Self::Retrying => "retrying",
            Self::Subscribed => "subscribed",
            Self::Failed => "failed",
            Self::ProviderThreadSwitched => PROVIDER_THREAD_SWITCHED_REASON,
        }
    }
}

#[derive(Debug)]
enum IpcCommand {
    TurnStart {
        text: String,
        thread_id: String,
        attachments: Vec<crate::codex_attachments::AttachmentRef>,
        reply: oneshot::Sender<Result<Value>>,
    },
    /// Mid-turn steer routed through the daemon's persistent app-server
    /// connection. Lets the backend avoid a per-call WS connect +
    /// initialize_client handshake that we measured at tens of ms on
    /// localhost (much worse over network).
    Steer {
        text: String,
        thread_id: String,
        expected_turn_id: String,
        attachments: Vec<crate::codex_attachments::AttachmentRef>,
        reply: oneshot::Sender<Result<Value>>,
    },
    Stop {
        terminal_reason: String,
        terminal_reason_raw: Option<String>,
        reply: oneshot::Sender<Result<Value>>,
        ack_rx: oneshot::Receiver<()>,
    },
    Detach {
        reply: oneshot::Sender<Result<Value>>,
    },
    Attach {
        owner_pid: u32,
        reply: oneshot::Sender<Result<Value>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BridgeFollowup {
    SubscribeThread {
        thread_id: String,
        thread_path: Option<String>,
    },
    InspectThread {
        thread_id: String,
    },
}

fn validate_thread_start_contract(
    launch_mode: BridgeLaunchMode,
    create_initial_thread: bool,
    resume_thread_id: Option<&str>,
    resume_thread_path: Option<&str>,
) -> Result<()> {
    if create_initial_thread && resume_thread_id.is_some() {
        bail!("create_initial_thread cannot be combined with resume_thread_id");
    }
    if resume_thread_path.is_some() && resume_thread_id.is_none() {
        bail!("resume_thread_path requires resume_thread_id");
    }
    if launch_mode == BridgeLaunchMode::Tui && create_initial_thread {
        bail!("create_initial_thread requires detached-ui launch mode");
    }
    if launch_mode == BridgeLaunchMode::DetachedUi
        && !create_initial_thread
        && resume_thread_id.is_none()
    {
        bail!("detached-ui launch mode requires create_initial_thread or resume_thread_id");
    }
    Ok(())
}

const TERMINAL_REASON_BRIDGE_STOP: &str = "bridge_stop";
const TERMINAL_REASON_USER_CLOSED: &str = "user_closed";
const TERMINAL_REASON_PROVIDER_EXIT: &str = "provider_exit";
const TERMINAL_REASON_PROCESS_GONE: &str = "process_gone";
const TERMINAL_REASON_OWNER_GONE: &str = crate::codex_bridge_ownership::TERMINAL_REASON_OWNER_GONE;
const TERMINAL_REASON_PROVIDER_SIGNAL: &str = "provider_signal";
const TERMINAL_REASON_TERMINAL_CLOSED: &str =
    crate::managed_terminal::TERMINAL_REASON_TERMINAL_CLOSED;
const TERMINAL_REASON_UNKNOWN: &str = "unknown";
const FAILURE_PROVIDER_TRANSPORT_LOST: &str = "provider_transport_lost";

/// Maps a terminal reason onto the shared vocabulary (`user_closed`,
/// `bridge_stop`, `provider_exit`, `process_gone`, `owner_gone`,
/// `provider_signal` for compatibility, `unknown`). An unrecognized value
/// becomes `unknown` and the raw text is kept (`raw_bridge_terminal_reason`).
/// It must never be rewritten to `bridge_stop`: in the 2026-08-02 Codex
/// crash a wrapper's `clean_tui_exit` was silently turned into `bridge_stop`,
/// so the timeline could not tell provider death from a requested exit.
fn normalize_bridge_terminal_reason(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(TERMINAL_REASON_BRIDGE_STOP) => TERMINAL_REASON_BRIDGE_STOP.to_string(),
        Some(TERMINAL_REASON_USER_CLOSED) => TERMINAL_REASON_USER_CLOSED.to_string(),
        Some(TERMINAL_REASON_PROVIDER_EXIT) => TERMINAL_REASON_PROVIDER_EXIT.to_string(),
        Some(TERMINAL_REASON_PROCESS_GONE) => TERMINAL_REASON_PROCESS_GONE.to_string(),
        Some(TERMINAL_REASON_OWNER_GONE) => TERMINAL_REASON_OWNER_GONE.to_string(),
        Some(TERMINAL_REASON_PROVIDER_SIGNAL) => TERMINAL_REASON_PROVIDER_SIGNAL.to_string(),
        Some(TERMINAL_REASON_TERMINAL_CLOSED) => TERMINAL_REASON_TERMINAL_CLOSED.to_string(),
        Some(_) => TERMINAL_REASON_UNKNOWN.to_string(),
        None => TERMINAL_REASON_BRIDGE_STOP.to_string(),
    }
}

fn raw_bridge_terminal_reason(value: Option<&str>) -> Option<String> {
    let value = value.map(str::trim).filter(|reason| !reason.is_empty())?;
    (normalize_bridge_terminal_reason(Some(value)) == TERMINAL_REASON_UNKNOWN)
        .then(|| value.to_string())
}

fn ipc_socket_path(state_file: &Path) -> PathBuf {
    state_file.with_extension("sock")
}

/// Spawn a Unix socket listener that accepts IPC commands from bridge helpers.
/// Each connection reads a single JSON line and forwards it as an `IpcCommand`
/// to the daemon loop, then writes back the JSON result.
#[cfg(unix)]
fn spawn_ipc_listener(
    sock_path: PathBuf,
    tx: mpsc::UnboundedSender<IpcCommand>,
    pause_responder: Option<PauseRequestResponder>,
) -> Result<tokio::task::JoinHandle<()>> {
    // Whoever can connect can approve Codex's prompts: owner-only socket in
    // an owner-only directory, replacing any stale socket.
    let listener = crate::config::bind_private_socket(&sock_path)
        .with_context(|| format!("binding IPC socket at {}", sock_path.display()))?;

    Ok(tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[codex-bridge] ipc accept error: {e}");
                    continue;
                }
            };
            let tx = tx.clone();
            let pause_responder = pause_responder.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_ipc_connection(stream, tx, pause_responder).await {
                    eprintln!("[codex-bridge] ipc connection error: {e}");
                }
            });
        }
    }))
}

#[cfg(unix)]
async fn handle_ipc_connection(
    mut stream: tokio::net::UnixStream,
    tx: mpsc::UnboundedSender<IpcCommand>,
    pause_responder: Option<PauseRequestResponder>,
) -> Result<()> {
    let read = read_ipc_request(&mut stream).await;
    let request: Value = match read
        .and_then(|buf| serde_json::from_slice(&buf).context("parsing IPC request JSON"))
    {
        Ok(request) => request,
        Err(e) => {
            // The client is waiting on a line of JSON. Dropping the
            // connection here reads to the caller as "the message vanished",
            // so answer with the reason before closing.
            let reported = anyhow!("{e:#}");
            write_ipc_result(&mut stream, Err(reported)).await?;
            return Err(e);
        }
    };
    if request.get("kind").and_then(Value::as_str) == Some("pause_response") {
        let responder = pause_responder.context("pause response IPC is not enabled")?;
        let result = responder.respond(request).await;
        write_ipc_result(&mut stream, result).await?;
        return Ok(());
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    let mut command_ack_tx: Option<oneshot::Sender<()>> = None;
    let command = match request.get("kind").and_then(Value::as_str) {
        Some("stop") => {
            let (ack_tx, ack_rx) = oneshot::channel();
            command_ack_tx = Some(ack_tx);
            IpcCommand::Stop {
                terminal_reason: normalize_bridge_terminal_reason(
                    request.get("reason").and_then(Value::as_str),
                ),
                terminal_reason_raw: request
                    .get("raw_reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_string),
                reply: reply_tx,
                ack_rx,
            }
        }
        Some("detach") => IpcCommand::Detach { reply: reply_tx },
        Some("attach") => IpcCommand::Attach {
            owner_pid: request
                .get("owner_pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .context("IPC attach request missing valid owner_pid")?,
            reply: reply_tx,
        },
        Some("steer") => {
            let text = request
                .get("text")
                .and_then(Value::as_str)
                .context("IPC steer request missing 'text'")?
                .to_string();
            let thread_id = request
                .get("thread_id")
                .and_then(Value::as_str)
                .context("IPC steer request missing 'thread_id'")?
                .to_string();
            let expected_turn_id = request
                .get("expected_turn_id")
                .and_then(Value::as_str)
                .context("IPC steer request missing 'expected_turn_id'")?
                .to_string();
            let attachments = crate::codex_attachments::parse_attachments(&request)
                .context("IPC steer request has invalid attachments")?;
            IpcCommand::Steer {
                text,
                thread_id,
                expected_turn_id,
                attachments,
                reply: reply_tx,
            }
        }
        _ => {
            let text = request
                .get("text")
                .and_then(Value::as_str)
                .context("IPC request missing 'text'")?
                .to_string();
            let thread_id = request
                .get("thread_id")
                .and_then(Value::as_str)
                .context("IPC request missing 'thread_id'")?
                .to_string();
            let attachments = crate::codex_attachments::parse_attachments(&request)
                .context("IPC turn/start request has invalid attachments")?;
            IpcCommand::TurnStart {
                text,
                thread_id,
                attachments,
                reply: reply_tx,
            }
        }
    };
    if tx.send(command).is_err() {
        if request.get("kind").and_then(Value::as_str) == Some("stop") {
            write_ipc_result(&mut stream, Ok(json!({}))).await?;
            if let Some(ack_tx) = command_ack_tx {
                let _ = ack_tx.send(());
            }
            return Ok(());
        }
        let reported = anyhow!("daemon event loop closed");
        write_ipc_result(&mut stream, Err(reported)).await?;
        return Ok(());
    }

    let result = reply_rx
        .await
        .map_err(|_| anyhow!("daemon dropped reply channel"))?;

    let write_res = write_ipc_result(&mut stream, result).await;
    if let Some(ack_tx) = command_ack_tx {
        let _ = ack_tx.send(());
    }
    write_res?;
    Ok(())
}

/// Upper bound on one IPC request line.
///
/// The old bound was an 8 KiB fixed buffer, which a long steer message
/// exceeded without the sender ever learning why. Attachments travel as
/// references (`codex_attachments::parse_attachments`), not inline blobs, so
/// the payload is essentially the message text; 1 MiB is far past any real
/// one while still refusing to buffer without limit for a local peer.
#[cfg(unix)]
const MAX_IPC_REQUEST_BYTES: usize = 1024 * 1024;

#[cfg(unix)]
async fn read_ipc_response(stream: tokio::net::UnixStream) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    stream
        .take(MAX_IPC_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .await?;
    anyhow::ensure!(
        buf.len() <= MAX_IPC_REQUEST_BYTES,
        "IPC response exceeds size limit"
    );
    Ok(buf)
}

/// Read one newline-terminated (or EOF-terminated) IPC request.
#[cfg(unix)]
async fn read_ipc_request(stream: &mut tokio::net::UnixStream) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_IPC_REQUEST_BYTES {
            bail!(
                "IPC request exceeds the {MAX_IPC_REQUEST_BYTES} byte limit ({} bytes read)",
                buf.len()
            );
        }
        if chunk[..n].contains(&b'\n') {
            break;
        }
    }
    Ok(buf)
}

#[cfg(unix)]
async fn write_ipc_result(
    stream: &mut tokio::net::UnixStream,
    result: Result<Value>,
) -> Result<()> {
    let response = match result {
        Ok(value) => match value {
            Value::Object(mut object) => {
                object.insert("ok".to_string(), Value::Bool(true));
                Value::Object(object)
            }
            other => json!({
                "ok": true,
                "result": other,
            }),
        },
        Err(e) => json!({
            "ok": false,
            "error": format!("{e:#}"),
        }),
    };
    let mut resp_bytes = serde_json::to_vec(&response)?;
    resp_bytes.push(b'\n');
    stream.write_all(&resp_bytes).await?;
    stream.shutdown().await?;
    Ok(())
}

pub async fn cmd_codex_bridge_start(mut config: BridgeStartConfig) -> Result<BridgeStartSummary> {
    if config.session_id.trim().is_empty() {
        bail!("session_id must not be empty");
    }
    if uuid::Uuid::parse_str(&config.session_id).is_err() {
        bail!(
            "session_id must be a valid UUID, got: {}",
            config.session_id
        );
    }
    if config.cwd.as_os_str().is_empty() || !config.cwd.is_dir() {
        bail!("cwd does not exist: {}", config.cwd.display());
    }
    let resume_thread_id = normalize_optional_string(config.resume_thread_id.clone());
    let resume_thread_path = normalize_optional_string(config.resume_thread_path.clone());
    validate_thread_start_contract(
        config.launch_mode,
        config.create_initial_thread,
        resume_thread_id.as_deref(),
        resume_thread_path.as_deref(),
    )?;

    let paths = resolve_bridge_paths(
        config.state_root.as_deref(),
        &config.session_id,
        config.log_file.as_deref(),
    )?;
    if let Some(parent) = paths.state_file.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = paths.log_file.parent() {
        fs::create_dir_all(parent)?;
    }

    let run_id = config
        .run_id
        .take()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    Uuid::parse_str(&run_id).context("invalid --run-id")?;
    let connection_id = Uuid::new_v4().to_string();
    let lease_generation = Uuid::new_v4().to_string();

    let current_exe =
        std::env::current_exe().context("resolving current executable for codex-bridge start")?;
    let stdout = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_file)
        .with_context(|| format!("opening {}", paths.log_file.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("cloning {}", paths.log_file.display()))?;

    let mut child = std::process::Command::new(&current_exe);
    child
        .arg("codex-bridge")
        .arg("run")
        .arg("--session-id")
        .arg(&config.session_id)
        .arg("--cwd")
        .arg(&config.cwd)
        .arg("--url")
        .arg(&config.api_url)
        .arg("--codex-bin")
        .arg(&config.codex_bin)
        .arg("--state-file")
        .arg(&paths.state_file)
        .arg("--log-file")
        .arg(&paths.log_file)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .stdin(Stdio::null())
        .env(CODEX_BRIDGE_TOKEN_ENV, &config.api_token);
    child
        .arg("--run-id")
        .arg(&run_id)
        .arg("--connection-id")
        .arg(&connection_id)
        .arg("--lease-generation")
        .arg(&lease_generation);
    if let Some(longhouse_home) = config.longhouse_home.as_deref() {
        child.arg("--longhouse-home").arg(longhouse_home);
    }
    if let Some(policy) = config.approval_policy.as_deref() {
        child.arg("--approval-policy").arg(policy);
    }
    if let Some(sandbox) = config.sandbox.as_deref() {
        child.arg("--sandbox").arg(sandbox);
    }
    if let Some(model) = config.model.as_deref() {
        child.arg("--model").arg(model);
    }
    if let Some(effort) = config.model_reasoning_effort.as_deref() {
        child.arg("--model-reasoning-effort").arg(effort);
    }
    if let Some(machine_name) = config.machine_name.as_deref() {
        child.arg("--machine-name").arg(machine_name);
    }
    if config.auto_approve {
        child.arg("--auto-approve");
    }
    if config.hold_user_input_requests {
        child.arg("--hold-user-input-requests");
    }
    if config.hold_permission_requests {
        child.arg("--hold-permission-requests");
    }
    if config.create_initial_thread {
        child.arg("--create-initial-thread");
    }
    if let Some(thread_id) = resume_thread_id.as_deref() {
        child.arg("--resume-thread-id").arg(thread_id);
    }
    if let Some(thread_path) = resume_thread_path.as_deref() {
        child.arg("--resume-thread-path").arg(thread_path);
    }
    if config.launch_mode != BridgeLaunchMode::Tui {
        child
            .arg("--launch-mode")
            .arg(config.launch_mode.cli_value());
    }
    // The daemon outlives this `start` process, so ownership must name the CLI
    // wrapper that is waiting on the TUI, never this short-lived launcher.
    if let Some(owner_pid) = config.owner_pid {
        child.arg("--owner-pid").arg(owner_pid.to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        unsafe {
            child.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut daemon = Command::from(child).spawn().with_context(|| {
        format!(
            "spawning detached codex bridge from {}",
            current_exe.display()
        )
    })?;
    let daemon_pid = daemon
        .id()
        .context("spawned Codex bridge has no process identity")?;
    let mut startup_group_evidence = StartupGroupEvidence::default();

    let deadline = Instant::now() + Duration::from_secs(config.start_timeout_secs.max(1));
    loop {
        // Capture the app-server identity while the bridge is still the
        // process-tree root. Once try_wait reaps the bridge, a later lineage
        // scan cannot distinguish "no app-server" from "lost the root".
        if daemon.id().is_some() {
            retain_startup_app_server_groups(
                &mut startup_group_evidence,
                daemon_pid,
                &config.codex_bin,
            );
        }
        if Instant::now() >= deadline {
            let log_tail = read_log_tail(&paths.log_file, 4000);
            let error = anyhow!(
                "timed out waiting for codex bridge to become ready (state_file={} log_tail={})",
                paths.state_file.display(),
                log_tail
            );
            return Err(startup_failure(
                &mut daemon,
                daemon_pid,
                &paths,
                &config,
                &run_id,
                &connection_id,
                &lease_generation,
                &startup_group_evidence,
                error,
            )
            .await);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let state = match read_state_file(&paths.state_file) {
            Ok(state) => state,
            Err(_) => continue,
        };
        if state.pid != daemon_pid
            || state.run_id.as_deref() != Some(run_id.as_str())
            || state.connection_id.as_deref() != Some(connection_id.as_str())
            || state.lease_generation.as_deref() != Some(lease_generation.as_str())
        {
            continue;
        }
        if state.status == "ready" {
            let ws_url = match state
                .ws_url
                .clone()
                .context("bridge marked ready without ws_url")
            {
                Ok(ws_url) => ws_url,
                Err(error) => {
                    return Err(startup_failure(
                        &mut daemon,
                        daemon_pid,
                        &paths,
                        &config,
                        &run_id,
                        &connection_id,
                        &lease_generation,
                        &startup_group_evidence,
                        error,
                    )
                    .await);
                }
            };
            let ws_auth_token = match state
                .ws_auth_token
                .clone()
                .context("bridge marked ready without ws_auth_token")
            {
                Ok(ws_auth_token) => ws_auth_token,
                Err(error) => {
                    return Err(startup_failure(
                        &mut daemon,
                        daemon_pid,
                        &paths,
                        &config,
                        &run_id,
                        &connection_id,
                        &lease_generation,
                        &startup_group_evidence,
                        error,
                    )
                    .await);
                }
            };
            return Ok(BridgeStartSummary {
                session_id: state.session_id,
                state_file: paths.state_file.display().to_string(),
                log_file: paths.log_file.display().to_string(),
                pid: state.pid,
                ws_url,
                ws_auth_token,
                thread_id: state.thread_id.clone(),
                thread_path: state.thread_path,
            });
        }
        if state.status == "error" {
            let log_tail = read_log_tail(&paths.log_file, 4000);
            let error = anyhow!(
                "codex bridge failed to start: {} (log_tail={})",
                state
                    .last_error
                    .unwrap_or_else(|| "unknown bridge startup error".to_string()),
                log_tail
            );
            return Err(startup_failure(
                &mut daemon,
                daemon_pid,
                &paths,
                &config,
                &run_id,
                &connection_id,
                &lease_generation,
                &startup_group_evidence,
                error,
            )
            .await);
        }
        if let Some(status) = daemon.try_wait()? {
            let log_tail = read_log_tail(&paths.log_file, 4000);
            let error = anyhow!(
                "codex bridge exited before becoming ready (status={} state_file={} log_tail={})",
                status,
                paths.state_file.display(),
                log_tail
            );
            return Err(startup_failure(
                &mut daemon,
                daemon_pid,
                &paths,
                &config,
                &run_id,
                &connection_id,
                &lease_generation,
                &startup_group_evidence,
                error,
            )
            .await);
        }
    }
}

#[derive(Debug, Clone)]
struct StartupOwnedProcess {
    pid: u32,
    process_start_time: String,
}

#[derive(Debug, Clone)]
struct StartupOwnedGroup {
    leader_pid: u32,
    pgid: i32,
    process_start_time: String,
    member_processes: Vec<StartupOwnedProcess>,
}

#[derive(Debug, Default, Clone)]
struct StartupGroupEvidence {
    groups: BTreeMap<i32, StartupOwnedGroup>,
}

#[derive(Debug)]
enum StartupAppServerGroupScan {
    RootPresent(BTreeMap<i32, StartupOwnedGroup>),
    RootAbsent,
}

fn codex_app_server_command(command: &str, codex_bin: &str) -> bool {
    let expected_basename = Path::new(codex_bin)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("codex");
    crate::process_identity::command_contains_basename(command, expected_basename)
        && command.split_whitespace().any(|part| part == "app-server")
}

fn startup_state_matches(
    state: &BridgeStateFile,
    config: &BridgeStartConfig,
    daemon_pid: u32,
    run_id: &str,
    connection_id: &str,
    lease_generation: &str,
) -> bool {
    state.session_id == config.session_id
        && state.pid == daemon_pid
        && state.run_id.as_deref() == Some(run_id)
        && state.connection_id.as_deref() == Some(connection_id)
        && state.lease_generation.as_deref() == Some(lease_generation)
}

fn app_server_group_from_state(
    state: &BridgeStateFile,
    codex_bin: &str,
) -> Result<Option<StartupOwnedGroup>> {
    if state.app_server_pid.is_none() && state.app_server_pgid.is_none() {
        return Ok(None);
    }
    let leader_pid = state
        .app_server_pid
        .context("startup state recorded an app-server pgid without a pid")?;
    let pgid = state
        .app_server_pgid
        .context("startup state recorded an app-server pid without a pgid")?;
    let Some(expected_pgid) = i32::try_from(leader_pid).ok() else {
        bail!("startup state recorded an app-server pid outside process-group range");
    };
    if pgid <= 0 || pgid != expected_pgid {
        bail!(
            "startup state recorded invalid app-server process group {} for leader {}",
            pgid,
            leader_pid
        );
    }
    let process_start_time = state
        .app_server_process_start_time
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .context("startup state recorded an app-server without process identity")?;
    let mut group = StartupOwnedGroup {
        leader_pid,
        pgid,
        process_start_time: process_start_time.to_string(),
        member_processes: vec![StartupOwnedProcess {
            pid: leader_pid,
            process_start_time: process_start_time.to_string(),
        }],
    };
    let leader_is_current = match crate::process_identity::inspect_process_fact(leader_pid) {
        crate::process_identity::ProcessFactLookup::Present(fact) => {
            crate::process_identity::lstart_matches_recorded(&fact, process_start_time)
                && codex_app_server_command(&fact.command, codex_bin)
                && crate::process_group::leader_group_for(leader_pid) == Some(pgid)
        }
        crate::process_identity::ProcessFactLookup::Absent => false,
        crate::process_identity::ProcessFactLookup::Unavailable => {
            bail!(
                "process identity inspection for startup app-server leader {} was unavailable",
                leader_pid
            );
        }
    };
    if leader_is_current {
        let entries = crate::process_identity::try_collect_process_lineage()
            .context("process-lineage inspection was unavailable while reading startup state")?;
        let members = entries.iter().filter(|entry| entry.pgid == pgid);
        group.member_processes = collect_startup_group_member_identities(members)?;
        if !group.member_processes.iter().any(|member| {
            member.pid == leader_pid && member.process_start_time == process_start_time
        }) {
            group.member_processes.push(StartupOwnedProcess {
                pid: leader_pid,
                process_start_time: process_start_time.to_string(),
            });
        }
    }
    Ok(Some(group))
}

fn collect_startup_group_member_identities<'a, I>(entries: I) -> Result<Vec<StartupOwnedProcess>>
where
    I: IntoIterator<Item = &'a crate::process_identity::ProcessLineage>,
{
    let mut members = Vec::new();
    for entry in entries {
        match crate::process_identity::inspect_process_fact(entry.pid) {
            crate::process_identity::ProcessFactLookup::Present(fact) => {
                let process_start_time = fact.lstart.trim();
                if process_start_time.is_empty() {
                    bail!(
                        "process identity for startup app-server member {} was unavailable",
                        entry.pid
                    );
                }
                members.push(StartupOwnedProcess {
                    pid: entry.pid,
                    process_start_time: process_start_time.to_string(),
                });
            }
            crate::process_identity::ProcessFactLookup::Absent => {}
            crate::process_identity::ProcessFactLookup::Unavailable => {
                bail!(
                    "process identity inspection for startup app-server member {} was unavailable",
                    entry.pid
                );
            }
        }
    }
    Ok(members)
}

fn collect_startup_group_members(
    entries: &[crate::process_identity::ProcessLineage],
    daemon_pid: u32,
    pgid: i32,
) -> Result<Vec<StartupOwnedProcess>> {
    let members = crate::process_identity::owned_processes(entries, daemon_pid, Some(pgid))
        .into_iter()
        .filter(|(entry, _)| entry.pgid == pgid)
        .map(|(entry, _)| entry);
    collect_startup_group_member_identities(members)
}

/// Find the app-server group while the bridge is still the process-tree root.
/// This covers the pre-readiness window before the bridge has published the
/// app-server pid and pgid into its state file.
fn collect_startup_app_server_groups(
    daemon_pid: u32,
    codex_bin: &str,
) -> Result<StartupAppServerGroupScan> {
    let entries = crate::process_identity::try_collect_process_lineage()
        .context("process-lineage inspection was unavailable during Codex startup cleanup")?;
    if !entries.iter().any(|entry| entry.pid == daemon_pid) {
        return Ok(StartupAppServerGroupScan::RootAbsent);
    }

    let owned = crate::process_identity::owned_processes(&entries, daemon_pid, None);
    let mut groups = BTreeMap::new();
    for (entry, _) in owned.into_iter().filter(|(entry, _)| {
        entry.pgid > 0
            && i32::try_from(entry.pid).ok() == Some(entry.pgid)
            && codex_app_server_command(&entry.command, codex_bin)
    }) {
        if groups.contains_key(&entry.pgid) {
            continue;
        }
        let fact = match crate::process_identity::inspect_process_fact(entry.pid) {
            crate::process_identity::ProcessFactLookup::Present(fact) => fact,
            crate::process_identity::ProcessFactLookup::Absent => continue,
            crate::process_identity::ProcessFactLookup::Unavailable => {
                bail!(
                    "process identity inspection for startup app-server leader {} was unavailable",
                    entry.pid
                );
            }
        };
        if fact.lstart.trim().is_empty()
            || !codex_app_server_command(&fact.command, codex_bin)
            || crate::process_group::leader_group_for(entry.pid) != Some(entry.pgid)
        {
            continue;
        }
        let member_processes = collect_startup_group_members(&entries, daemon_pid, entry.pgid)?;
        groups.insert(
            entry.pgid,
            StartupOwnedGroup {
                leader_pid: entry.pid,
                pgid: entry.pgid,
                process_start_time: fact.lstart,
                member_processes,
            },
        );
    }
    Ok(StartupAppServerGroupScan::RootPresent(groups))
}

fn retain_startup_app_server_groups(
    evidence: &mut StartupGroupEvidence,
    daemon_pid: u32,
    codex_bin: &str,
) {
    let Ok(StartupAppServerGroupScan::RootPresent(groups)) =
        collect_startup_app_server_groups(daemon_pid, codex_bin)
    else {
        return;
    };
    for (pgid, group) in groups {
        match evidence.groups.entry(pgid) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(group);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                for member in group.member_processes {
                    if !existing.member_processes.iter().any(|known| {
                        known.pid == member.pid
                            && known.process_start_time == member.process_start_time
                    }) {
                        existing.member_processes.push(member);
                    }
                }
            }
        }
    }
}

fn startup_group_is_still_owned(group: &StartupOwnedGroup, codex_bin: &str) -> Result<bool> {
    match crate::process_identity::inspect_process_fact(group.leader_pid) {
        crate::process_identity::ProcessFactLookup::Present(fact)
            if crate::process_identity::lstart_matches_recorded(
                &fact,
                &group.process_start_time,
            ) && codex_app_server_command(&fact.command, codex_bin)
                && crate::process_group::leader_group_for(group.leader_pid) == Some(group.pgid) =>
        {
            return Ok(true);
        }
        crate::process_identity::ProcessFactLookup::Unavailable => {
            bail!(
                "process identity inspection for startup app-server leader {} was unavailable",
                group.leader_pid
            );
        }
        _ => {}
    }

    let entries = crate::process_identity::try_collect_process_lineage().context(
        "process-lineage inspection was unavailable while checking startup app-server ownership",
    )?;
    let live_group_members: Vec<_> = entries
        .iter()
        .filter(|entry| entry.pgid == group.pgid)
        .collect();
    if live_group_members.is_empty() {
        if crate::process_group::group_is_alive(group.pgid) {
            bail!(
                "startup app-server process group {} is live but its lineage was unavailable",
                group.pgid
            );
        }
        return Ok(false);
    }

    for member in &group.member_processes {
        if !live_group_members
            .iter()
            .any(|entry| entry.pid == member.pid)
        {
            continue;
        }
        match crate::process_identity::inspect_process_fact(member.pid) {
            crate::process_identity::ProcessFactLookup::Present(fact)
                if crate::process_identity::lstart_matches_recorded(
                    &fact,
                    &member.process_start_time,
                ) =>
            {
                return Ok(true);
            }
            crate::process_identity::ProcessFactLookup::Unavailable => {
                bail!(
                    "process identity inspection for startup app-server member {} was unavailable",
                    member.pid
                );
            }
            _ => {}
        }
    }

    bail!(
        "startup app-server process group {} has live members but no retained matching process identity",
        group.pgid
    )
}

async fn cleanup_failed_bridge_start(
    daemon: &mut Child,
    daemon_pid: u32,
    paths: &ResolvedBridgePaths,
    config: &BridgeStartConfig,
    run_id: &str,
    connection_id: &str,
    lease_generation: &str,
    startup_group_evidence: &StartupGroupEvidence,
) -> Result<()> {
    let current_state = read_state_file(&paths.state_file).ok().filter(|state| {
        startup_state_matches(
            state,
            config,
            daemon_pid,
            run_id,
            connection_id,
            lease_generation,
        )
    });
    let mut app_server_groups = startup_group_evidence.groups.clone();
    let mut failures = Vec::new();
    if daemon.id().is_some() {
        match collect_startup_app_server_groups(daemon_pid, &config.codex_bin) {
            Ok(StartupAppServerGroupScan::RootPresent(groups)) => {
                for (pgid, group) in groups {
                    app_server_groups.insert(pgid, group);
                }
            }
            Ok(StartupAppServerGroupScan::RootAbsent) if app_server_groups.is_empty() => {
                failures.push(
                    "bridge root disappeared before startup app-server ownership was captured"
                        .to_string(),
                );
            }
            Ok(StartupAppServerGroupScan::RootAbsent) => {}
            Err(error) => failures.push(format!(
                "startup app-server ownership inspection failed: {error:#}"
            )),
        }
    } else if app_server_groups.is_empty() {
        failures.push(
            "bridge root was reaped before startup app-server ownership was captured".to_string(),
        );
    }
    if let Some(state) = current_state.as_ref() {
        let state_group_pgid = state.app_server_pgid;
        if state_group_pgid.is_none_or(|pgid| !app_server_groups.contains_key(&pgid)) {
            match app_server_group_from_state(state, &config.codex_bin) {
                Ok(Some(group)) => {
                    app_server_groups.entry(group.pgid).or_insert(group);
                }
                Ok(None) => {}
                Err(error) => failures.push(format!(
                    "startup state app-server ownership inspection failed: {error:#}"
                )),
            }
        }
    }

    // If try_wait already reaped the bridge, its old pid is no longer a safe
    // process-group authority. Passing it here could target an unrelated group
    // after pid reuse; an absent Child id means "reap only", not "signal pid".
    let bridge_pgid = daemon.id().and_then(|pid| i32::try_from(pid).ok());
    let bridge_outcome = crate::process_group::shutdown_owned_child(
        daemon,
        bridge_pgid,
        CHILD_SHUTDOWN_GRACE_PERIOD,
    )
    .await;
    if !bridge_outcome.is_gone() {
        failures.push(format!(
            "bridge process group {} survived {}",
            daemon_pid,
            bridge_outcome.as_str()
        ));
    }

    // The app-server deliberately has a different process group from the
    // bridge. Retire it after the bridge is gone so startup failure cannot
    // trigger the bridge's normal child-exit publication path.
    for group in app_server_groups.values() {
        match startup_group_is_still_owned(group, &config.codex_bin) {
            Ok(false) => {}
            Ok(true) => {
                let outcome =
                    crate::process_group::shutdown_group(group.pgid, CHILD_SHUTDOWN_GRACE_PERIOD)
                        .await;
                if !outcome.is_gone() {
                    failures.push(format!(
                        "app-server process group {} survived {}",
                        group.pgid,
                        outcome.as_str()
                    ));
                }
            }
            Err(error) => failures.push(format!(
                "could not establish ownership of app-server process group {}: {error:#}",
                group.pgid
            )),
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join("; "))
    }
}

async fn startup_failure(
    daemon: &mut Child,
    daemon_pid: u32,
    paths: &ResolvedBridgePaths,
    config: &BridgeStartConfig,
    run_id: &str,
    connection_id: &str,
    lease_generation: &str,
    startup_group_evidence: &StartupGroupEvidence,
    error: anyhow::Error,
) -> anyhow::Error {
    match cleanup_failed_bridge_start(
        daemon,
        daemon_pid,
        paths,
        config,
        run_id,
        connection_id,
        lease_generation,
        startup_group_evidence,
    )
    .await
    {
        Ok(()) => error,
        Err(cleanup_error) => anyhow!("{error:#}; startup cleanup failed: {cleanup_error:#}"),
    }
}

pub async fn cmd_codex_bridge_run(config: BridgeRunConfig) -> Result<()> {
    let pid = std::process::id();
    let bridge_process_start_time = crate::turn_claims::process_start_time_for_pid(Some(pid));
    // Capture the wrapper's start time now, while it is certainly alive. Pids
    // are recycled; without this a later check could mistake an unrelated
    // process for a live owner and keep debris running forever.
    let owner_process_start_time = crate::turn_claims::process_start_time_for_pid(config.owner_pid);
    let resume_thread_id = normalize_optional_string(config.resume_thread_id.clone());
    let resume_thread_path = normalize_optional_string(config.resume_thread_path.clone());
    validate_thread_start_contract(
        config.launch_mode,
        config.create_initial_thread,
        resume_thread_id.as_deref(),
        resume_thread_path.as_deref(),
    )?;
    let (run_id, connection_id, lease_generation) = resolve_launch_identity(
        config.run_id.clone(),
        config.connection_id.clone(),
        config.lease_generation.clone(),
    )?;
    // The app-server owns the native thread even while no TUI is attached.
    let mut conversation = crate::conversation_lock::ConversationLock::acquire(
        &crate::config::get_longhouse_home()?,
        "codex",
        &config.session_id,
        resume_thread_id.as_deref(),
    )?;
    let initial_state = BridgeStateFile {
        schema_version: BRIDGE_STATE_SCHEMA_VERSION,
        session_id: config.session_id.clone(),
        run_id: Some(run_id),
        connection_id: Some(connection_id),
        lease_generation: Some(lease_generation),
        cwd: config.cwd.display().to_string(),
        codex_bin: config.codex_bin.clone(),
        launch_mode: Some(config.launch_mode.persisted_state_value().to_string()),
        ws_url: None,
        thread_id: resume_thread_id.clone(),
        thread_path: resume_thread_path.clone(),
        pid,
        bridge_process_start_time: bridge_process_start_time.clone(),
        app_server_pid: None,
        app_server_process_start_time: None,
        app_server_pgid: None,
        app_server_ws_url: None,
        status: "starting".to_string(),
        log_file: config.log_file.display().to_string(),
        active_turn_id: None,
        last_turn_status: None,
        last_error: None,
        thread_subscription_status: Some(
            if resume_thread_id.is_some() {
                ThreadSubscriptionStatus::WaitingForTurn
            } else {
                ThreadSubscriptionStatus::WaitingForThread
            }
            .as_str()
            .to_string(),
        ),
        thread_subscription_attempts: 0,
        thread_subscription_last_error: None,
        updated_at: Utc::now().to_rfc3339(),
        ..Default::default()
    };

    // Acquire an exclusive advisory lock on a sidecar file for the process
    // lifetime. The kernel releases the flock when this process exits (normal,
    // crash, or SIGKILL), so readers can use a non-blocking flock() probe as a
    // liveness test immune to PID reuse. A sidecar is used instead of the
    // state file itself because state writes go through atomic rename, which
    // would replace the inode and break the lock.
    if let Some(parent) = config.state_file.parent() {
        fs::create_dir_all(parent)?;
    }
    std::mem::forget(acquire_bridge_lock(&bridge_lock_path(&config.state_file)).await?);
    crate::codex_attachments::cleanup_session_tmpdir(&config.session_id);
    write_state_file(&config.state_file, &initial_state)?;

    let mut client = spawn_app_server_client(&config).await?;
    let app_server_process_start_time = match client.child_pid {
        Some(pid) => match capture_owned_child_start_time(pid).await {
            Some(start_time) => Some(start_time),
            None => {
                shutdown_child(&mut client).await?;
                bail!("could not capture Codex app-server process identity");
            }
        },
        None => {
            shutdown_child(&mut client).await?;
            bail!("Codex app-server did not expose a child pid");
        }
    };
    let ws_url = client.ws_url.clone();
    let ws_auth_token = client.ws_auth_token.clone();
    let mut starting_state = initial_state.clone();
    starting_state.ws_url = Some(ws_url.clone());
    starting_state.ws_auth_token = ws_auth_token.clone();
    starting_state.app_server_pid = client.child_pid;
    if let Err(error) = conversation.publish_owner(
        starting_state
            .run_id
            .as_deref()
            .context("missing Codex run")?,
        client.child_pid.context("missing app-server pid")?,
    ) {
        shutdown_child(&mut client).await?;
        return Err(error);
    }
    starting_state.app_server_process_start_time = app_server_process_start_time.clone();
    starting_state.app_server_pgid = client.child_pgid;
    starting_state.app_server_ws_url = client.child_ws_url.clone();
    write_state_file(&config.state_file, &starting_state)?;

    // Initialize the protocol handshake. Legacy TUI-attached startup creates
    // the thread later; prestart paths create it below.
    initialize_client(&mut client).await?;

    let mut startup_subscribed_thread_id: Option<String> = None;
    let mut startup_resume_response: Option<Value> = None;
    // A stock TUI invoked as `codex resume <thread> --remote <bridge>` must own
    // the single startup `thread/resume` request so it can hydrate its history.
    // Detached launches have no TUI, so the bridge keeps owning resume there.
    if let Some(thread_id) = resume_thread_id
        .clone()
        .filter(|_| !tui_owns_startup_resume(config.launch_mode, resume_thread_id.as_deref()))
    {
        match resume_startup_primary_thread_with_redirect(
            &mut client,
            &config,
            &mut starting_state,
            &thread_id,
            resume_thread_path.as_deref(),
        )
        .await
        {
            Ok((response, resumed_thread_id, resumed_thread_path)) => {
                let resume_thread = response.get("thread").cloned().unwrap_or(Value::Null);
                starting_state.thread_id =
                    extract_string(&resume_thread, &["id"]).or(Some(resumed_thread_id));
                starting_state.thread_path =
                    extract_string(&resume_thread, &["path"]).or(resumed_thread_path);
                starting_state.thread_subscription_status =
                    Some(ThreadSubscriptionStatus::Subscribed.as_str().to_string());
                startup_subscribed_thread_id = starting_state.thread_id.clone();
                write_state_file(&config.state_file, &starting_state)?;
                sync_thread_binding(
                    &config,
                    None,
                    starting_state.thread_path.as_deref(),
                    &config.session_id,
                );
                startup_resume_response = Some(response);
            }
            Err(err) => {
                starting_state.status = "error".to_string();
                starting_state.last_error = Some(format!("thread/resume failed: {err}"));
                let _ = write_state_file(&config.state_file, &starting_state);
                bail!("thread/resume failed in bridge: {err}");
            }
        }
    }

    // Initial thread creation path: create the thread ourselves so the session
    // is driveable before a visible TUI attaches.
    if config.create_initial_thread {
        let params = json!({
            "cwd": config.cwd.to_string_lossy(),
            "approvalPolicy": config.approval_policy,
            "sandbox": config.sandbox,
            "model": config.model,
        });
        match send_request(&mut client, "thread/start", params).await {
            Ok(response) => {
                let thread_id = response
                    .get("thread")
                    .and_then(|thread| thread.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if thread_id.as_deref().unwrap_or("").is_empty() {
                    starting_state.status = "error".to_string();
                    starting_state.last_error =
                        Some("thread/start did not return thread id".to_string());
                    let _ = write_state_file(&config.state_file, &starting_state);
                    bail!("thread/start did not return thread id");
                }
                let thread_path = response
                    .get("thread")
                    .and_then(|thread| thread.get("path"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                starting_state.thread_id = thread_id;
                starting_state.thread_path = thread_path;
                write_state_file(&config.state_file, &starting_state)?;
                sync_thread_binding(
                    &config,
                    None,
                    starting_state.thread_path.as_deref(),
                    &config.session_id,
                );
            }
            Err(err) => {
                starting_state.status = "error".to_string();
                starting_state.last_error = Some(format!("thread/start failed: {err}"));
                let _ = write_state_file(&config.state_file, &starting_state);
                bail!("thread/start failed in bridge: {err}");
            }
        }
    }

    if let Some(thread) = starting_state.thread_id.as_deref() {
        if let Err(error) = conversation.bind_native(thread) {
            shutdown_child(&mut client).await?;
            return Err(error);
        }
    }
    let initial_thread_id = starting_state.thread_id.clone();
    let initial_thread_path = starting_state.thread_path.clone();
    let initial_subscription_status = if startup_subscribed_thread_id.is_some() {
        ThreadSubscriptionStatus::Subscribed
    } else if initial_thread_id.is_some() {
        ThreadSubscriptionStatus::WaitingForTurn
    } else {
        ThreadSubscriptionStatus::WaitingForThread
    };

    let mut runtime_headers = HeaderMap::new();
    runtime_headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&format!(
            "longhouse-engine/{}",
            env!("LONGHOUSE_BUILD_VERSION")
        ))
        .context("invalid runtime user-agent header value")?,
    );
    let runtime_http = crate::runtime_http::client_builder()
        .default_headers(runtime_headers)
        .timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(4)
        .build()
        .context("building bridge runtime HTTP client")?;
    let (runtime_tx, runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
    let (live_runtime_tx, live_runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
    let runtime_worker_sink = BridgeRuntimeSink {
        http: runtime_http.clone(),
        api_url: config.api_url.clone(),
        api_token: config.api_token.clone(),
        session_id: config.session_id.clone(),
        run_id: initial_state.run_id.clone(),
        machine_name: config.machine_name.clone(),
        thread_id: initial_thread_id.clone(),
        local_db_path: None,
        runtime_tx: None,
        live_runtime_tx: None,
    };
    // Phase and pause records share this ordered worker. They are semantic
    // transitions, not replaceable snapshots: separating the phase lane can
    // make pause_request_still_pending arrive after its corresponding phase.
    let _runtime_worker = spawn_runtime_event_worker(runtime_worker_sink, runtime_rx);
    let live_runtime_worker_sink = BridgeRuntimeSink {
        http: runtime_http.clone(),
        api_url: config.api_url.clone(),
        api_token: config.api_token.clone(),
        session_id: config.session_id.clone(),
        run_id: initial_state.run_id.clone(),
        machine_name: config.machine_name.clone(),
        thread_id: initial_thread_id.clone(),
        local_db_path: None,
        runtime_tx: None,
        live_runtime_tx: None,
    };
    let _live_runtime_worker =
        spawn_live_runtime_event_worker(live_runtime_worker_sink, live_runtime_rx);

    let mut context = BridgeContext {
        conversation,
        state_file: config.state_file.clone(),
        state: BridgeStateFile {
            schema_version: BRIDGE_STATE_SCHEMA_VERSION,
            session_id: config.session_id.clone(),
            run_id: initial_state.run_id.clone(),
            connection_id: initial_state.connection_id.clone(),
            lease_generation: initial_state.lease_generation.clone(),
            cwd: config.cwd.display().to_string(),
            codex_bin: config.codex_bin.clone(),
            launch_mode: initial_state.launch_mode.clone(),
            ws_url: Some(ws_url.clone()),
            ws_auth_token: ws_auth_token.clone(),
            thread_id: initial_thread_id.clone(),
            thread_path: initial_thread_path.clone(),
            pid,
            bridge_process_start_time,
            owner_pid: config.owner_pid,
            owner_process_start_time: owner_process_start_time.clone(),
            app_server_pid: client.child_pid,
            app_server_process_start_time,
            app_server_pgid: client.child_pgid,
            app_server_ws_url: client.child_ws_url.clone(),
            status: "ready".to_string(),
            log_file: config.log_file.display().to_string(),
            active_turn_id: None,
            last_turn_status: None,
            last_error: None,
            thread_subscription_status: Some(initial_subscription_status.as_str().to_string()),
            thread_subscription_attempts: 0,
            thread_subscription_last_error: None,
            updated_at: Utc::now().to_rfc3339(),
            ..Default::default()
        },
        runtime: BridgeRuntimeSink {
            http: runtime_http,
            api_url: config.api_url.clone(),
            api_token: config.api_token.clone(),
            session_id: config.session_id.clone(),
            run_id: initial_state.run_id.clone(),
            machine_name: config.machine_name.clone(),
            thread_id: initial_thread_id,
            local_db_path: resolve_bridge_agent_db_path(config.longhouse_home.as_deref()).ok(),
            runtime_tx: Some(runtime_tx),
            live_runtime_tx: Some(live_runtime_tx),
        },
        last_progress_emit: None,
        live_transcript_seq: 0,
        live_transcript_item_seq: 0,
        live_transcript_item_id: None,
        live_transcript_item_hint: None,
        live_transcript_text: String::new(),
        live_kinds: LiveKindsState::default(),
        runtime_tracker: CodexRuntimeTracker::default(),
        subscribed_thread_id: startup_subscribed_thread_id,
        tui_owned_resume_pending: tui_owns_startup_resume(
            config.launch_mode,
            resume_thread_id.as_deref(),
        ),
        tui_owned_resume_deadline: tui_owns_startup_resume(
            config.launch_mode,
            resume_thread_id.as_deref(),
        )
        .then(|| Instant::now() + Duration::from_secs(TUI_OWNED_RESUME_TIMEOUT_SECS)),
        rejected_thread_ids: BTreeSet::new(),
        pending_pause_requests: Arc::new(Mutex::new(BTreeMap::new())),
    };
    // Bind the IPC control path before publishing ready. The launcher confirms
    // the Runtime Host transaction as soon as it observes this state; writing
    // ready first can therefore adopt a session whose bridge immediately dies
    // while creating its socket.
    let sock_path = ipc_socket_path(&context.state_file);
    let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IpcCommand>();
    // The ownership watcher stops this bridge through the same queue an
    // explicit `codex-bridge stop` uses, so there is exactly one teardown path.
    let ipc_self_tx = ipc_tx.clone();
    let pause_responder = PauseRequestResponder {
        pending: context.pending_pause_requests.clone(),
        outbound: websocket_outbound_sender(&client),
        runtime: context.runtime.clone(),
    };

    #[cfg(unix)]
    let _ipc_handle = spawn_ipc_listener(sock_path.clone(), ipc_tx, Some(pause_responder))?;

    // Cleanup socket on exit
    struct SocketCleanup(PathBuf);
    impl Drop for SocketCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _sock_guard = SocketCleanup(sock_path);

    // Mark ready so the CLI can read ws_url and launch the TUI. Prestart
    // launches already have a thread id; legacy TUI launches capture it later
    // from thread/started notifications.
    write_state_file(&context.state_file, &context.state)?;
    if let Some(response) = startup_resume_response.as_ref() {
        apply_thread_resume_snapshot(&config, &mut context, response).await?;
    }
    if config.create_initial_thread && context.state.thread_id.is_some() {
        let startup_phase = context.runtime_tracker.current_phase_update();
        emit_runtime_updates(&config, &mut context, vec![startup_phase]).await;
    }

    // Codex can spend minutes in model-only thinking without emitting any
    // item deltas. Refresh the live phase so Timeline does not decay to Ready.
    let mut runtime_keepalive =
        tokio::time::interval(Duration::from_millis(ACTIVE_PHASE_KEEPALIVE_MS));
    runtime_keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    runtime_keepalive.tick().await;
    // Ownership: a `tui` bridge outlives its terminal only while the launching
    // wrapper is still supervising. Once neither remains it is debris and must
    // end itself; nothing else can, because it is a setsid daemon with no
    // parent and no controlling TTY. See codex_bridge_ownership.
    let mut ownership_check =
        tokio::time::interval(crate::codex_bridge_ownership::OWNERSHIP_CHECK_INTERVAL);
    ownership_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ownership_check.tick().await;
    let mut ownership_watch = crate::codex_bridge_ownership::OwnershipWatch::new();
    let mut thread_subscribe_retry =
        tokio::time::interval(Duration::from_millis(THREAD_SUBSCRIBE_BACKGROUND_RETRY_MS));
    thread_subscribe_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    thread_subscribe_retry.tick().await;
    let mut app_server_exit_check =
        tokio::time::interval(Duration::from_millis(APP_SERVER_EXIT_CHECK_MS));
    app_server_exit_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    app_server_exit_check.tick().await;
    let mut provider_events_open = true;
    let mut teardown_outcome: Result<Value> = Ok(json!({}));

    loop {
        tokio::select! {
            event = client.events_rx.recv(), if provider_events_open => {
                let event = match event {
                    Some(event) => event,
                    None => {
                        let detail = "Codex app-server event stream closed unexpectedly".to_string();
                        eprintln!("[codex-bridge] {detail}");
                        mark_provider_transport_lost(&mut context, &detail)?;
                        provider_events_open = false;
                        continue;
                    }
                };
                match event {
                    StreamEvent::Rpc(value) => {
                        if rpc::is_server_request(&value) {
                            handle_server_request(&config, value, &mut client, &mut context).await?;
                            continue;
                        }
                        if let Some(id) = rpc::response_id(&value) {
                            let _ = client.ids.settle(id);
                            continue;
                        }
                        if let Some(followup) = process_notification(&value, &config, &mut context).await? {
                            if let Err(err) =
                                handle_bridge_followup(&config, &mut client, &mut context, followup).await
                            {
                                eprintln!("[codex-bridge] thread followup failed: {err}");
                            }
                        }
                    }
                    StreamEvent::Stderr(line) => {
                        eprintln!("[codex-bridge] app-server: {line}");
                    }
                    StreamEvent::StdoutParseError(detail) => {
                        eprintln!("[codex-bridge] protocol error: {detail}");
                        fail_pending_pause_requests(&mut context, "failed", "Codex app-server protocol error.").await;
                        update_bridge_error(&mut context, &detail)?;
                        bail!("codex bridge protocol error: {detail}");
                    }
                    StreamEvent::TransportClosed(detail) => {
                        eprintln!("[codex-bridge] {detail}");
                        mark_provider_transport_lost(&mut context, &detail)?;
                        provider_events_open = false;
                    }
                    StreamEvent::ChildExited(status) => {
                        commit_owned_child_exit(&config, &mut client, &mut context, status).await?;
                        break;
                    }
                }
            }
            _ = app_server_exit_check.tick(), if client.child.is_some() => {
                if let Some(status) = client.child.as_mut().expect("child checked above").try_wait()? {
                    commit_owned_child_exit(&config, &mut client, &mut context, status).await?;
                    break;
                }
            }
            _ = thread_subscribe_retry.tick() => {
                let followup = if context.tui_owned_resume_pending {
                    if expire_tui_owned_resume_if_needed(&mut context, Instant::now())? {
                        continue;
                    }
                    if context.tui_owned_resume_deadline.is_none() {
                        continue;
                    }
                    let thread_id = context
                        .state
                        .thread_id
                        .clone()
                        .context("TUI-owned resume is waiting without a pinned thread id")?;
                    match tokio::time::timeout(
                        Duration::from_secs(TUI_OWNED_RESUME_PROBE_TIMEOUT_SECS),
                        send_request_with_runtime(
                            &mut client,
                            "thread/loaded/list",
                            json!({}),
                            &config,
                            &mut context,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(response)) => complete_tui_owned_resume_if_loaded(
                            &response,
                            &thread_id,
                            &mut context,
                        )?,
                        Ok(Err(err)) => {
                            update_thread_subscription_tracking(
                                &mut context,
                                ThreadSubscriptionStatus::Retrying,
                                Some(format!("waiting for TUI-owned resume: {err}")),
                            )?;
                            None
                        }
                        Err(_) => {
                            update_thread_subscription_tracking(
                                &mut context,
                                ThreadSubscriptionStatus::Retrying,
                                Some(format!(
                                    "thread/loaded/list did not answer within {TUI_OWNED_RESUME_PROBE_TIMEOUT_SECS}s"
                                )),
                            )?;
                            None
                        }
                    }
                } else {
                    pending_thread_subscription(&mut context)?
                };
                if let Some(followup) = followup {
                    if let Err(err) =
                        handle_bridge_followup(&config, &mut client, &mut context, followup).await
                    {
                        eprintln!("[codex-bridge] background thread subscribe failed: {err}");
                    }
                }
            }
            Some(cmd) = ipc_rx.recv() => {
                match cmd {
                    IpcCommand::TurnStart { text, thread_id, attachments, reply } => {
                        let result = handle_ipc_turn_start(
                            &config,
                            &mut client,
                            &mut context,
                            &text,
                            &thread_id,
                            &attachments,
                        )
                        .await
                        .and_then(|summary| serde_json::to_value(summary).map_err(Into::into));
                        let _ = reply.send(result);
                    }
                    IpcCommand::Steer { text, thread_id, expected_turn_id, attachments, reply } => {
                        let result = handle_ipc_steer(
                            &config,
                            &mut client,
                            &mut context,
                            &text,
                            &thread_id,
                            &expected_turn_id,
                            &attachments,
                        )
                        .await
                        .map(|_| json!({}));
                        let _ = reply.send(result);
                    }
                    IpcCommand::Detach { reply } => {
                        let child_exit = observe_owned_child_exit(
                            &mut client,
                            Duration::from_millis(APP_SERVER_EXIT_RECONCILE_MS),
                        )
                        .await?;
                        if let Some(status) = child_exit {
                            let result = commit_owned_child_exit(
                                &config,
                                &mut client,
                                &mut context,
                                status,
                            )
                            .await
                            .map(|_| json!({"terminal": true, "reason": TERMINAL_REASON_PROVIDER_EXIT}));
                            let _ = reply.send(result);
                            break;
                        }
                        mark_tui_detached(&mut context)?;
                        let _ = reply.send(Ok(json!({
                            "terminal": false,
                            "status": context.state.status,
                            "first_failure_kind": context.state.first_failure_kind,
                        })));
                    }
                    IpcCommand::Attach { owner_pid, reply } => {
                        let owner_process_start_time =
                            crate::turn_claims::process_start_time_for_pid(Some(owner_pid));
                        let result = match owner_process_start_time {
                            Some(owner_process_start_time) => {
                                mark_tui_attached(
                                    &mut context,
                                    owner_pid,
                                    owner_process_start_time,
                                )
                                .map(|_| json!({}))
                            }
                            None => Err(anyhow!(
                                "could not capture process identity for Codex wrapper pid {owner_pid}"
                            )),
                        };
                        let _ = reply.send(result);
                    }
                    IpcCommand::Stop {
                        terminal_reason,
                        terminal_reason_raw,
                        reply,
                        ack_rx,
                    } => {
                        // The wrapper can observe the TUI disconnect before
                        // this loop observes waitpid. Reconcile the owned
                        // child before accepting the wrapper's generic stop
                        // reason so cleanup cannot overwrite provider_exit.
                        let grace = Duration::from_millis(APP_SERVER_EXIT_RECONCILE_MS);
                        let child_exit = observe_owned_child_exit(&mut client, grace).await?;
                        if let Some(status) = child_exit {
                            let result = commit_owned_child_exit(
                                &config,
                                &mut client,
                                &mut context,
                                status,
                            )
                            .await
                            .map(|_| json!({}));
                            teardown_outcome = result.as_ref().map(|v| v.clone()).map_err(|e| anyhow!("{e:#}"));
                            let _ = reply.send(result);
                            let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
                            break;
                        }
                        fail_pending_pause_requests(
                            &mut context,
                            "expired",
                            "Codex bridge stopped before the question was answered.",
                        )
                        .await;
                        crate::codex_attachments::cleanup_session_tmpdir(&context.state.session_id);

                        // Release the provider child before committing terminal state.
                        // The facade removes the session contract on success, so we must confirm
                        // process absence before publishing terminal authority.
                        let released = shutdown_child(&mut client).await;
                        if let Err(error) = released {
                            let msg = format!("codex teardown could not release the provider: {error:#}");
                            teardown_outcome = Err(anyhow!(msg.clone()));
                            record_first_failure(&mut context.state, "process_survived", &msg);
                            context.state.status = "error".to_string();
                            context.state.last_error = Some(msg.clone());
                            let _ = write_state_file_durable(&context.state_file, &context.state);
                            let _ = reply.send(Err(anyhow!(msg)));
                            let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
                            break;
                        }
                        // Provider process is confirmed absent. Now durably commit terminal state.
                        let commit = commit_bridge_terminal(
                            &config,
                            &mut context,
                            "session_ended",
                            &terminal_reason,
                            terminal_reason_raw.as_deref(),
                            None,
                            None,
                        );
                        if let Err(error) = commit {
                            let msg = format!("codex teardown could not commit terminal state: {error:#}");
                            teardown_outcome = Err(anyhow!(msg.clone()));
                            let _ = reply.send(Err(anyhow!(msg)));
                            let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
                            break;
                        }

                        teardown_outcome = Ok(json!({}));
                        let _ = reply.send(Ok(json!({})));
                        let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
                        break;
                    }
                }
            }
            _ = runtime_keepalive.tick() => {
                emit_runtime_keepalive(&config, &mut context).await;
            }
            _ = ownership_check.tick() => {
                let should_stop = if context.state.owner_detached {
                    false
                } else {
                    let observed = observe_ownership(
                        context.state.owner_pid,
                        context.state.owner_process_start_time.as_deref(),
                        context.state.ws_url.as_deref(),
                    );
                    match observed {
                    // `ps` failed. Hold the previous observation rather than
                    // counting a failed look as evidence of absence.
                    None => {
                        ownership_watch.observation_failed();
                        false
                    }
                    Some((owner_alive, terminal_attached)) => {
                        ownership_watch.observe(crate::codex_bridge_ownership::OwnershipInputs {
                            headless_launch: config.launch_mode != BridgeLaunchMode::Tui,
                            terminal_attached,
                            owner_recorded: context.state.owner_pid.is_some(),
                            // Only consulted when no owner was recorded. A
                            // bridge that never obtained a thread is not
                            // serving a conversation anyone can return to.
                            thread_present: context.state.thread_id.is_some(),
                            owner_alive,
                        })
                    }
                    }
                };
                if should_stop {
                    // Nothing owns this bridge: no terminal, and the wrapper
                    // that launched it is gone. Route through the ordinary
                    // stop path so terminal state is committed and published
                    // exactly as an explicit close would.
                    eprintln!(
                        "[codex-bridge] no terminal and no launching wrapper remain; committing terminal state"
                    );
                    let (reply_tx, _reply_rx) = oneshot::channel();
                    let (_ack_tx, ack_rx) = oneshot::channel();
                    let _ = ipc_self_tx.send(IpcCommand::Stop {
                        terminal_reason: TERMINAL_REASON_OWNER_GONE.to_string(),
                        terminal_reason_raw: None,
                        reply: reply_tx,
                        ack_rx,
                    });
                }
            }
        }
    }

    // Drain any remaining commands that arrived during teardown so no IPC caller
    // receives a dropped channel error or broken pipe.
    tokio::task::yield_now().await;
    while let Ok(cmd) = ipc_rx.try_recv() {
        match cmd {
            IpcCommand::Stop { reply, ack_rx, .. } => {
                let outcome = match &teardown_outcome {
                    Ok(val) => Ok(val.clone()),
                    Err(err) => Err(anyhow!("{err:#}")),
                };
                let _ = reply.send(outcome);
                let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
            }
            IpcCommand::Detach { reply } => {
                let _ = reply.send(Ok(json!({})));
            }
            IpcCommand::Attach { reply, .. }
            | IpcCommand::Steer { reply, .. }
            | IpcCommand::TurnStart { reply, .. } => {
                let _ = reply.send(Err(anyhow!("managed Codex session has stopped")));
            }
        }
    }
    Ok(())
}

fn resolve_launch_identity(
    run_id: Option<String>,
    connection_id: Option<String>,
    lease_generation: Option<String>,
) -> Result<(String, String, String)> {
    match (run_id, connection_id, lease_generation) {
        (None, None, None) => Ok((
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
        )),
        (Some(run_id), Some(connection_id), Some(lease_generation)) => {
            Uuid::parse_str(&run_id).context("invalid --run-id")?;
            Uuid::parse_str(&connection_id).context("invalid --connection-id")?;
            Uuid::parse_str(&lease_generation).context("invalid --lease-generation")?;
            Ok((run_id, connection_id, lease_generation))
        }
        _ => bail!("--run-id, --connection-id, and --lease-generation must be supplied together"),
    }
}

/// Fire `turn/steer` through the daemon's persistent app-server connection.
/// Avoids the per-call WS connect + initialize handshake that direct-WS steer
/// would incur on every dispatch.
async fn handle_ipc_steer(
    config: &BridgeRunConfig,
    client: &mut RpcClient,
    context: &mut BridgeContext,
    text: &str,
    thread_id: &str,
    expected_turn_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<()> {
    let fetched = crate::codex_attachments::fetch_all(
        &context.runtime.http,
        &config.api_url,
        &config.api_token,
        &context.state.session_id,
        attachments,
    )
    .await?;
    let had_attachments = !fetched.is_empty();
    let input = crate::codex_attachments::build_user_input_items(text, &fetched);
    let result = send_request_with_runtime(
        client,
        "turn/steer",
        json!({
            "threadId": thread_id,
            "expectedTurnId": expected_turn_id,
            "input": input,
        }),
        config,
        context,
    )
    .await;
    if result.is_err() && had_attachments {
        crate::codex_attachments::cleanup_session_tmpdir(&context.state.session_id);
    }
    result.map(|_| ())
}

async fn handle_ipc_turn_start(
    config: &BridgeRunConfig,
    client: &mut RpcClient,
    context: &mut BridgeContext,
    text: &str,
    thread_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<BridgeSendSummary> {
    if let Some(command) = crate::slash_input::command(text) {
        if let crate::codex_slash::CodexSlash::Request {
            method,
            params,
            turn,
        } = crate::codex_slash::route(thread_id, &command)
        {
            // The request the Codex TUI sends for this command (the engine
            // refused the ones it cannot run before they got here).
            send_request_with_runtime(client, method, params, config, context).await?;
            return Ok(BridgeSendSummary {
                session_id: context.state.session_id.clone(),
                thread_id: thread_id.to_string(),
                turn_id: String::new(),
                turn_status: "command".to_string(),
                command: Some(command.name),
                command_turn_started: turn,
                client_user_message_id: None,
                transcript_event_id: None,
            });
        }
    }
    let fetched = crate::codex_attachments::fetch_all(
        &context.runtime.http,
        &config.api_url,
        &config.api_token,
        &context.state.session_id,
        attachments,
    )
    .await?;
    let had_attachments = !fetched.is_empty();
    // Not a command Codex runs: the text is a message, a `//` literal minus
    // one slash.
    let text = crate::slash_input::message_text(text);
    let input = crate::codex_attachments::build_user_input_items(&text, &fetched);
    // Codex records this id on the message's `user_message` event, right after
    // the row it writes for the message: the sender finds its row by it.
    let client_user_message_id = Uuid::new_v4().to_string();
    let response = match send_request_with_runtime(
        client,
        "turn/start",
        json!({
            "threadId": thread_id,
            "clientUserMessageId": client_user_message_id,
            "input": input,
        }),
        config,
        context,
    )
    .await
    {
        Ok(value) => value,
        Err(err) => {
            if had_attachments {
                crate::codex_attachments::cleanup_session_tmpdir(&context.state.session_id);
            }
            return Err(err);
        }
    };
    let turn_id = extract_string(&response, &["turn", "id"])
        .context("missing turn.id in IPC turn/start response")?;
    let turn_status =
        extract_string(&response, &["turn", "status"]).unwrap_or_else(|| "inProgress".to_string());
    context.state.active_turn_id = Some(turn_id.clone());
    context.state.last_turn_status = Some(turn_status.clone());
    context
        .runtime_tracker
        .mark_turn_started(Some(turn_id.clone()));
    write_state_file(&context.state_file, &context.state)?;
    if let Some(path) = context.state.thread_path.as_deref() {
        wake_daemon_for_transcript(config, path, "running", "turn_started", Some(&turn_id));
    }
    emit_runtime_updates(
        config,
        context,
        vec![context.runtime_tracker.current_phase_update()],
    )
    .await;
    Ok(BridgeSendSummary {
        session_id: context.state.session_id.clone(),
        thread_id: thread_id.to_string(),
        turn_id,
        turn_status,
        command: None,
        command_turn_started: None,
        client_user_message_id: Some(client_user_message_id),
        transcript_event_id: None,
    })
}

pub async fn cmd_codex_bridge_send(config: BridgeSendConfig) -> Result<BridgeSendSummary> {
    if config.text.trim().is_empty() && config.attachments.is_empty() {
        bail!("text must not be empty when no attachments are present");
    }
    let state = load_ready_state(&config.session_id, config.state_root.as_deref())?;
    let thread_id = state
        .thread_id
        .clone()
        .context("bridge state is missing thread_id")?;
    if crate::qa_fault::codex_fault() == Some(crate::qa_fault::CodexFault::SendNoop) {
        let turn_id = format!("qa-fault-send-noop-{}", uuid::Uuid::new_v4());
        crate::qa_fault::record_fired(
            crate::qa_fault::CodexFault::SendNoop,
            &config.session_id,
            json!({"thread_id": thread_id, "fabricated_turn_id": turn_id}),
        );
        return Ok(BridgeSendSummary {
            session_id: config.session_id,
            thread_id,
            turn_id,
            turn_status: "inProgress".to_string(),
            command: None,
            command_turn_started: None,
            client_user_message_id: None,
            transcript_event_id: None,
        });
    }

    // Managed sends normally route through the daemon IPC socket so they use
    // the persistent app-server connection and preserve conversation context.
    let paths = resolve_bridge_paths(config.state_root.as_deref(), &config.session_id, None)?;
    let sock_path = ipc_socket_path(&paths.state_file);
    #[cfg(unix)]
    if sock_path.exists() {
        let rollout_cursor = state
            .thread_path
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| {
                (
                    crate::state::file_identity::identity_from_metadata(&meta),
                    meta.len(),
                )
            });
        match send_via_ipc(&sock_path, &config.text, &thread_id, &config.attachments).await {
            Ok(mut summary) => {
                // Name the row the message became, once Codex writes it.
                if let (Some(rollout), Some(client_id)) = (
                    state.thread_path.as_deref(),
                    summary.client_user_message_id.as_deref(),
                ) {
                    summary.transcript_event_id = await_rollout_user_row(
                        Path::new(rollout),
                        client_id,
                        rollout_cursor,
                        ROLLOUT_ROW_WAIT,
                    )
                    .await;
                }
                return Ok(summary);
            }
            Err(e) => {
                // Only fall back on connection failures. If the daemon accepted the
                // request but the reply was lost, retrying via direct WebSocket would
                // duplicate the turn.
                let is_connect_failure = e.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
                    matches!(
                        io_err.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::BrokenPipe
                    )
                });
                if !is_connect_failure {
                    return Err(e.context(
                        "IPC dispatch may have succeeded; not retrying to avoid duplicate turn",
                    ));
                }
                if !config.allow_direct_ws_fallback {
                    bail!(
                        "IPC dispatch failed for managed Codex session {}; refusing direct WebSocket fallback. Restart the bridge or pass --allow-direct-ws-fallback for explicit debug/operator use: {e}",
                        config.session_id
                    );
                }
                eprintln!(
                    "[codex-bridge] IPC connect failed; explicit --allow-direct-ws-fallback enabled, routing directly to Codex app-server: {e}"
                );
            }
        }
    }

    if !config.allow_direct_ws_fallback {
        bail!(
            "IPC socket {} is missing for managed Codex session {}; refusing direct WebSocket fallback. Restart the bridge or pass --allow-direct-ws-fallback for explicit debug/operator use",
            sock_path.display(),
            config.session_id
        );
    }
    if !config.attachments.is_empty() {
        bail!(
            "direct WebSocket fallback does not support attachments; restart the bridge so the daemon IPC socket is available"
        );
    }
    eprintln!(
        "[codex-bridge] explicit --allow-direct-ws-fallback enabled; direct WebSocket sends may lose daemon conversation context"
    );

    // Explicit debug/operator fallback: direct WebSocket.
    let ws_url = state
        .ws_url
        .clone()
        .context("bridge state is missing ws_url")?;
    let ws_auth_token = state
        .ws_auth_token
        .clone()
        .context("bridge state is missing ws_auth_token")?;
    let mut client = connect_remote_client(&ws_url, &ws_auth_token).await?;
    initialize_client(&mut client).await?;

    let response = send_request(
        &mut client,
        "turn/start",
        json!({
            "threadId": thread_id,
            "input": [{"type": "text", "text": config.text}],
        }),
    )
    .await?;
    let turn_id = extract_string(&response, &["turn", "id"])
        .context("missing turn.id in bridge send response")?;
    let turn_status =
        extract_string(&response, &["turn", "status"]).unwrap_or_else(|| "inProgress".to_string());
    shutdown_child(&mut client).await?;

    Ok(BridgeSendSummary {
        session_id: config.session_id,
        thread_id,
        turn_id,
        turn_status,
        command: None,
        command_turn_started: None,
        client_user_message_id: None,
        transcript_event_id: None,
    })
}

/// Send text to the daemon via its Unix domain socket.
///
/// The entire round-trip (connect + write + read response) is bounded by a
/// timeout to prevent wedging if the daemon or app-server stalls.
const IPC_SEND_TIMEOUT: Duration = Duration::from_secs(30);
pub const IPC_STOP_TIMEOUT: Duration = Duration::from_millis(3000);
pub const CHILD_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(500);

#[cfg(unix)]
async fn send_via_ipc(
    sock_path: &Path,
    text: &str,
    thread_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<BridgeSendSummary> {
    tokio::time::timeout(
        IPC_SEND_TIMEOUT,
        send_via_ipc_inner(sock_path, text, thread_id, attachments),
    )
    .await
    .map_err(|_| anyhow!("IPC send timed out after {}s", IPC_SEND_TIMEOUT.as_secs()))?
}

#[cfg(unix)]
async fn send_via_ipc_inner(
    sock_path: &Path,
    text: &str,
    thread_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<BridgeSendSummary> {
    let mut stream = tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connecting to IPC socket {}", sock_path.display()))?;

    let mut payload = json!({
        "text": text,
        "thread_id": thread_id,
    });
    if !attachments.is_empty() {
        payload["attachments"] = serde_json::to_value(attachments)?;
    }
    let mut request = serde_json::to_vec(&payload)?;
    request.push(b'\n');
    stream.write_all(&request).await?;
    stream.shutdown().await?;

    let response_buf = read_ipc_response(stream).await?;
    let response: Value = serde_json::from_slice(&response_buf).context("parsing IPC response")?;

    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown IPC error");
        bail!("daemon IPC error: {error}");
    }

    Ok(BridgeSendSummary {
        session_id: response
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        thread_id: response
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        turn_id: response
            .get("turn_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        turn_status: response
            .get("turn_status")
            .and_then(Value::as_str)
            .unwrap_or("inProgress")
            .to_string(),
        command: response
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned),
        command_turn_started: response
            .get("command_turn_started")
            .and_then(Value::as_bool),
        client_user_message_id: response
            .get("client_user_message_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        transcript_event_id: None,
    })
}

/// How long a send waits for Codex to write its message to the rollout. Codex
/// records the message as the turn starts, before it calls the model.
const ROLLOUT_ROW_WAIT: Duration = Duration::from_secs(2);
/// The most of a rollout one look reads, from its end.
const ROLLOUT_SCAN_BYTES: u64 = 8 * 1024 * 1024;

/// Wait for the new user row without rescanning unchanged rollout bytes.
async fn await_rollout_user_row(
    rollout: &Path,
    client_id: &str,
    cursor: Option<(Option<String>, u64)>,
    wait: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut previous = None;
    loop {
        if let Ok(meta) = tokio::fs::metadata(rollout).await {
            let identity = crate::state::file_identity::identity_from_metadata(&meta);
            let start = cursor
                .as_ref()
                .filter(|(id, _)| *id == identity)
                .map(|(_, len)| *len);
            let stamp = (identity, meta.len(), meta.modified().ok());
            if previous.as_ref() != Some(&stamp) {
                let (path, id) = (rollout.to_path_buf(), client_id.to_string());
                if let Some(row) =
                    tokio::task::spawn_blocking(move || rollout_user_row_from(&path, &id, start))
                        .await
                        .ok()
                        .flatten()
                {
                    return Some(row);
                }
                previous = Some(stamp);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            // Truncation followed by growth can preserve both the inode and
            // the old length. Pay for one tail scan only if the fast path missed.
            cursor?;
            let (path, id) = (rollout.to_path_buf(), client_id.to_string());
            return tokio::task::spawn_blocking(move || rollout_user_row_from(&path, &id, None))
                .await
                .ok()
                .flatten();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The event id of the rollout row a message became: `line-<offset>` of the
/// user `message` response item Codex wrote just before the user message
/// event that carries the message's `client_id`. Longhouse's Codex parser
/// gives a rollout line with no id of its own exactly that event id (its byte
/// offset), so the row is named before it is shipped. Only whole lines count:
/// Codex may be writing the next one.
#[cfg(test)]
pub(crate) fn rollout_user_row(rollout: &Path, client_id: &str) -> Option<String> {
    rollout_user_row_from(rollout, client_id, None)
}

/// Read forward from the pre-send cursor, falling back to the tail on truncation.
pub(crate) fn rollout_user_row_from(
    rollout: &Path,
    client_id: &str,
    cursor: Option<u64>,
) -> Option<String> {
    use std::io::{BufRead, Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(rollout).ok()?;
    let len = file.metadata().ok()?.len();
    let cursor = cursor.filter(|pos| *pos <= len);
    let mut at = cursor.unwrap_or_else(|| len.saturating_sub(ROLLOUT_SCAN_BYTES));
    if at >= len {
        return None;
    }
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut reader = std::io::BufReader::new(file.take((len - at).min(ROLLOUT_SCAN_BYTES)));
    let mut line = Vec::new();
    if cursor.is_none() && at > 0 {
        // Started inside a line: skip to the next whole one.
        at += reader.read_until(b'\n', &mut line).ok()? as u64;
    }
    let marker = format!("\"{client_id}\"");
    let mut user_row: Option<u64> = None;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).ok()?;
        if read == 0 || line.last() != Some(&b'\n') {
            return None;
        }
        let start = at;
        at += read as u64;
        let is_user_message_item = line
            .windows(br#""role":"user""#.len())
            .any(|window| window == br#""role":"user""#);
        let names_client = line
            .windows(marker.len())
            .any(|window| window == marker.as_bytes());
        if !is_user_message_item && !names_client {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let payload = value.get("payload");
        let kind = payload
            .and_then(|payload| payload.get("type"))
            .and_then(Value::as_str);
        match (value.get("type").and_then(Value::as_str), kind) {
            (Some("response_item"), Some("message"))
                if payload
                    .and_then(|payload| payload.get("role"))
                    .and_then(Value::as_str)
                    == Some("user") =>
            {
                user_row = Some(start);
            }
            (Some("event_msg"), Some("user_message" | "item_completed")) => {
                let payload = payload?;
                let message = if kind == Some("item_completed") {
                    match payload.get("item") {
                        Some(item) if item["type"] == "UserMessage" => item,
                        _ => continue,
                    }
                } else {
                    payload
                };
                if message["client_id"].as_str() == Some(client_id) {
                    return user_row.map(|offset| format!("line-{offset}"));
                }
            }
            _ => {}
        }
    }
}

#[cfg(unix)]
async fn send_via_ipc_steer(
    sock_path: &Path,
    text: &str,
    thread_id: &str,
    expected_turn_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<()> {
    tokio::time::timeout(
        IPC_SEND_TIMEOUT,
        send_via_ipc_steer_inner(sock_path, text, thread_id, expected_turn_id, attachments),
    )
    .await
    .map_err(|_| anyhow!("IPC steer timed out after {}s", IPC_SEND_TIMEOUT.as_secs()))?
}

#[cfg(unix)]
async fn send_via_ipc_steer_inner(
    sock_path: &Path,
    text: &str,
    thread_id: &str,
    expected_turn_id: &str,
    attachments: &[crate::codex_attachments::AttachmentRef],
) -> Result<()> {
    let mut stream = tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connecting to IPC socket {}", sock_path.display()))?;

    let mut payload = json!({
        "kind": "steer",
        "text": text,
        "thread_id": thread_id,
        "expected_turn_id": expected_turn_id,
    });
    if !attachments.is_empty() {
        payload["attachments"] = serde_json::to_value(attachments)?;
    }
    let mut request = serde_json::to_vec(&payload)?;
    request.push(b'\n');
    stream.write_all(&request).await?;
    stream.shutdown().await?;

    let response_buf = read_ipc_response(stream).await?;
    let response: Value =
        serde_json::from_slice(&response_buf).context("parsing IPC steer response")?;

    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown IPC steer error");
        bail!("daemon IPC steer error: {error}");
    }

    Ok(())
}

#[cfg(unix)]
async fn send_via_ipc_pause_response(
    sock_path: &Path,
    config: &BridgePauseResponseConfig,
) -> Result<Value> {
    tokio::time::timeout(
        IPC_SEND_TIMEOUT,
        send_via_ipc_pause_response_inner(sock_path, config),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "IPC pause response timed out after {}s",
            IPC_SEND_TIMEOUT.as_secs()
        )
    })?
}

#[cfg(unix)]
async fn send_via_ipc_pause_response_inner(
    sock_path: &Path,
    config: &BridgePauseResponseConfig,
) -> Result<Value> {
    let mut stream = tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connecting to IPC socket {}", sock_path.display()))?;

    let mut payload = json!({
        "kind": "pause_response",
        "request_key": config.request_key,
        "decision": config.decision,
    });
    if let Some(answers) = config.answers.as_ref() {
        payload["answers"] = answers.clone();
    }
    if let Some(content) = config.content.as_ref() {
        payload["content"] = content.clone();
    }
    if let Some(message) = config.message.as_deref() {
        payload["message"] = Value::String(message.to_string());
    }
    let mut request = serde_json::to_vec(&payload)?;
    request.push(b'\n');
    stream.write_all(&request).await?;
    stream.shutdown().await?;

    let response_buf = read_ipc_response(stream).await?;
    let response: Value =
        serde_json::from_slice(&response_buf).context("parsing IPC pause response")?;

    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown IPC pause response error");
        bail!("daemon IPC pause response error: {error}");
    }
    Ok(response)
}

#[cfg(unix)]
pub async fn cmd_codex_bridge_pause_response(config: BridgePauseResponseConfig) -> Result<Value> {
    let paths = resolve_bridge_paths(config.state_root.as_deref(), &config.session_id, None)?;
    let sock_path = ipc_socket_path(&paths.state_file);
    if !sock_path.exists() {
        bail!(
            "IPC socket {} is missing for managed Codex session {}; cannot answer pending provider question",
            sock_path.display(),
            config.session_id
        );
    }
    send_via_ipc_pause_response(&sock_path, &config).await
}

#[cfg(not(unix))]
pub async fn cmd_codex_bridge_pause_response(_config: BridgePauseResponseConfig) -> Result<Value> {
    bail!("codex-bridge pause-response is only supported on unix platforms");
}

#[cfg(unix)]
async fn stop_via_ipc(
    sock_path: &Path,
    terminal_reason: &str,
    terminal_reason_raw: Option<&str>,
) -> Result<()> {
    tokio::time::timeout(
        IPC_STOP_TIMEOUT,
        stop_via_ipc_inner(sock_path, terminal_reason, terminal_reason_raw),
    )
    .await
    .map_err(|_| anyhow!("IPC stop timed out after {}s", IPC_STOP_TIMEOUT.as_secs()))?
}

#[cfg(unix)]
fn parse_stop_ipc_response(response_buf: &[u8]) -> Result<()> {
    if response_buf.is_empty() || response_buf.iter().all(u8::is_ascii_whitespace) {
        bail!("bridge IPC stop closed without acknowledgement");
    }
    if !response_buf.ends_with(b"\n") {
        bail!("bridge IPC stop acknowledgement was truncated");
    }
    let response: Value = serde_json::from_slice(response_buf).context("parsing IPC response")?;

    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown IPC error");
        bail!("daemon IPC error: {error}");
    }

    Ok(())
}

#[cfg(unix)]
async fn stop_via_ipc_inner(
    sock_path: &Path,
    terminal_reason: &str,
    terminal_reason_raw: Option<&str>,
) -> Result<()> {
    let mut stream = tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connecting to IPC socket {}", sock_path.display()))?;

    let mut request = serde_json::to_vec(&json!({
        "kind": "stop",
        "reason": normalize_bridge_terminal_reason(Some(terminal_reason)),
        "raw_reason": terminal_reason_raw,
    }))?;
    request.push(b'\n');
    stream.write_all(&request).await?;
    stream.shutdown().await?;

    let response_buf = read_ipc_response(stream).await?;
    parse_stop_ipc_response(&response_buf)
}

#[cfg(unix)]
pub async fn cmd_codex_bridge_stop(config: BridgeStopConfig) -> Result<()> {
    if !config.force {
        bail!(
            "refusing to terminate managed Codex session {}; codex-bridge stop kills the provider execution (pass --force only after an explicit user close)",
            config.session_id
        );
    }
    let paths = resolve_bridge_paths(config.state_root.as_deref(), &config.session_id, None)?;
    let sock_path = ipc_socket_path(&paths.state_file);
    let terminal_reason_raw = raw_bridge_terminal_reason(config.terminal_reason.as_deref());
    let terminal_reason = normalize_bridge_terminal_reason(config.terminal_reason.as_deref());
    if !paths.state_file.exists() {
        if sock_path.exists() {
            eprintln!(
                "bridge state file is missing for session {}; attempting IPC stop via existing socket",
                config.session_id
            );
            return stop_via_ipc(&sock_path, &terminal_reason, terminal_reason_raw.as_deref())
                .await;
        }
        bail!(
            "managed Codex session {} has no bridge state or live IPC socket; stop was not acknowledged",
            config.session_id
        );
    }
    if sock_path.exists() {
        return stop_via_ipc(&sock_path, &terminal_reason, terminal_reason_raw.as_deref())
            .await
            .with_context(|| {
                format!(
                    "bridge IPC stop failed for session {}; refusing destructive fallback cleanup",
                    config.session_id
                )
            });
    }
    bail!(
        "managed Codex session {} has no live bridge control socket; refusing destructive fallback cleanup",
        config.session_id
    )
}

#[cfg(not(unix))]
pub async fn cmd_codex_bridge_stop(_config: BridgeStopConfig) -> Result<()> {
    bail!("codex-bridge stop is only supported on unix platforms");
}

/// Send a mid-turn steer message to the Codex app-server.
///
/// On success: the app-server accepted the steer; Codex will weave the text
/// into the active turn. Transcript ingest happens via the usual hook
/// outbox path; callers should not block waiting for a reply here.
///
/// On failure: returns `BridgeSteerError::NoActiveTurn` if the bridge state
/// file reports no active turn id (the capability gate on the server side
/// can race with a natural turn completion). Returns `TurnEnded` when the
/// app-server error payload mentions turn-state issues. Otherwise wraps
/// the protocol error.
pub async fn cmd_codex_bridge_steer(
    config: BridgeSteerConfig,
) -> std::result::Result<(), BridgeSteerError> {
    let state = load_ready_state(&config.session_id, config.state_root.as_deref())
        .map_err(BridgeSteerError::Protocol)?;
    let thread_id = state
        .thread_id
        .clone()
        .ok_or(BridgeSteerError::MissingState("thread_id"))?;
    let turn_id = state
        .active_turn_id
        .clone()
        .ok_or(BridgeSteerError::NoActiveTurn)?;

    if crate::qa_fault::codex_fault() == Some(crate::qa_fault::CodexFault::SteerAsFollowUp) {
        return qa_fault_steer_as_follow_up(config, &turn_id).await;
    }

    // Preferred path: route through the daemon's persistent app-server
    // connection via the IPC socket. Avoids per-call WS connect +
    // initialize_client on the hot path; keeps the app-server's per-thread
    // state consistent with the daemon's ongoing subscriptions.
    let paths = resolve_bridge_paths(config.state_root.as_deref(), &config.session_id, None)
        .map_err(BridgeSteerError::Protocol)?;
    let sock_path = ipc_socket_path(&paths.state_file);
    #[cfg(unix)]
    if sock_path.exists() {
        match send_via_ipc_steer(
            &sock_path,
            &config.text,
            &thread_id,
            &turn_id,
            &config.attachments,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(err) => {
                let msg = format!("{err}");
                // IPC reported a protocol-shaped error from the app-server —
                // classify turn-state races the same way the direct path does.
                if classify_steer_error_as_turn_ended(&msg) {
                    return Err(BridgeSteerError::TurnEnded(msg));
                }
                // Only fall back to direct WS on connection failures to the
                // daemon itself; otherwise we'd risk a double-dispatch if
                // the daemon accepted the steer but the reply was lost.
                let is_connect_failure =
                    err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
                        matches!(
                            io_err.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::NotFound
                                | std::io::ErrorKind::BrokenPipe
                        )
                    });
                if !is_connect_failure {
                    return Err(BridgeSteerError::DeliveryUnknown(err.context(
                        "IPC steer may have been accepted by daemon; not retrying direct WS to avoid duplicate steer",
                    )));
                }
                eprintln!(
                    "[codex-bridge] IPC steer socket connect failed; falling back to direct WebSocket: {err}"
                );
            }
        }
    }

    // Fallback: direct WS (used when the daemon socket is missing or the
    // connect itself failed). Slower — full handshake per call. Direct WS
    // cannot fetch attachment blobs (no per-session tmpdir, no token), so
    // refuse rather than silently dropping the images.
    if !config.attachments.is_empty() {
        return Err(BridgeSteerError::Protocol(anyhow!(
            "direct WebSocket steer fallback does not support attachments; restart the bridge so the daemon IPC socket is available"
        )));
    }
    let ws_url = state
        .ws_url
        .clone()
        .ok_or(BridgeSteerError::MissingState("ws_url"))?;
    let ws_auth_token = state
        .ws_auth_token
        .clone()
        .ok_or(BridgeSteerError::MissingState("ws_auth_token"))?;

    let mut client = connect_remote_client(&ws_url, &ws_auth_token)
        .await
        .map_err(BridgeSteerError::Protocol)?;
    initialize_client(&mut client)
        .await
        .map_err(BridgeSteerError::Protocol)?;

    let send_result = send_request(
        &mut client,
        "turn/steer",
        json!({
            "threadId": thread_id,
            "expectedTurnId": turn_id,
            "input": [{"type": "text", "text": config.text}],
        }),
    )
    .await;

    // Best-effort shutdown regardless of outcome.
    let _ = shutdown_child(&mut client).await;

    match send_result {
        Ok(_) => Ok(()),
        Err(err) => {
            let msg = format!("{err}");
            if classify_steer_error_as_turn_ended(&msg) {
                Err(BridgeSteerError::TurnEnded(msg))
            } else {
                Err(BridgeSteerError::DeliveryUnknown(err))
            }
        }
    }
}

/// Negative control: hold the steer until the active turn ends, then deliver
/// its text as a brand-new turn. The steer oracle must reject this shape.
async fn qa_fault_steer_as_follow_up(
    config: BridgeSteerConfig,
    steered_turn_id: &str,
) -> std::result::Result<(), BridgeSteerError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        let state = load_ready_state(&config.session_id, config.state_root.as_deref())
            .map_err(BridgeSteerError::Protocol)?;
        if state.active_turn_id.as_deref() != Some(steered_turn_id) {
            break;
        }
        if std::time::Instant::now() > deadline {
            return Err(BridgeSteerError::Protocol(anyhow!(
                "qa fault: steered turn never completed"
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let session_id = config.session_id.clone();
    let summary = cmd_codex_bridge_send(BridgeSendConfig {
        session_id: config.session_id,
        text: config.text,
        state_root: config.state_root,
        allow_direct_ws_fallback: false,
        attachments: config.attachments,
    })
    .await
    .map_err(BridgeSteerError::Protocol)?;
    crate::qa_fault::record_fired(
        crate::qa_fault::CodexFault::SteerAsFollowUp,
        &session_id,
        json!({"steered_turn_id": steered_turn_id, "follow_up_turn_id": summary.turn_id}),
    );
    Ok(())
}

/// Decide whether a raw `turn/steer` error message from the Codex app-server
/// represents a turn-state race (the caller expected an active turn that had
/// already ended, been interrupted, or completed). Surfaced as a separate
/// signal so the backend can return a stable 409 without protocol coupling.
///
/// The classifier is deliberately specific — bare keywords like `expected`
/// would match generic protocol errors ("expected turn/steer response to
/// include X"), which would silently downgrade real bugs into a user-facing
/// "queue instead" prompt.
fn classify_steer_error_as_turn_ended(raw_error: &str) -> bool {
    let lower = raw_error.to_ascii_lowercase();
    if !lower.contains("turn") {
        return false;
    }
    // Phrases we've observed or can reasonably expect from the app-server
    // when the expected turn id is stale, interrupted, or already finished.
    lower.contains("expected turn id")
        || lower.contains("expectedturnid")
        || lower.contains("does not match active turn")
        || lower.contains("not active")
        || lower.contains("no active")
        || lower.contains("turn ended")
        || lower.contains("turn has already completed")
        || lower.contains("turn has already ended")
        || lower.contains("turn interrupted")
        || lower.contains("turn completed")
}

pub async fn cmd_codex_bridge_interrupt(config: BridgeInterruptConfig) -> Result<()> {
    let state = load_ready_state(&config.session_id, config.state_root.as_deref())?;
    let thread_id = state
        .thread_id
        .clone()
        .context("bridge state is missing thread_id")?;
    let turn_id = state
        .active_turn_id
        .clone()
        .context("bridge state does not have an active turn to interrupt")?;
    if crate::qa_fault::codex_fault() == Some(crate::qa_fault::CodexFault::InterruptNoop) {
        crate::qa_fault::record_fired(
            crate::qa_fault::CodexFault::InterruptNoop,
            &config.session_id,
            json!({"thread_id": thread_id, "turn_id": turn_id}),
        );
        return Ok(());
    }
    let ws_url = state
        .ws_url
        .clone()
        .context("bridge state is missing ws_url")?;
    let ws_auth_token = state
        .ws_auth_token
        .clone()
        .context("bridge state is missing ws_auth_token")?;

    let mut client = connect_remote_client(&ws_url, &ws_auth_token).await?;
    initialize_client(&mut client).await?;
    let _ = send_request(
        &mut client,
        "turn/interrupt",
        json!({
            "threadId": thread_id,
            "turnId": turn_id,
        }),
    )
    .await?;
    shutdown_child(&mut client).await?;
    Ok(())
}

fn build_codex_bridge_attach_command(
    config: &BridgeAttachConfig,
) -> Result<(std::process::Command, String)> {
    let state = load_ready_state(&config.session_id, config.state_root.as_deref())?;
    let _thread_id = state
        .thread_id
        .clone()
        .context("bridge state is missing thread_id")?;
    let ws_url = state
        .ws_url
        .clone()
        .context("bridge state is missing ws_url")?;
    let ws_auth_token = state
        .ws_auth_token
        .clone()
        .context("bridge state is missing ws_auth_token")?;
    let codex_bin = config
        .codex_bin
        .clone()
        .unwrap_or_else(|| state.codex_bin.clone());

    let mut command = crate::spawn_responsibility::provider_command(&codex_bin);
    command
        .arg("-c")
        .arg(CODEX_DISABLE_UPDATE_CHECK_CONFIG)
        .arg("--enable")
        .arg("tui_app_server")
        .arg("--remote")
        .arg(&ws_url)
        // Codex reads the relay bearer token out of the named variable, so the
        // credential never reaches the TUI's argv.
        .arg("--remote-auth-token-env")
        .arg(CODEX_REMOTE_TOKEN_ENV)
        .current_dir(PathBuf::from(state.cwd));
    ManagedIdentity::new(ManagedProvider::Codex).apply(&mut command, &[]);
    command.env(CODEX_REMOTE_TOKEN_ENV, &ws_auth_token);

    Ok((command, codex_bin))
}

pub fn cmd_codex_bridge_attach(config: BridgeAttachConfig) -> Result<i32> {
    let (mut command, codex_bin) = build_codex_bridge_attach_command(&config)?;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        Err(anyhow!("failed to exec {codex_bin}: {err}"))
    }

    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .with_context(|| format!("running {codex_bin} --remote"))?;
        Ok(status.code().unwrap_or(1))
    }
}

fn resolve_bridge_paths(
    state_root_override: Option<&Path>,
    session_id: &str,
    log_file_override: Option<&Path>,
) -> Result<ResolvedBridgePaths> {
    let state_root = state_root_override
        .map(Path::to_path_buf)
        .unwrap_or(crate::config::get_codex_bridge_state_dir()?);
    let state_file = state_root.join(format!("{session_id}.json"));
    let log_file = log_file_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_root.join(format!("{session_id}.log")));
    Ok(ResolvedBridgePaths {
        state_file,
        log_file,
    })
}

pub fn codex_managed_bind_rejection_reason(
    session_id: &str,
    candidate_path: &str,
    state_root_override: Option<&Path>,
) -> Result<Option<String>> {
    let paths = resolve_bridge_paths(state_root_override, session_id, None)?;
    if !paths.state_file.exists() {
        return Ok(None);
    }
    let state = read_state_file(&paths.state_file)?;
    let Some(state_thread_path) = normalize_optional_string(state.thread_path) else {
        return Ok(None);
    };
    let state_canonical = normalize_binding_path(&state_thread_path);
    let candidate_canonical = normalize_binding_path(candidate_path);
    if state_canonical == candidate_canonical {
        return Ok(None);
    }
    let reason = if state
        .last_error
        .as_deref()
        .is_some_and(|value| value.contains(PROVIDER_THREAD_SWITCHED_REASON))
    {
        PROVIDER_THREAD_SWITCHED_REASON
    } else {
        "managed_thread_path_mismatch"
    };
    Ok(Some(format!(
        "{reason}: refusing to bind Codex transcript {candidate_canonical} to managed session {session_id}; bridge primary thread_path is {state_canonical}"
    )))
}

fn resolve_bridge_agent_db_path(longhouse_home_override: Option<&Path>) -> Result<PathBuf> {
    match longhouse_home_override {
        Some(home) => Ok(home.join("agent").join("longhouse-shipper.db")),
        None => crate::config::get_agent_db_path(),
    }
}

fn resolve_bridge_transcript_wake_socket_path(
    longhouse_home_override: Option<&Path>,
) -> Result<PathBuf> {
    match longhouse_home_override {
        Some(home) => Ok(home.join("agent").join("transcript-wake.sock")),
        None => crate::config::get_agent_transcript_wake_socket_path(),
    }
}

#[cfg(unix)]
fn wake_daemon_for_transcript(
    config: &BridgeRunConfig,
    thread_path: &str,
    phase: &str,
    wake_reason: &str,
    turn_id: Option<&str>,
) {
    let Ok(socket_path) =
        resolve_bridge_transcript_wake_socket_path(config.longhouse_home.as_deref())
    else {
        return;
    };
    if !socket_path.exists() {
        return;
    }
    let file_len_hint = fs::metadata(thread_path)
        .ok()
        .map(|metadata| metadata.len());
    let payload = json!({
        "provider": "codex",
        "path": thread_path,
        "phase": phase,
        "session_id": config.session_id,
        "turn_id": turn_id,
        "wake_reason": wake_reason,
        "observed_at_ms": Utc::now().timestamp_millis(),
        "file_len_hint": file_len_hint,
    });
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket_path) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
    let _ = stream.write_all(payload.to_string().as_bytes());
}

#[cfg(not(unix))]
fn wake_daemon_for_transcript(
    _config: &BridgeRunConfig,
    _thread_path: &str,
    _phase: &str,
    _wake_reason: &str,
    _turn_id: Option<&str>,
) {
}

pub(crate) fn bridge_lock_path(state_file: &Path) -> PathBuf {
    state_file.with_extension("lock")
}

/// A short-lived owner of the bridge sidecar lock.
///
/// The bridge itself holds this lock for its whole lifetime. Reconciliation
/// uses the same inode and lock mode for the smaller reread/publish/mark
/// transaction, so it cannot write an old snapshot over a new bridge.
pub(crate) struct BridgeLock {
    _file: fs::File,
}

pub(crate) fn try_acquire_bridge_lock(lock_path: &Path) -> Result<Option<BridgeLock>> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("opening bridge lock file {}", lock_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(Some(BridgeLock { _file: file }));
        }
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
        ) {
            return Ok(None);
        }
        Err(error).with_context(|| format!("acquiring exclusive lock on {}", lock_path.display()))
    }

    #[cfg(not(unix))]
    {
        Ok(Some(BridgeLock { _file: file }))
    }
}

async fn acquire_bridge_lock(lock_path: &Path) -> Result<BridgeLock> {
    // Reconciliation briefly holds the same lock. Yield through that bounded
    // contention without admitting a second bridge or waiting on a live owner.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(lock) = try_acquire_bridge_lock(lock_path)? {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            // Keep the refusal wording stable: the concurrent-resume oracle and
            // operators both key on "another codex bridge already owns lock".
            bail!(
                "another codex bridge already owns lock {} (still busy after bounded wait)",
                lock_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn write_state_file(path: &Path, state: &BridgeStateFile) -> Result<()> {
    write_state_file_inner(path, state, false)
}

/// Durable variant used for the teardown commit only.
///
/// `fsync` is deliberately not applied to ordinary state writes: this file is
/// rewritten several times per turn (turn start, turn completion, thread
/// subscription changes), and forcing a disk flush on each would add blocking
/// latency to the bridge's async loop for no lifecycle benefit. Teardown is
/// the one write whose survival a crash must not cost.
fn write_state_file_durable(path: &Path, state: &BridgeStateFile) -> Result<()> {
    write_state_file_inner(path, state, true)
}

fn write_state_file_inner(path: &Path, state: &BridgeStateFile, durable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut next = state.clone();
    next.updated_at = Utc::now().to_rfc3339();
    // Terminal reconciliation may publish beside the exiting bridge. Each
    // writer must own its temporary inode, not truncate or rename another's.
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
    use std::io::Write as _;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let publication = (|| -> Result<()> {
        // The relay credential must remain owner-readable only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restricting {}", tmp.display()))?;
        }
        file.write_all(&serde_json::to_vec_pretty(&next)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        if durable {
            file.sync_all()
                .with_context(|| format!("syncing {}", tmp.display()))?;
        }
        drop(file);
        fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))
    })();
    if publication.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    publication?;
    if durable {
        // Also flush the directory entry so the rename survives power loss.
        if let Some(parent) = path.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
}

/// Durable state write for callers outside this module (teardown
/// reconciliation). Same atomic temp + fsync + rename commit.
pub fn write_bridge_state_file(path: &Path, state: &BridgeStateFile) -> Result<()> {
    write_state_file_durable(path, state)
}

fn read_state_file(path: &Path) -> Result<BridgeStateFile> {
    const MAX_STATE_BYTES: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    let file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_STATE_BYTES + 1),
        &mut bytes,
    )?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_STATE_BYTES,
        "bridge state exceeds size limit"
    );
    let state = serde_json::from_slice::<BridgeStateFile>(&bytes)
        .with_context(|| format!("parsing {}", path.display()))?;
    Ok(state)
}

fn load_ready_state(
    session_id: &str,
    state_root_override: Option<&Path>,
) -> Result<BridgeStateFile> {
    let paths = resolve_bridge_paths(state_root_override, session_id, None)?;
    let state = read_state_file(&paths.state_file)?;
    if state.session_id != session_id {
        bail!(
            "codex bridge state session mismatch: requested {session_id}, found {}",
            state.session_id
        );
    }
    if state.status != "ready" {
        bail!(
            "codex bridge session {session_id} is not ready (status={})",
            state.status
        );
    }

    // Ready is a persisted projection, not command authority. Reuse the
    // managed scanner's lock-held plus PID/start-time identity check so a
    // stopped bridge, a recycled PID, or a startup race cannot expose the old
    // relay URL to steer/interrupt/attach callers.
    let process_facts = crate::process_identity::try_collect_process_facts_by_pid()
        .context("could not inspect the managed Codex bridge process")?;
    let observation = crate::managed_bridge_scan::collect_observations_from_paths(
        std::slice::from_ref(&paths.state_file),
        &process_facts,
    )
    .into_iter()
    .next()
    .context("managed Codex bridge state disappeared during authority check")?;
    let same_launch = observation.session_id == state.session_id
        && observation.run_id == state.run_id
        && observation.connection_id == state.connection_id
        && observation.lease_generation == state.lease_generation
        && observation.bridge_pid == state.pid
        && observation.bridge_process_start_time == state.bridge_process_start_time;
    if !observation.bridge_alive || observation.status != "ready" || !same_launch {
        bail!("codex bridge session {session_id} has no live ready authority");
    }
    Ok(state)
}

pub fn validate_codex_bridge_attached(
    session_id: &str,
    state_root_override: Option<&Path>,
) -> Result<()> {
    let state = load_ready_state(session_id, state_root_override)?;
    state
        .thread_id
        .as_deref()
        .filter(|thread_id| !thread_id.trim().is_empty())
        .context("bridge state is missing thread_id")?;
    Ok(())
}

fn read_tail(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_log_tail(path: &Path, max_chars: usize) -> String {
    let bytes = read_tail(path, (max_chars as u64).saturating_mul(4)).unwrap_or_default();
    truncate_tail_chars(&String::from_utf8_lossy(&bytes), max_chars)
}

/// Codex's only config surface is `-c key=value`, which lands in the
/// app-server's argv — readable by `ps` from inside the model's own shell, and
/// world-readable through `/proc/<pid>/cmdline` on Linux. The coordination
/// token therefore goes to a 0600 file and Codex is handed the path, the same
/// shape as the Claude launcher naming its 0600 MCP config on the command
/// line. The file lives as long as the app-server, because Codex spawns the
/// coordination MCP server lazily.
#[derive(Debug)]
struct PrivateTokenFile {
    path: PathBuf,
}

impl PrivateTokenFile {
    fn write(path: PathBuf, token: &str) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(&path);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        std::io::Write::write_all(&mut file, token.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        drop(file);
        // Codex requires an absolute path for `--ws-token-file`, and a bridge
        // started with a relative state root would otherwise hand it one the
        // app-server rejects.
        let path = fs::canonicalize(&path).unwrap_or(path);
        Ok(Self { path })
    }
}

impl Drop for PrivateTokenFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn write_coordination_token_file(config: &BridgeRunConfig) -> Result<Option<PrivateTokenFile>> {
    let Some(token) = std::env::var("LONGHOUSE_COORDINATION_TOKEN")
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    PrivateTokenFile::write(
        config.state_file.with_extension("coordination-token"),
        &token,
    )
    .map(Some)
}

/// Shape the environment the codex app-server child is handed.
///
/// `api_token` is the permanent device token: owner-wide, non-expiring, and
/// inherited by every grandchild the app-server spawns. Codex has no
/// session-scoped hook token, and nothing in the Codex lane reads
/// LONGHOUSE_HOOK_TOKEN — hook results arrive as `hook/completed` over the
/// app-server socket — so the variable stays scrubbed rather than filled in
/// with owner authority.
///
/// The same token also arrives here by inheritance, under a different name:
/// `codex-bridge start` puts it in CODEX_BRIDGE_TOKEN_ENV so the `run` process
/// can authenticate to the Runtime Host, and this process is that `run`
/// process. The overlay scrubs that key too (see NEVER_INHERITED_KEYS), and it
/// is removed explicitly here because this is the single spawn site that would
/// otherwise hand the device token to the model. The bridge keeps the value in
/// `config.api_token`, in memory, and the child gets none of it.
///
/// This is a named function rather than inline calls so a test can hand the
/// same shaping to a real child process and read back what it actually
/// inherited — see `the_app_server_child_is_handed_no_device_token`.
fn apply_app_server_env(command: &mut Command, config: &BridgeRunConfig) {
    ManagedIdentity::new(ManagedProvider::Codex)
        .apply(command, &[("LONGHOUSE_HOOK_URL", &config.api_url)]);
    command.env_remove(CODEX_BRIDGE_TOKEN_ENV);
}

async fn spawn_app_server_client(config: &BridgeRunConfig) -> Result<RpcClient> {
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.codex_bin);
    let coordination_command =
        std::env::current_exe().context("resolving Longhouse engine for Codex coordination MCP")?;
    let coordination_token_file = write_coordination_token_file(config)?;
    // One token guards both hops: the relay demands it, forwards the handshake
    // verbatim, and codex validates the same bearer on its own listener. That
    // port is loopback too, so leaving it open would move the unauthenticated
    // door rather than close it. It is minted here, per bridge process, and
    // handed to the relay below — nothing else in the process can reach it.
    let ws_auth_token = crate::codex_ws_relay::generate_auth_token();
    let ws_token_file =
        PrivateTokenFile::write(config.state_file.with_extension("ws-token"), &ws_auth_token)?;
    command.args(codex_app_server_args(
        config,
        &coordination_command,
        coordination_token_file
            .as_ref()
            .map(|file| file.path.as_path()),
        &ws_token_file.path,
    ));
    apply_app_server_env(&mut command, config);
    command
        .current_dir(&config.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let StartedAppServer {
        child,
        child_pid,
        child_pgid,
        events_tx,
        events_rx,
        upstream_ws_url,
    } = start_app_server_listener(&mut command, &config.codex_bin, APP_SERVER_LISTEN_TIMEOUT)
        .await?;
    // Always put the backpressure relay in front of codex. Prevents codex's
    // internal mpsc(128) from filling under bursty streaming and killing the
    // WS. The same relay also fronts the remote TUI since ws_url gets written
    // to the state file. See engine/src/codex_ws_relay.rs.
    let ws_url = crate::codex_ws_relay::spawn(&upstream_ws_url, &ws_auth_token)
        .await
        .with_context(|| format!("spawning codex WS relay in front of {upstream_ws_url}"))?;
    let (ws_stream, _response) =
        connect_async(rpc::websocket_request(&ws_url, Some(&ws_auth_token))?)
            .await
            .with_context(|| format!("connecting bridge client to {ws_url}"))?;
    let outbound_tx = rpc::spawn_websocket_pump(
        ws_stream,
        events_tx,
        WebSocketEnd::Report("app-server websocket"),
        Duration::ZERO,
    );

    Ok(RpcClient {
        child: Some(child),
        child_pid,
        child_pgid,
        child_ws_url: Some(upstream_ws_url),
        outbound: RpcOutbound::WebSocket(outbound_tx),
        events_rx,
        ids: RequestIds::starting_at(1),
        ws_url,
        ws_auth_token: Some(ws_auth_token),
        token_files: coordination_token_file
            .into_iter()
            .chain(std::iter::once(ws_token_file))
            .collect(),
    })
}

/// How many times the bridge starts the app-server before it gives up.
///
/// Codex creates its SQLite state the first time a home is used, and two Codex
/// processes that do so at the same moment collide: one exits with "failed to
/// initialize sqlite state runtime" before it listens. The Machine Agent
/// prewarms a Codex Console worker in the same home, so a Helm launch beside
/// it in a new home (a first install, a scratch home) can be the one that
/// exits. Measured with Codex 0.167.1: two starts at once in a new home lost
/// one in 59 of 60 rounds, and none in 60 rounds once the state existed. An
/// app-server that exits before it listens has served nothing, so starting it
/// again is safe.
const APP_SERVER_START_ATTEMPTS: u32 = 3;
const APP_SERVER_START_RETRY_DELAY: Duration = Duration::from_millis(250);
const APP_SERVER_LISTEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How much of what the app-server wrote to stderr goes into a start error.
const APP_SERVER_STDERR_TAIL_LINES: usize = 12;

/// An app-server process that has said where it listens.
struct StartedAppServer {
    child: Child,
    child_pid: Option<u32>,
    child_pgid: Option<i32>,
    events_tx: mpsc::UnboundedSender<StreamEvent>,
    events_rx: mpsc::UnboundedReceiver<StreamEvent>,
    upstream_ws_url: String,
}

/// Start the app-server and wait for the line that says where it listens.
///
/// A process that exits first is started again, up to
/// `APP_SERVER_START_ATTEMPTS` times; the error for the last one carries its
/// exit status and what it wrote to stderr, which is the only record of why a
/// start failed. A process that is still running but silent past
/// `listen_timeout` is not retried.
async fn start_app_server_listener(
    command: &mut Command,
    codex_bin: &str,
    listen_timeout: Duration,
) -> Result<StartedAppServer> {
    let mut attempt = 1;
    loop {
        let mut child = command
            .spawn()
            .with_context(|| format!("spawning `{codex_bin}` app-server"))?;
        let child_pid = child.id();
        #[cfg(unix)]
        let child_pgid = capture_dedicated_child_pgid(child_pid).await;
        #[cfg(not(unix))]
        let child_pgid = None;
        let stdout = child.stdout.take().context("missing app-server stdout")?;
        let stderr = child.stderr.take().context("missing app-server stderr")?;
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        rpc::spawn_stdout_pump(stdout, events_tx.clone());
        let ws_listen_rx = rpc::spawn_stderr_pump(stderr, events_tx.clone());

        match tokio::time::timeout(listen_timeout, ws_listen_rx).await {
            Ok(Ok(upstream_ws_url)) => {
                return Ok(StartedAppServer {
                    child,
                    child_pid,
                    child_pgid,
                    events_tx,
                    events_rx,
                    upstream_ws_url,
                });
            }
            Ok(Err(_stderr_closed)) => {
                // stderr closed with no listen line: the process has exited or
                // is on its way out. Its stderr is complete in the channel.
                let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
                    .await
                    .ok()
                    .and_then(|waited| waited.ok());
                if status.is_none() {
                    let _ = child.kill().await;
                }
                let detail = format!(
                    "app-server websocket listener never announced a URL: the app-server {} before it listened (start {attempt} of {APP_SERVER_START_ATTEMPTS}); it wrote: {}",
                    status
                        .map(|status| format!("exited ({status})"))
                        .unwrap_or_else(|| "closed stderr".to_string()),
                    app_server_stderr_tail(&mut events_rx),
                );
                if attempt >= APP_SERVER_START_ATTEMPTS {
                    bail!("{detail}");
                }
                eprintln!("[codex-bridge] {detail}; starting it again");
                tokio::time::sleep(APP_SERVER_START_RETRY_DELAY * attempt).await;
                attempt += 1;
            }
            Err(_elapsed) => {
                let _ = child.kill().await;
                bail!(
                    "timed out waiting for app-server websocket listener after {listen_timeout:?}; it wrote: {}",
                    app_server_stderr_tail(&mut events_rx),
                );
            }
        }
    }
}

/// The last lines the app-server wrote to stderr, from what its pump has
/// queued so far.
fn app_server_stderr_tail(events_rx: &mut mpsc::UnboundedReceiver<StreamEvent>) -> String {
    let mut lines = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        if let StreamEvent::Stderr(line) = event {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return "nothing".to_string();
    }
    let start = lines.len().saturating_sub(APP_SERVER_STDERR_TAIL_LINES);
    truncate_tail_chars(&lines[start..].join(" | "), 2000)
}

#[cfg(unix)]
async fn capture_dedicated_child_pgid(child_pid: Option<u32>) -> Option<i32> {
    let pid = child_pid.and_then(|pid| i32::try_from(pid).ok())?;
    for _ in 0..5 {
        let pgid = unsafe { libc::getpgid(pid) };
        if pgid == pid {
            return Some(pgid);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

fn codex_app_server_args(
    config: &BridgeRunConfig,
    coordination_command: &Path,
    coordination_token_file: Option<&Path>,
    ws_token_file: &Path,
) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-c"),
        OsString::from(CODEX_DISABLE_UPDATE_CHECK_CONFIG),
        OsString::from("-c"),
        OsString::from(crate::codex_config::string_override(
            "mcp_servers.longhouse.command",
            &coordination_command.display().to_string(),
        )),
        OsString::from("-c"),
        OsString::from(crate::codex_config::literal_override(
            "mcp_servers.longhouse.args",
            &serde_json::json!(["claude-channel", "serve", "--session-id", config.session_id])
                .to_string(),
        )),
    ];
    for tool in LONGHOUSE_COORDINATION_TOOLS {
        args.push(OsString::from("-c"));
        args.push(OsString::from(crate::codex_config::string_override(
            &format!("mcp_servers.longhouse.tools.{tool}.approval_mode"),
            "approve",
        )));
    }
    // The role is explicit so the tools exist even when this launch holds no
    // coordination authority yet; calls then report registration_pending.
    args.push(OsString::from("-c"));
    args.push(OsString::from(crate::codex_config::string_override(
        "mcp_servers.longhouse.env.LONGHOUSE_MCP_ROLE",
        crate::claude_channel_server::MCP_ROLE_COORDINATION,
    )));
    if let Some(token_file) = coordination_token_file {
        args.push(OsString::from("-c"));
        args.push(OsString::from(crate::codex_config::string_override(
            "mcp_servers.longhouse.env.LONGHOUSE_COORDINATION_TOKEN_FILE",
            &token_file.display().to_string(),
        )));
    }
    if let Some(effort) = config.model_reasoning_effort.as_deref() {
        args.push(OsString::from("-c"));
        args.push(OsString::from(crate::codex_config::string_override(
            "model_reasoning_effort",
            effort,
        )));
    }
    if let Some(model) = config.model.as_deref() {
        args.push(OsString::from("--model"));
        args.push(OsString::from(model));
    }
    if let Some(policy) = config.approval_policy.as_deref() {
        args.push(OsString::from("--ask-for-approval"));
        args.push(OsString::from(policy));
    }
    if let Some(sandbox) = config.sandbox.as_deref() {
        args.push(OsString::from("--sandbox"));
        args.push(OsString::from(sandbox));
    }
    args.extend([
        OsString::from("app-server"),
        OsString::from("--listen"),
        OsString::from("ws://127.0.0.1:0"),
        OsString::from("--ws-auth"),
        OsString::from("capability-token"),
        OsString::from("--ws-token-file"),
        OsString::from(ws_token_file),
        OsString::from("--enable"),
        OsString::from("hooks"),
        OsString::from("--enable"),
        OsString::from("exec_permission_approvals"),
        OsString::from("--enable"),
        OsString::from("request_permissions_tool"),
    ]);
    args
}

async fn connect_remote_client(ws_url: &str, ws_auth_token: &str) -> Result<RpcClient> {
    let (ws_stream, _response) =
        connect_async(rpc::websocket_request(ws_url, Some(ws_auth_token))?)
            .await
            .with_context(|| format!("connecting remote bridge client to {ws_url}"))?;
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let outbound_tx = rpc::spawn_websocket_pump(
        ws_stream,
        events_tx,
        WebSocketEnd::Report("remote app-server websocket"),
        Duration::ZERO,
    );

    Ok(RpcClient {
        child: None,
        child_pid: None,
        child_pgid: None,
        child_ws_url: None,
        outbound: RpcOutbound::WebSocket(outbound_tx),
        events_rx,
        ids: RequestIds::starting_at(1),
        ws_url: ws_url.to_string(),
        ws_auth_token: None,
        token_files: Vec::new(),
    })
}

async fn initialize_client(client: &mut RpcClient) -> Result<()> {
    let _ = send_request(
        client,
        "initialize",
        rpc::initialize_params(
            "longhouse_codex_bridge",
            "Longhouse Codex Bridge",
            json!({
                "experimentalApi": true,
                "optOutNotificationMethods": BRIDGE_OPT_OUT_NOTIFICATION_METHODS,
            }),
        ),
    )
    .await?;
    send_notification(client, "initialized", json!({})).await
}

async fn send_notification(client: &mut RpcClient, method: &str, params: Value) -> Result<()> {
    send_payload(client, &rpc::notification(method, params)).await
}

async fn send_payload(client: &mut RpcClient, payload: &Value) -> Result<()> {
    let line = serde_json::to_string(payload)?;
    match &mut client.outbound {
        RpcOutbound::WebSocket(tx) => {
            tx.send(line)
                .map_err(|_| anyhow!("codex bridge websocket outbound channel closed"))?;
        }
    }
    Ok(())
}

fn websocket_outbound_sender(client: &RpcClient) -> mpsc::UnboundedSender<String> {
    match &client.outbound {
        RpcOutbound::WebSocket(tx) => tx.clone(),
    }
}

async fn send_request(client: &mut RpcClient, method: &str, params: Value) -> Result<Value> {
    let (request_id, payload) = client.ids.begin(method, params);
    send_payload(client, &payload).await?;

    loop {
        let event = recv_event(client).await?;
        match event {
            StreamEvent::Rpc(value) => {
                if rpc::is_server_request(&value) {
                    bail!("received unexpected server request while waiting for {method}: {value}");
                }
                if let Some(id) = rpc::response_id(&value) {
                    let method_name = client.ids.settle(id);
                    if id == request_id {
                        return rpc::response_result(&value, &method_name);
                    }
                    continue;
                }
            }
            StreamEvent::Stderr(line) => {
                eprintln!("[codex-bridge] app-server: {line}");
            }
            StreamEvent::StdoutParseError(detail) => {
                bail!("codex bridge protocol parse error while waiting for {method}: {detail}");
            }
            StreamEvent::TransportClosed(detail) => {
                bail!("codex app-server transport closed while waiting for {method}: {detail}");
            }
            StreamEvent::ChildExited(status) => {
                bail!("codex app-server exited while waiting for {method}: {status}");
            }
        }
    }
}

async fn send_request_with_runtime(
    client: &mut RpcClient,
    method: &str,
    params: Value,
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
) -> Result<Value> {
    let (request_id, payload) = client.ids.begin(method, params);
    send_payload(client, &payload).await?;

    loop {
        let event = match recv_event(client).await {
            Ok(event) => event,
            Err(err) => {
                fail_pending_pause_requests(
                    context,
                    "failed",
                    "Codex app-server connection closed.",
                )
                .await;
                return Err(err);
            }
        };
        match event {
            StreamEvent::Rpc(value) => {
                if rpc::is_server_request(&value) {
                    handle_server_request(config, value, client, context).await?;
                    continue;
                }
                if let Some(id) = rpc::response_id(&value) {
                    let method_name = client.ids.settle(id);
                    if id == request_id {
                        return rpc::response_result(&value, &method_name);
                    }
                    continue;
                }
                let _ = process_notification(&value, config, context).await?;
            }
            StreamEvent::Stderr(line) => {
                eprintln!("[codex-bridge] app-server: {line}");
            }
            StreamEvent::StdoutParseError(detail) => {
                bail!("codex bridge protocol parse error while waiting for {method}: {detail}");
            }
            StreamEvent::TransportClosed(detail) => {
                mark_provider_transport_lost(context, &detail)?;
                bail!("codex app-server transport closed while waiting for {method}: {detail}");
            }
            StreamEvent::ChildExited(status) => {
                bail!("codex app-server exited while waiting for {method}: {status}");
            }
        }
    }
}

async fn recv_event(client: &mut RpcClient) -> Result<StreamEvent> {
    loop {
        tokio::select! {
            event = client.events_rx.recv() => {
                if let Some(event) = event {
                    return Ok(event);
                }
                if let Some(status) = match client.child.as_mut() {
                    Some(child) => child.try_wait()?,
                    None => None,
                } {
                    return Ok(StreamEvent::ChildExited(status));
                }
                return Ok(StreamEvent::TransportClosed(
                    "Codex app-server closed its output stream unexpectedly".to_string(),
                ));
            }
            _ = tokio::time::sleep(Duration::from_millis(APP_SERVER_EXIT_CHECK_MS)), if client.child.is_some() => {
                if let Some(status) = client.child.as_mut().expect("child checked above").try_wait()? {
                    return Ok(StreamEvent::ChildExited(status));
                }
            }
        }
    }
}

async fn handle_server_request(
    config: &BridgeRunConfig,
    value: Value,
    client: &mut RpcClient,
    context: &mut BridgeContext,
) -> Result<()> {
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .context("server request missing method")?;
    let request_id = value
        .get("id")
        .cloned()
        .context("server request missing id")?;
    let params = value.get("params").cloned().unwrap_or(Value::Null);

    if extract_string(&params, &["threadId"])
        .or_else(|| extract_string(&params, &["thread_id"]))
        .is_some_and(|thread_id| context.rejected_thread_ids.contains(&thread_id))
    {
        eprintln!(
            "[codex-bridge] declining server request for rejected Codex thread: method={method}"
        );
        let payload = rpc::response(
            request_id,
            immediate_server_request_result(method, &params, false)?,
        );
        return send_payload(client, &payload).await;
    }

    if let Some(update) = context
        .runtime_tracker
        .handle_server_request(method, &params)
    {
        emit_runtime_updates(config, context, vec![update]).await;
    }

    let pause_kind = if is_plan_approval_request(method, &params) {
        Some((PAUSE_KIND_PLAN_APPROVAL, config.hold_user_input_requests))
    } else if is_structured_pause_request_method(method) {
        Some((
            PAUSE_KIND_STRUCTURED_QUESTION,
            config.hold_user_input_requests,
        ))
    } else if is_permission_approval_method(method) {
        Some((
            PAUSE_KIND_PERMISSION_PROMPT,
            config.hold_permission_requests,
        ))
    } else {
        None
    };
    let held_request = if let Some((kind, hold_enabled)) = pause_kind {
        let provider_request_id = provider_request_id_from_jsonrpc_id(&request_id);
        let pending = PendingProviderRequest {
            request_key: codex_pause_request_key(&context.state.session_id, &provider_request_id),
            provider_request_id,
            method: method.to_string(),
            request_id: request_id.clone(),
            params: params.clone(),
        };
        let can_respond = hold_enabled && !config.auto_approve;
        context
            .runtime
            .post_pause_request(&pending, kind, can_respond);
        Some((pending, can_respond))
    } else {
        None
    };
    if let Some((pending, true)) = held_request {
        context
            .pending_pause_requests
            .lock()
            .await
            .insert(pending.request_key.clone(), pending);
        return Ok(());
    }

    let result = immediate_server_request_result(method, &params, config.auto_approve)?;
    send_payload(client, &rpc::response(request_id, result)).await
}

fn immediate_server_request_result(method: &str, params: &Value, approve: bool) -> Result<Value> {
    rpc::approval_answer(method, params, approve, "longhouse")
        .ok_or_else(|| anyhow!("unsupported server request in codex bridge: {method}"))
}

fn is_structured_pause_request_method(method: &str) -> bool {
    matches!(
        method,
        "item/tool/requestUserInput" | "mcpServer/elicitation/request"
    )
}

fn is_plan_approval_request(method: &str, params: &Value) -> bool {
    if method != "item/tool/requestUserInput" {
        return false;
    }
    let Some(questions) = params.get("questions").and_then(Value::as_array) else {
        return false;
    };
    if questions.len() != 1 {
        return false;
    }
    let Some(question) = questions.first() else {
        return false;
    };
    let question_text = [
        extract_string(question, &["id"]),
        extract_string(question, &["header"]),
        extract_string(question, &["question"]),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();
    if !has_plan_context(&question_text) {
        return false;
    }

    let option_labels: Vec<String> = question
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| extract_string(option, &["label"]))
                .map(|label| label.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let has_approve = option_labels.iter().any(|label| {
        label_tokens(label)
            .into_iter()
            .any(|token| matches!(token.as_str(), "approve" | "approved"))
    });
    let has_reject = option_labels.iter().any(|label| {
        label_tokens(label)
            .into_iter()
            .any(|token| matches!(token.as_str(), "reject" | "decline" | "deny"))
    });
    has_approve && has_reject
}

fn has_plan_context(text: &str) -> bool {
    label_tokens(text)
        .into_iter()
        .any(|token| matches!(token.as_str(), "plan" | "plans" | "proposal" | "proposals"))
}

fn label_tokens(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter_map(|token| {
            let token = token.trim().to_ascii_lowercase();
            if token.is_empty() {
                None
            } else {
                Some(token)
            }
        })
        .collect()
}

fn is_permission_approval_method(method: &str) -> bool {
    matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
            | "applyPatchApproval"
            | "execCommandApproval"
    )
}

fn provider_request_id_from_jsonrpc_id(request_id: &Value) -> String {
    if let Some(value) = request_id.as_str() {
        return value.to_string();
    }
    if let Some(value) = request_id.as_u64() {
        return value.to_string();
    }
    if let Some(value) = request_id.as_i64() {
        return value.to_string();
    }
    request_id.to_string()
}

fn codex_pause_request_key(session_id: &str, provider_request_id: &str) -> String {
    format!("codex:codex:{session_id}:{provider_request_id}")
}

fn pause_request_title(method: &str, params: &Value) -> String {
    if method == "item/tool/requestUserInput" {
        if is_plan_approval_request(method, params) {
            return "Plan approval required".to_string();
        }
        if let Some(first) = params
            .get("questions")
            .and_then(Value::as_array)
            .and_then(|questions| questions.first())
        {
            if let Some(header) =
                extract_string(first, &["header"]).or_else(|| extract_string(first, &["question"]))
            {
                return header;
            }
        }
        return "Question waiting".to_string();
    }
    if is_permission_approval_method(method) {
        return permission_approval_title(method, params);
    }
    extract_string(params, &["message"]).unwrap_or_else(|| "Question waiting".to_string())
}

fn permission_approval_title(method: &str, params: &Value) -> String {
    match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            extract_string(params, &["command"])
                .map(|cmd| format!("Run command: {cmd}"))
                .unwrap_or_else(|| "Command approval required".to_string())
        }
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            "File change approval required".to_string()
        }
        "item/permissions/requestApproval" => "Permission approval required".to_string(),
        _ => "Approval required".to_string(),
    }
}

fn pause_request_summary(method: &str, params: &Value) -> String {
    if method == "mcpServer/elicitation/request" {
        if let Some(server) = extract_string(params, &["serverName"]) {
            return format!("{server} needs your answer before the agent can continue.");
        }
    }
    if is_plan_approval_request(method, params) {
        return "The agent needs approval before it can continue with this plan.".to_string();
    }
    if is_permission_approval_method(method) {
        return "The agent needs your approval before it can continue.".to_string();
    }
    "The agent needs your answer before it can continue.".to_string()
}

fn pause_request_payload(method: &str, params: &Value) -> Value {
    if method == "item/tool/requestUserInput" {
        return json!({
            "questions": params.get("questions").cloned().unwrap_or_else(|| json!([])),
        });
    }
    if is_permission_approval_method(method) {
        return json!({
            "approval": {
                "method": method,
                "command": params.get("command").cloned().unwrap_or(Value::Null),
                "cwd": params.get("cwd").cloned().unwrap_or(Value::Null),
                "reason": params.get("reason").cloned().unwrap_or(Value::Null),
                "permissions": params.get("permissions").cloned().unwrap_or(Value::Null),
                "changes": params.get("changes").cloned().unwrap_or(Value::Null),
                "grantRoot": params.get("grantRoot").cloned().unwrap_or(Value::Null),
            },
        });
    }
    let mut question = serde_json::Map::new();
    question.insert("id".to_string(), Value::String("content".to_string()));
    question.insert(
        "question".to_string(),
        Value::String(
            extract_string(params, &["message"]).unwrap_or_else(|| "Answer required".to_string()),
        ),
    );
    json!({
        "questions": [Value::Object(question)],
        "mode": params.get("mode").cloned().unwrap_or(Value::Null),
        "requestedSchema": params.get("requestedSchema").cloned().unwrap_or(Value::Null),
        "url": params.get("url").cloned().unwrap_or(Value::Null),
        "elicitationId": params.get("elicitationId").cloned().unwrap_or(Value::Null),
    })
}

fn pause_provider_ref(pending: &PendingProviderRequest) -> Value {
    json!({
        "method": pending.method,
        "request_id": pending.request_id,
        "reply_transport": REPLY_TRANSPORT_MANAGED_PUSH,
        "thread_id": extract_string(&pending.params, &["threadId"]),
        "turn_id": extract_string(&pending.params, &["turnId"]),
        "item_id": extract_string(&pending.params, &["itemId"]),
        "server_name": extract_string(&pending.params, &["serverName"]),
    })
}

/// Map a Longhouse pause-answer decision onto allow/deny for permission
/// approvals. Treat the affirmative aliases as "allow"; everything else
/// (deny, decline, cancel, missing) is denial.
fn pause_decision_allows(decision: &str) -> bool {
    matches!(
        decision,
        "allow" | "accept" | "approve" | "approved" | "yes" | "answer"
    )
}

fn build_provider_pause_response(
    pending: &PendingProviderRequest,
    request: &Value,
) -> Result<(Value, &'static str)> {
    let decision = request
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("answer");
    match pending.method.as_str() {
        "item/tool/requestUserInput" => {
            if decision == "answer" {
                Ok((
                    json!({
                        "answers": build_request_user_input_answers_from_response(
                            &pending.params,
                            request.get("answers"),
                        )
                    }),
                    "resolved",
                ))
            } else {
                Ok((json!({ "answers": {} }), "rejected"))
            }
        }
        "mcpServer/elicitation/request" => {
            if decision == "answer" {
                let content = request
                    .get("content")
                    .cloned()
                    .or_else(|| request.get("answers").cloned())
                    .unwrap_or(Value::Null);
                Ok((
                    json!({ "action": "accept", "content": content }),
                    "resolved",
                ))
            } else if decision == "cancel" {
                Ok((
                    json!({ "action": "cancel", "content": Value::Null }),
                    "rejected",
                ))
            } else {
                Ok((
                    json!({ "action": "decline", "content": Value::Null }),
                    "rejected",
                ))
            }
        }
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            if pause_decision_allows(decision) {
                Ok((json!({ "decision": "accept" }), "resolved"))
            } else {
                Ok((json!({ "decision": "decline" }), "rejected"))
            }
        }
        "item/permissions/requestApproval" => {
            if pause_decision_allows(decision) {
                Ok((
                    json!({
                        "scope": "turn",
                        "permissions": pending
                            .params
                            .get("permissions")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    }),
                    "resolved",
                ))
            } else {
                Ok((json!({ "scope": "turn", "permissions": {} }), "rejected"))
            }
        }
        "applyPatchApproval" | "execCommandApproval" => {
            if pause_decision_allows(decision) {
                Ok((json!({ "decision": "Approved" }), "resolved"))
            } else {
                Ok((json!({ "decision": "Denied" }), "rejected"))
            }
        }
        other => bail!("unsupported pending pause request method: {other}"),
    }
}

fn build_request_user_input_answers_from_response(
    params: &Value,
    raw_answers: Option<&Value>,
) -> Value {
    let mut answers = serde_json::Map::new();
    let raw = raw_answers.and_then(Value::as_object);
    let Some(questions) = params.get("questions").and_then(Value::as_array) else {
        return raw_answers.cloned().unwrap_or(Value::Object(answers));
    };
    for question in questions {
        let Some(id) = question.get("id").and_then(Value::as_str) else {
            continue;
        };
        let raw_value = raw.and_then(|object| object.get(id)).or_else(|| {
            question
                .get("question")
                .and_then(Value::as_str)
                .and_then(|label| raw.and_then(|object| object.get(label)))
        });
        answers.insert(
            id.to_string(),
            json!({ "answers": normalize_provider_answer_values(raw_value) }),
        );
    }
    Value::Object(answers)
}

fn normalize_provider_answer_values(value: Option<&Value>) -> Vec<Value> {
    let Some(value) = value else {
        return Vec::new();
    };
    if let Some(object) = value.as_object() {
        if let Some(answers) = object.get("answers") {
            return normalize_provider_answer_values(Some(answers));
        }
    }
    if let Some(values) = value.as_array() {
        return values.clone();
    }
    vec![value.clone()]
}

impl PauseRequestResponder {
    async fn respond(&self, request: Value) -> Result<Value> {
        let pending = self.load_pending_request(&request).await?;
        let (result, status) = build_provider_pause_response(&pending, &request)?;
        let provider_payload = json!({
            "id": pending.request_id,
            "result": result,
        });
        let response_text = request
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let response_payload = json!({
            "request": request,
            "provider_result": provider_payload.get("result").cloned().unwrap_or(Value::Null),
        });
        let line = serde_json::to_string(&provider_payload)?;
        if let Err(err) = self.outbound.send(line) {
            self.runtime.post_pause_resolution(
                &pending,
                "failed",
                json!({
                    "error": "codex app-server outbound channel closed",
                    "unsent_payload": err.0,
                }),
                request
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            );
            bail!("codex app-server outbound channel closed");
        }
        self.pending.lock().await.remove(&pending.request_key);
        self.runtime.post_pause_resolution(
            &pending,
            status,
            response_payload.clone(),
            response_text.clone(),
        );
        Ok(json!({
            "request_key": pending.request_key,
            "provider_request_id": pending.provider_request_id,
            "status": status,
            "response_payload": response_payload,
            "response_text": response_text,
        }))
    }

    async fn load_pending_request(&self, request: &Value) -> Result<PendingProviderRequest> {
        let guard = self.pending.lock().await;
        if let Some(request_key) = request.get("request_key").and_then(Value::as_str) {
            return guard.get(request_key).cloned().with_context(|| {
                format!("no pending pause request for request_key {request_key}")
            });
        }
        if guard.len() == 1 {
            return guard
                .values()
                .next()
                .cloned()
                .context("pending pause request disappeared");
        }
        bail!(
            "pause_response requires request_key when {} requests are pending",
            guard.len()
        )
    }
}

async fn process_notification(
    value: &Value,
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
) -> Result<Option<BridgeFollowup>> {
    let Some(method) = value.get("method").and_then(Value::as_str) else {
        return Ok(None);
    };
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    if method != "thread/started" {
        if let Some(thread_id) = different_notification_thread_id(&params, context) {
            if method != "thread/status/changed" || context.rejected_thread_ids.contains(&thread_id)
            {
                return Ok(None);
            }
            let thread = params.get("thread");
            if thread.is_some_and(codex_thread_value_is_subagent) {
                context.rejected_thread_ids.insert(thread_id);
                return Ok(None);
            }
            if !thread.is_some_and(codex_thread_value_has_primary_source) {
                // App-server can broadcast child activity without its thread header.
                // A bare status is not evidence that the controlled thread changed.
                return Ok(Some(BridgeFollowup::InspectThread { thread_id }));
            }
        }
    }
    let mut followup = None;
    match method {
        "thread/started" => {
            if extract_notification_thread_id(&params)
                .is_some_and(|id| context.rejected_thread_ids.contains(&id))
            {
                return Ok(None);
            }
            if notification_thread_is_ephemeral(&params) {
                if let Some(id) = extract_notification_thread_id(&params) {
                    let parent_id = extract_string(&params, &["thread", "forkedFromId"])
                        .or_else(|| extract_string(&params, &["thread", "forked_from_id"]));
                    eprintln!(
                        "[codex-bridge] ignoring ephemeral Codex thread candidate: {id} parent={}",
                        parent_id.as_deref().unwrap_or("unknown")
                    );
                    context.rejected_thread_ids.insert(id);
                }
                return Ok(None);
            }
            if notification_thread_is_subagent(&params) {
                if let Some(id) = extract_notification_thread_id(&params) {
                    eprintln!("[codex-bridge] ignoring Codex subagent thread candidate: {id}");
                    context.rejected_thread_ids.insert(id);
                }
                return Ok(None);
            }
            if let Some(next_id) = different_notification_thread_id(&params, context) {
                let next_path = extract_notification_thread_path(&params);
                let can_follow_active_tui_thread =
                    active_tui_thread_switch_can_follow(method, config, context);
                if can_follow_active_tui_thread
                    || unused_prestarted_tui_thread_can_yield(config, context)
                {
                    let previous_thread_id = context.state.thread_id.clone();
                    if adopt_thread_identity(
                        config,
                        context,
                        Some(next_id.clone()),
                        next_path,
                        can_follow_active_tui_thread,
                    )? {
                        mark_bridge_ready_after_thread_switch(context)?;
                        if can_follow_active_tui_thread {
                            eprintln!(
                                "[codex-bridge] following active TUI thread switch: {} -> {next_id}",
                                previous_thread_id.as_deref().unwrap_or("unknown")
                            );
                        } else {
                            eprintln!(
                                "[codex-bridge] adopted TUI thread {next_id} over unused prestarted thread {}",
                                previous_thread_id.as_deref().unwrap_or("unknown")
                            );
                        }
                        emit_runtime_updates(
                            config,
                            context,
                            vec![context.runtime_tracker.current_phase_update()],
                        )
                        .await;
                    }
                    if followup.is_none() {
                        followup = pending_thread_subscription(context)?;
                    }
                    return Ok(followup);
                }
                mark_provider_thread_switched(config, context, method, &next_id, next_path)?;
                return Ok(None);
            }
            let previous_thread_id = context.state.thread_id.clone();
            if adopt_thread_identity(
                config,
                context,
                extract_notification_thread_id(&params),
                extract_notification_thread_path(&params),
                false,
            )? {
                emit_runtime_updates(
                    config,
                    context,
                    vec![context.runtime_tracker.current_phase_update()],
                )
                .await;
                if let Some(id) = context.state.thread_id.as_deref() {
                    if previous_thread_id.as_deref() != Some(id) {
                        eprintln!("[codex-bridge] TUI thread candidate: {id}");
                    }
                }
            }
            if followup.is_none() {
                followup = pending_thread_subscription(context)?;
            }
        }
        "turn/started" | "item/started" | "item/completed" | "thread/status/changed" => {
            let mut adopted_active_tui_thread = false;
            if let Some(next_id) = different_notification_thread_id(&params, context) {
                if context.rejected_thread_ids.contains(&next_id) {
                    return Ok(None);
                } else if active_tui_thread_switch_can_follow(method, config, context) {
                    adopted_active_tui_thread = adopt_thread_identity(
                        config,
                        context,
                        Some(next_id.clone()),
                        extract_notification_thread_path(&params),
                        true,
                    )?;
                    if adopted_active_tui_thread {
                        mark_bridge_ready_after_thread_switch(context)?;
                        eprintln!("[codex-bridge] following active TUI thread switch: {next_id}");
                    }
                } else {
                    mark_provider_thread_switched(
                        config,
                        context,
                        method,
                        &next_id,
                        extract_notification_thread_path(&params),
                    )?;
                    return Ok(None);
                }
            }
            let _ = adopt_thread_identity(
                config,
                context,
                extract_notification_thread_id(&params),
                extract_notification_thread_path(&params),
                false,
            )?;
            if method == "turn/started" {
                context.state.active_turn_id = extract_string(&params, &["turn", "id"]);
                context.state.last_turn_status = extract_string(&params, &["turn", "status"]);
                reset_live_transcript_turn(context);
                write_state_file(&context.state_file, &context.state)?;
                if let Some(path) = context.state.thread_path.as_deref() {
                    wake_daemon_for_transcript(
                        config,
                        path,
                        "running",
                        "turn_started",
                        context.state.active_turn_id.as_deref(),
                    );
                }
            }
            if method == "item/started" {
                if let Some(item_id) = extract_assistant_message_item_id(&params) {
                    context.live_transcript_item_hint = Some(item_id);
                }
            }
            if method == "item/completed" {
                if let Some(item_id) = extract_assistant_message_item_id(&params) {
                    if context.live_transcript_item_hint.as_deref() == Some(item_id.as_str()) {
                        context.live_transcript_item_hint = None;
                    }
                }
            }
            if matches!(method, "item/started" | "item/completed")
                && !crate::qa_fault::mutant("codex-helm-tool-forward")
            {
                post_live_tool_item(context, method, &params);
            }
            let updates = context.runtime_tracker.handle_notification(method, &params);
            emit_runtime_updates(config, context, updates).await;
            if followup.is_none() {
                followup = if adopted_active_tui_thread
                    && method == "thread/status/changed"
                    && context.state.thread_path.is_none()
                {
                    subscribe_current_thread_without_path(context)?
                } else {
                    pending_thread_subscription(context)?
                };
            }
        }
        method if crate::codex_live_kinds::is_reasoning_method(method) => {
            if different_notification_thread_id(&params, context).is_some() {
                return Ok(None);
            }
            if crate::qa_fault::mutant("codex-helm-thinking-as-reply") {
                if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                    let item = "mutation-thinking".to_string();
                    context.live_transcript_seq += 1;
                    context.live_transcript_text.push_str(delta);
                    context
                        .runtime
                        .post_live_transcript_delta(
                            method,
                            delta,
                            context.state.active_turn_id.as_deref(),
                            &item,
                            context.live_transcript_seq,
                            1,
                            &context.live_transcript_text,
                        )
                        .await;
                }
            } else if !crate::qa_fault::mutant("codex-helm-thinking-forward") {
                post_live_thinking(context, method, &params);
            }
        }
        "item/agentMessage/delta"
        | "item/commandExecution/outputDelta"
        | "command/exec/outputDelta"
        | "item/fileChange/outputDelta"
        | "item/mcpToolCall/progress" => {
            if let Some(next_id) = different_notification_thread_id(&params, context) {
                if !context.rejected_thread_ids.contains(&next_id) {
                    mark_provider_thread_switched(
                        config,
                        context,
                        method,
                        &next_id,
                        extract_notification_thread_path(&params),
                    )?;
                }
                return Ok(None);
            }
            if method == "item/commandExecution/outputDelta" {
                post_live_tool_output(context, &params);
            }
            if let Some(delta) = extract_live_transcript_delta(method, &params) {
                let item_id = resolve_live_transcript_item_id(context, &params);
                if context.live_transcript_item_id.as_deref() != Some(item_id.as_str()) {
                    context.live_transcript_item_id = Some(item_id.clone());
                    context.live_transcript_item_seq = 0;
                    context.live_transcript_text.clear();
                }
                context.live_transcript_seq += 1;
                context.live_transcript_item_seq += 1;
                context.live_transcript_text.push_str(delta);
                context
                    .runtime
                    .post_live_transcript_delta(
                        method,
                        delta,
                        context.state.active_turn_id.as_deref(),
                        &item_id,
                        context.live_transcript_seq,
                        context.live_transcript_item_seq,
                        &context.live_transcript_text,
                    )
                    .await;
            }
            let updates = context.runtime_tracker.handle_notification(method, &params);
            emit_runtime_updates(config, context, updates).await;
        }
        "turn/completed" => {
            if let Some(next_id) = different_notification_thread_id(&params, context) {
                if !context.rejected_thread_ids.contains(&next_id) {
                    mark_provider_thread_switched(
                        config,
                        context,
                        method,
                        &next_id,
                        extract_notification_thread_path(&params),
                    )?;
                }
                return Ok(None);
            }
            let completed_turn_id = context.state.active_turn_id.clone();
            if let Some(path) = context.state.thread_path.as_deref() {
                if let Some(text) = latest_assistant_text_from_rollout_for_completion(
                    Path::new(path),
                    &context.live_transcript_text,
                )
                .await
                {
                    context.live_transcript_text = text;
                }
            }
            if !context.live_transcript_text.is_empty() {
                let item_id = context
                    .live_transcript_item_id
                    .clone()
                    .or_else(|| context.live_transcript_item_hint.clone())
                    .unwrap_or_else(|| fallback_live_transcript_item_id(context));
                context.live_transcript_seq += 1;
                context.live_transcript_item_seq += 1;
                context
                    .runtime
                    .post_live_transcript_completed(
                        completed_turn_id.as_deref(),
                        &item_id,
                        context.live_transcript_seq,
                        context.live_transcript_item_seq,
                        &context.live_transcript_text,
                    )
                    .await;
            }
            context.state.last_turn_status = extract_string(&params, &["turn", "status"]);
            if context.state.last_turn_status.as_deref() == Some("failed") {
                let error_message = extract_string(&params, &["turn", "error", "message"])
                    .or_else(|| extract_string(&params, &["turn", "error", "codexErrorInfo"]))
                    .unwrap_or_else(|| "Codex turn failed".to_string());
                eprintln!("[codex-bridge] turn completed with status failed: {error_message}");
                context.state.last_error = Some(error_message.clone());
                let home = config
                    .longhouse_home
                    .clone()
                    .or_else(|| crate::config::get_longhouse_home().ok());
                if let Some(home) = home {
                    let mut presence = json!({
                        "session_id": config.session_id,
                        "provider": "codex",
                        "state": "idle",
                        "occurred_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                        "control_path": "managed",
                        "provider_failure": {
                            "error": crate::pipeline::parser::bounded_text(&error_message, 500),
                            "error_type": "provider_error",
                            "provider": "codex",
                            "terminal": true,
                            "source": "hook",
                        },
                    });
                    if let Some(run_id) = context.state.run_id.as_deref() {
                        presence["run_id"] = json!(run_id);
                    }
                    if let Some(thread_id) = context.state.thread_id.as_deref() {
                        presence["provider_session_id"] = json!(thread_id);
                    }
                    if let Err(err) = crate::hook_outbox::enqueue_presence(&home, &presence) {
                        eprintln!(
                            "[codex-bridge] failed to enqueue provider_failure presence: {err}"
                        );
                    }
                }
            }
            context.state.active_turn_id = None;
            reset_live_transcript_turn(context);
            write_state_file(&context.state_file, &context.state)?;
            if let Some(path) = context.state.thread_path.as_deref() {
                wake_daemon_for_transcript(
                    config,
                    path,
                    "idle",
                    "turn_completed",
                    completed_turn_id.as_deref(),
                );
            }
            let updates = context.runtime_tracker.handle_notification(method, &params);
            emit_runtime_updates(config, context, updates).await;
            // Daemon handles shipping — no per-turn ship needed.
        }
        "hook/completed" => {
            if let Some(summary) = params.get("summary") {
                if let Some(event_name) = summary.get("eventName").and_then(Value::as_str) {
                    eprintln!("[codex-bridge] hook completed: {event_name}");
                }
            }
        }
        _ => {}
    }
    Ok(followup)
}

fn derive_thread_subscription_status(context: &BridgeContext) -> ThreadSubscriptionStatus {
    let Some(thread_id) = context.state.thread_id.as_deref() else {
        return ThreadSubscriptionStatus::WaitingForThread;
    };
    if context.subscribed_thread_id.as_deref() == Some(thread_id) {
        return ThreadSubscriptionStatus::Subscribed;
    }

    let has_turn_activity =
        context.state.active_turn_id.is_some() || context.state.last_turn_status.is_some();
    let rollout_ready = context
        .state
        .thread_path
        .as_deref()
        .map(thread_rollout_is_ready)
        .unwrap_or(false);

    if rollout_ready || (context.state.thread_path.is_none() && has_turn_activity) {
        ThreadSubscriptionStatus::ReadyToSubscribe
    } else if has_turn_activity {
        ThreadSubscriptionStatus::WaitingForRollout
    } else {
        ThreadSubscriptionStatus::WaitingForTurn
    }
}

fn update_thread_subscription_tracking(
    context: &mut BridgeContext,
    status: ThreadSubscriptionStatus,
    last_error: Option<String>,
) -> Result<()> {
    let next_status = Some(status.as_str().to_string());
    let next_error = normalize_optional_string(last_error);
    if context.state.thread_subscription_status == next_status
        && context.state.thread_subscription_last_error == next_error
    {
        return Ok(());
    }
    context.state.thread_subscription_status = next_status;
    context.state.thread_subscription_last_error = next_error;
    write_state_file(&context.state_file, &context.state)
}

fn tui_owns_startup_resume(launch_mode: BridgeLaunchMode, resume_thread_id: Option<&str>) -> bool {
    launch_mode == BridgeLaunchMode::Tui && resume_thread_id.is_some()
}

fn pending_thread_subscription(context: &mut BridgeContext) -> Result<Option<BridgeFollowup>> {
    // Do not race the TUI's cold resume. The background loaded-thread probe
    // clears this latch before requesting the bridge connection's subscription.
    if context.tui_owned_resume_pending {
        return Ok(None);
    }
    if context.state.thread_subscription_status.as_deref()
        == Some(ThreadSubscriptionStatus::ProviderThreadSwitched.as_str())
    {
        return Ok(None);
    }
    if let Some(thread_id) = context.state.thread_id.as_deref() {
        if context.rejected_thread_ids.contains(thread_id) {
            return Ok(None);
        }
    }

    let status = derive_thread_subscription_status(context);
    update_thread_subscription_tracking(
        context,
        status,
        context.state.thread_subscription_last_error.clone(),
    )?;
    if status != ThreadSubscriptionStatus::ReadyToSubscribe {
        return Ok(None);
    }
    let thread_id = context
        .state
        .thread_id
        .clone()
        .context("thread subscription requested without thread id")?;
    Ok(Some(BridgeFollowup::SubscribeThread {
        thread_id,
        thread_path: context.state.thread_path.clone(),
    }))
}

fn extract_notification_thread_id(params: &Value) -> Option<String> {
    extract_string(params, &["thread", "id"])
        .or_else(|| extract_string(params, &["threadId"]))
        .or_else(|| extract_string(params, &["thread_id"]))
}

fn extract_notification_thread_path(params: &Value) -> Option<String> {
    extract_string(params, &["thread", "path"])
        .or_else(|| extract_string(params, &["threadPath"]))
        .or_else(|| extract_string(params, &["thread_path"]))
        .or_else(|| extract_string(params, &["path"]))
}

fn notification_thread_is_subagent(params: &Value) -> bool {
    params
        .get("thread")
        .map(codex_thread_value_is_subagent)
        .unwrap_or(false)
}

fn notification_thread_is_ephemeral(params: &Value) -> bool {
    params
        .get("thread")
        .and_then(|thread| thread.get("ephemeral"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn different_notification_thread_id(params: &Value, context: &BridgeContext) -> Option<String> {
    let current_id = context.state.thread_id.as_deref()?;
    let next_id = extract_notification_thread_id(params)?;
    if next_id == current_id {
        return None;
    }
    Some(next_id)
}

fn unused_prestarted_tui_thread_can_yield(
    config: &BridgeRunConfig,
    context: &BridgeContext,
) -> bool {
    if config.resume_thread_id.is_some() {
        return false;
    }
    if context.state.launch_mode.as_deref() != Some(LAUNCH_MODE_TUI) {
        return false;
    }
    if thread_subscription_locked(context) {
        return false;
    }
    if context.state.active_turn_id.is_some()
        || context.state.last_turn_status.is_some()
        || context.runtime_tracker.active_turn_id.is_some()
    {
        return false;
    }
    if context.state.thread_subscription_status.as_deref()
        == Some(ThreadSubscriptionStatus::ProviderThreadSwitched.as_str())
    {
        return false;
    }
    context
        .state
        .thread_path
        .as_deref()
        .map(|path| !thread_rollout_is_ready(path))
        .unwrap_or(true)
}

fn active_tui_thread_switch_can_follow(
    method: &str,
    config: &BridgeRunConfig,
    context: &BridgeContext,
) -> bool {
    context.state.launch_mode.as_deref() == Some(LAUNCH_MODE_TUI)
        && config.resume_thread_id.is_none()
        && matches!(method, "thread/started" | "thread/status/changed")
}

fn mark_bridge_ready_after_thread_switch(context: &mut BridgeContext) -> Result<()> {
    context.state.status = "ready".to_string();
    context.state.last_error = None;
    write_state_file(&context.state_file, &context.state)
}

fn subscribe_current_thread_without_path(
    context: &mut BridgeContext,
) -> Result<Option<BridgeFollowup>> {
    let mut followup = subscribe_current_thread(context)?;
    if let Some(BridgeFollowup::SubscribeThread { thread_path, .. }) = &mut followup {
        *thread_path = None;
    }
    Ok(followup)
}

fn subscribe_current_thread(context: &mut BridgeContext) -> Result<Option<BridgeFollowup>> {
    let Some(thread_id) = context.state.thread_id.clone() else {
        return Ok(None);
    };
    update_thread_subscription_tracking(context, ThreadSubscriptionStatus::ReadyToSubscribe, None)?;
    Ok(Some(BridgeFollowup::SubscribeThread {
        thread_id,
        thread_path: context.state.thread_path.clone(),
    }))
}

fn loaded_thread_list_contains(response: &Value, thread_id: &str) -> bool {
    response
        .get("data")
        .and_then(Value::as_array)
        .is_some_and(|threads| {
            threads
                .iter()
                .any(|value| value.as_str() == Some(thread_id))
        })
}

fn complete_tui_owned_resume_if_loaded(
    response: &Value,
    thread_id: &str,
    context: &mut BridgeContext,
) -> Result<Option<BridgeFollowup>> {
    if !context.tui_owned_resume_pending || !loaded_thread_list_contains(response, thread_id) {
        return Ok(None);
    }
    context.tui_owned_resume_pending = false;
    context.tui_owned_resume_deadline = None;
    subscribe_current_thread(context)
}

fn expire_tui_owned_resume_if_needed(context: &mut BridgeContext, now: Instant) -> Result<bool> {
    if !context.tui_owned_resume_pending
        || !context
            .tui_owned_resume_deadline
            .is_some_and(|deadline| now >= deadline)
    {
        return Ok(false);
    }
    context.tui_owned_resume_deadline = None;
    update_thread_subscription_tracking(
        context,
        ThreadSubscriptionStatus::Failed,
        Some(format!(
            "stock Codex TUI did not load the pinned thread within {TUI_OWNED_RESUME_TIMEOUT_SECS}s"
        )),
    )?;
    Ok(true)
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn normalize_binding_path(path: &str) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| PathBuf::from(path))
        .to_string_lossy()
        .to_string()
}

fn sync_thread_binding(
    config: &BridgeRunConfig,
    old_path: Option<&str>,
    new_path: Option<&str>,
    session_id: &str,
) {
    let old_canonical = old_path.map(normalize_binding_path);
    let new_canonical = new_path.map(normalize_binding_path);
    if old_canonical == new_canonical {
        return;
    }

    // The new path is claimed locally; the daemon projects it into
    // `session_binding`, which is the view discovery reads. The *old* path still
    // needs a direct unbind: a claim is per session, so it cannot name a path the
    // session has left behind.
    if let Some(new) = new_canonical.as_deref() {
        if let Err(error) = crate::managed_source_claim::reserve(
            session_id,
            "codex",
            Path::new(new),
            &config.cwd,
            None,
            None,
        ) {
            eprintln!("[codex-bridge] session claim failed: {error:#}");
        }
    }
    match resolve_bridge_agent_db_path(config.longhouse_home.as_deref()).and_then(|db_path| {
        crate::state::db::open_client_connection(&db_path, Duration::from_millis(500))
    }) {
        Ok(conn) => {
            if let Some(old) = old_canonical.as_deref() {
                let sb = crate::state::session_binding::SessionBinding::new(&conn);
                if let Err(e) = sb.unbind(old) {
                    eprintln!("[codex-bridge] session_binding clear failed: {e}");
                }
            }
        }
        Err(e) => eprintln!("[codex-bridge] open shipper DB for binding: {e}"),
    }
    if let Some(new) = new_canonical.as_deref() {
        wake_daemon_for_transcript(config, new, "running", "binding", None);
    }
}

fn clear_binding_if_points_to_session(config: &BridgeRunConfig, path: &str, session_id: &str) {
    let canonical = normalize_binding_path(path);
    match resolve_bridge_agent_db_path(config.longhouse_home.as_deref()).and_then(|db_path| {
        crate::state::db::open_client_connection(&db_path, Duration::from_millis(500))
    }) {
        Ok(conn) => {
            let sb = crate::state::session_binding::SessionBinding::new(&conn);
            match sb.get_for_provider(&canonical, "codex") {
                Ok(Some(bound_session_id)) if bound_session_id == session_id => {
                    if let Err(e) = sb.unbind(&canonical) {
                        eprintln!("[codex-bridge] foreign session_binding clear failed: {e}");
                    }
                }
                Ok(_) => {}
                Err(e) => eprintln!("[codex-bridge] session_binding lookup failed: {e}"),
            }
        }
        Err(e) => eprintln!("[codex-bridge] open shipper DB for binding clear: {e}"),
    }
}

fn provider_thread_switched_error(
    method: &str,
    current_id: Option<&str>,
    next_id: &str,
    next_path: Option<&str>,
) -> String {
    format!(
        "{PROVIDER_THREAD_SWITCHED_REASON}: method={method} controlled_thread={} observed_thread={next_id} observed_path={}",
        current_id.unwrap_or("unknown"),
        next_path.unwrap_or("unknown")
    )
}

fn mark_provider_thread_switched(
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
    method: &str,
    next_id: &str,
    next_path: Option<String>,
) -> Result<()> {
    let message = provider_thread_switched_error(
        method,
        context.state.thread_id.as_deref(),
        next_id,
        next_path.as_deref(),
    );
    if context.rejected_thread_ids.insert(next_id.to_string()) {
        eprintln!("[codex-bridge] {message}");
    }
    context.state.status = "detached".to_string();
    context.state.last_error = Some(message.clone());
    context.state.active_turn_id = None;
    context.state.last_turn_status = None;
    context.state.thread_subscription_status = Some(
        ThreadSubscriptionStatus::ProviderThreadSwitched
            .as_str()
            .to_string(),
    );
    context.state.thread_subscription_last_error = Some(message);
    context.tui_owned_resume_pending = false;
    context.tui_owned_resume_deadline = None;
    context.runtime_tracker.clear_active_turn();
    reset_live_transcript_turn(context);
    if let Some(path) = next_path.as_deref() {
        clear_binding_if_points_to_session(config, path, &context.state.session_id);
    }
    write_state_file(&context.state_file, &context.state)
}

fn thread_subscription_locked(context: &BridgeContext) -> bool {
    matches!(
        (
            context.state.thread_id.as_deref(),
            context.subscribed_thread_id.as_deref(),
        ),
        (Some(thread_id), Some(subscribed_thread_id)) if thread_id == subscribed_thread_id
    )
}

fn adopt_thread_identity(
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
    next_id: Option<String>,
    next_path: Option<String>,
    allow_replace_locked: bool,
) -> Result<bool> {
    let next_id = normalize_optional_string(next_id);
    let next_path = normalize_optional_string(next_path);
    if next_id.is_none() && next_path.is_none() {
        return Ok(false);
    }

    let current_id = context.state.thread_id.clone();
    let current_path = context.state.thread_path.clone();
    let locked = thread_subscription_locked(context);

    let should_replace_id = match next_id.as_deref() {
        Some(next_id) => match current_id.as_deref() {
            None => true,
            Some(current_id) if current_id == next_id => false,
            Some(_) if allow_replace_locked => true,
            Some(_) => !locked,
        },
        None => false,
    };

    let mut desired_id = current_id.clone();
    let mut desired_path = current_path.clone();

    if should_replace_id {
        desired_id = next_id.clone();
        desired_path = next_path.clone();
    } else if let Some(next_path) = next_path.clone() {
        let path_belongs_to_current_thread =
            next_id.is_none() || current_id.as_deref() == next_id.as_deref();
        let can_replace_locked_path = allow_replace_locked || !locked || current_path.is_none();
        if path_belongs_to_current_thread
            && can_replace_locked_path
            && desired_path.as_deref() != Some(next_path.as_str())
        {
            desired_path = Some(next_path);
        }
    }

    if desired_id == current_id && desired_path == current_path {
        return Ok(false);
    }
    if desired_path != current_path {
        if let Some(path) = desired_path.as_deref() {
            if codex_rollout_file_is_subagent(Path::new(path)) {
                eprintln!(
                    "[codex-bridge] refusing to adopt Codex subagent rollout as managed primary: {path}"
                );
                return Ok(false);
            }
        }
    }

    if let Some(thread) = desired_id.as_deref() {
        context.conversation.bind_native(thread)?;
    }
    let old_path = current_path.clone();
    context.state.thread_id = desired_id.clone();
    context.state.thread_path = desired_path.clone();
    context.runtime.thread_id = desired_id.clone();
    if desired_id != current_id {
        context.subscribed_thread_id = None;
        context.state.thread_subscription_attempts = 0;
        context.state.thread_subscription_last_error = None;
        context.state.thread_subscription_status = Some(
            derive_thread_subscription_status(context)
                .as_str()
                .to_string(),
        );
    }
    sync_thread_binding(
        config,
        old_path.as_deref(),
        desired_path.as_deref(),
        &context.state.session_id,
    );
    write_state_file(&context.state_file, &context.state)?;
    Ok(true)
}

impl CodexRuntimeTracker {
    fn mark_turn_started(&mut self, turn_id: Option<String>) {
        self.active_turn_id = turn_id;
        self.begin_turn_epoch();
        // A turn transition is real progress; adopting an epoch is not.
        self.note_active_turn_activity();
    }

    /// Start a local turn epoch if one is not already running. Called from any
    /// signal that a turn is live — including item events that arrive without a
    /// preceding well-formed `turn/started`.
    ///
    /// Adopting an epoch is deliberately not progress: a repeated unchanged
    /// `active` thread status must not keep resetting the silence clock, or a
    /// wedged turn would look alive forever.
    fn begin_turn_epoch(&mut self) {
        if self.turn_epoch.is_some() {
            return;
        }
        self.next_turn_epoch += 1;
        self.turn_epoch = Some(self.next_turn_epoch);
        let now = Instant::now();
        self.active_turn_started_at = Some(now);
        self.last_provider_progress_at = Some(now);
        self.stall_episode = None;
    }

    fn clear_active_turn(&mut self) {
        self.active_turn_id = None;
        self.turn_epoch = None;
        self.active_turn_started_at = None;
        self.last_provider_progress_at = None;
        self.stall_episode = None;
        self.last_rollout_len = None;
    }

    /// Record real provider progress. Returns true when this cleared a live stall
    /// episode, so the caller can emit the recovered phase immediately.
    fn note_active_turn_activity(&mut self) -> bool {
        if self.turn_epoch.is_none() {
            return false;
        }
        let was_stalled = self.stall_episode.is_some();
        self.last_provider_progress_at = Some(Instant::now());
        self.stall_episode = None;
        was_stalled
    }

    /// Evidence for the current stall episode. Reports only checkable facts; it
    /// never asserts a cause.
    fn stall_evidence(&self, provider_turn_id: Option<&str>) -> Option<Value> {
        let episode = self.stall_episode.as_ref()?;
        Some(json!({
            "turn_epoch": episode.turn_epoch,
            "provider_turn_id": provider_turn_id,
            "turn_identity_missing": provider_turn_id.is_none(),
            "trigger": episode.trigger.as_str(),
            "silent_ms": episode.silent_ms,
            "oldest_item_id": episode.oldest_item_id,
            "oldest_item_type": episode.oldest_item.as_ref().map(|item| item.item_type.clone()),
            "oldest_item_tool": episode
                .oldest_item
                .as_ref()
                .and_then(|item| item.tool_name.clone()),
            "oldest_item_age_ms": episode
                .oldest_item
                .as_ref()
                .map(|item| item.started_at.elapsed().as_millis() as u64),
            "active_item_count": self.active_items.len(),
            "stopped_process": episode.stopped_process.as_ref().map(|proc| json!({
                "pid": proc.pid,
                "ppid": proc.ppid,
                "pgid": proc.pgid,
                "stat": proc.stat,
                "command": proc.command,
                "matched_by": proc.matched_by,
            })),
        }))
    }

    fn touch_item(&mut self, item_id: &str) {
        if let Some(item) = self.active_items.get_mut(item_id) {
            item.last_event_at = Instant::now();
        }
    }

    fn oldest_silent_item(&self) -> Option<(&String, &ActiveCodexItem)> {
        self.active_items
            .iter()
            .min_by_key(|(_, item)| item.last_event_at)
    }

    fn silent_for(&self) -> Option<Duration> {
        self.last_provider_progress_at
            .or(self.active_turn_started_at)
            .map(|at| at.elapsed())
    }

    /// True when the silence clock has passed the corroborated threshold and a
    /// process inventory could still change the outcome. Keeps the scan off the
    /// hot path: nothing is spawned until a turn has actually gone quiet.
    fn stall_probe_needed(&self) -> bool {
        if self.turn_epoch.is_none()
            || self.attention_state.is_some()
            || self.stall_episode.is_some()
            || self.active_items.is_empty()
        {
            return false;
        }
        self.silent_for()
            .is_some_and(|silent| silent >= Duration::from_millis(CORROBORATED_STALL_MS))
    }

    fn handle_server_request(
        &mut self,
        method: &str,
        _params: &Value,
    ) -> Option<BridgeRuntimeUpdate> {
        self.note_active_turn_activity();
        self.attention_state = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                Some(CodexAttentionState::Approval {
                    tool_name: Some("shell".to_string()),
                })
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                Some(CodexAttentionState::Approval {
                    tool_name: Some("edit".to_string()),
                })
            }
            "item/permissions/requestApproval" => {
                Some(CodexAttentionState::Approval { tool_name: None })
            }
            "item/tool/requestUserInput" | "mcpServer/elicitation/request" => {
                Some(CodexAttentionState::UserInput)
            }
            _ => return None,
        };
        Some(self.current_phase_update())
    }

    fn handle_notification(&mut self, method: &str, params: &Value) -> Vec<BridgeRuntimeUpdate> {
        match method {
            "turn/started" => {
                self.mark_turn_started(extract_string(params, &["turn", "id"]));
                self.attention_state = None;
                self.active_items.clear();
                self.compaction_item = None;
                vec![self.current_phase_update()]
            }
            "turn/completed" => {
                self.clear_active_turn();
                self.attention_state = None;
                self.active_items.clear();
                self.compaction_item = None;
                vec![self.current_phase_update()]
            }
            "item/started" => self
                .track_started_item(params)
                .map(|update| vec![update])
                .unwrap_or_default(),
            "item/completed" => self
                .track_completed_item(params)
                .map(|update| vec![update])
                .unwrap_or_default(),
            "thread/status/changed" => self
                .track_thread_status(params)
                .map(|update| vec![update])
                .unwrap_or_default(),
            "item/agentMessage/delta"
            | "item/commandExecution/outputDelta"
            | "command/exec/outputDelta"
            | "item/fileChange/outputDelta"
            | "item/mcpToolCall/progress" => {
                if let Some(item_id) = extract_string(params, &["item_id"])
                    .or_else(|| extract_string(params, &["item", "id"]))
                    .or_else(|| extract_string(params, &["itemId"]))
                {
                    self.touch_item(&item_id);
                }
                if self.note_active_turn_activity() {
                    return vec![BridgeRuntimeUpdate::Progress, self.current_phase_update()];
                }
                vec![BridgeRuntimeUpdate::Progress]
            }
            _ => Vec::new(),
        }
    }

    fn track_started_item(&mut self, params: &Value) -> Option<BridgeRuntimeUpdate> {
        let item = params.get("item")?;
        let item_id = item.get("id").and_then(Value::as_str)?.to_string();
        let item_type = item.get("type").and_then(Value::as_str)?.to_string();
        // An item event is itself proof a turn is live, even if `turn/started`
        // never delivered a usable turn id.
        self.begin_turn_epoch();
        self.note_active_turn_activity();
        if item_type == "contextCompaction" {
            self.compaction_item = Some(item_id);
            return Some(self.current_phase_update());
        }
        if !item_supports_runtime_tracking(item_type.as_str(), item) {
            return None;
        }
        let tool_name = tracked_item_tool_name(item_type.as_str(), item);
        self.next_item_sequence += 1;
        let now = Instant::now();
        self.active_items.insert(
            item_id,
            ActiveCodexItem {
                item_type,
                tool_name,
                sequence: self.next_item_sequence,
                started_at: now,
                last_event_at: now,
            },
        );
        self.attention_state = None;
        Some(self.current_phase_update())
    }

    fn track_completed_item(&mut self, params: &Value) -> Option<BridgeRuntimeUpdate> {
        let item = params.get("item")?;
        let item_id = item.get("id").and_then(Value::as_str)?;
        self.begin_turn_epoch();
        self.note_active_turn_activity();
        if self.compaction_item.as_deref() == Some(item_id) {
            self.compaction_item = None;
            return Some(self.current_phase_update());
        }
        self.active_items.remove(item_id)?;
        Some(self.current_phase_update())
    }

    fn track_thread_status(&mut self, params: &Value) -> Option<BridgeRuntimeUpdate> {
        match extract_thread_status_type(params)?.as_str() {
            "idle" => {
                self.clear_active_turn();
                self.attention_state = None;
                self.active_items.clear();
                Some(self.current_phase_update())
            }
            "active" => {
                // Active thread status is attributable turn liveness; adopt it as a
                // local epoch when the provider never gave us a turn id.
                self.begin_turn_epoch();
                let flags = extract_thread_active_flags(params);
                if flags.iter().any(|flag| flag == "waitingOnApproval") {
                    let existing_tool = match self.attention_state.as_ref() {
                        Some(CodexAttentionState::Approval { tool_name }) => tool_name.clone(),
                        _ => None,
                    };
                    self.attention_state = Some(CodexAttentionState::Approval {
                        tool_name: self.primary_running_tool().or(existing_tool),
                    });
                } else if flags.iter().any(|flag| flag == "waitingOnUserInput") {
                    self.attention_state = Some(CodexAttentionState::UserInput);
                } else {
                    self.attention_state = None;
                }
                Some(self.current_phase_update())
            }
            _ => None,
        }
    }

    fn current_phase_update(&self) -> BridgeRuntimeUpdate {
        if let Some(episode) = self.stall_episode.as_ref() {
            return BridgeRuntimeUpdate::Phase {
                phase: "stalled",
                tool_name: episode
                    .oldest_item
                    .as_ref()
                    .and_then(|item| item.tool_name.clone()),
            };
        }
        if let Some(attention_state) = self.attention_state.as_ref() {
            return match attention_state {
                CodexAttentionState::Approval { tool_name } => BridgeRuntimeUpdate::Phase {
                    phase: "blocked",
                    tool_name: tool_name.clone(),
                },
                CodexAttentionState::UserInput => BridgeRuntimeUpdate::Phase {
                    phase: "needs_user",
                    tool_name: None,
                },
            };
        }
        if self.compaction_item.is_some() {
            return BridgeRuntimeUpdate::Phase {
                phase: crate::managed_phase_contract::PHASE_COMPACTING,
                tool_name: None,
            };
        }
        if let Some(tool_name) = self.primary_running_tool() {
            return BridgeRuntimeUpdate::Phase {
                phase: "running",
                tool_name: Some(tool_name),
            };
        }
        if self.turn_epoch.is_some() {
            return BridgeRuntimeUpdate::Phase {
                phase: "thinking",
                tool_name: None,
            };
        }
        BridgeRuntimeUpdate::Phase {
            phase: "idle",
            tool_name: None,
        }
    }

    /// One 30s keepalive tick. `rollout_len` is the observed length of the
    /// controlled thread's rollout file (`None` when it could not be read —
    /// missing evidence, which neither refreshes progress nor triggers a stall).
    /// `stopped_process` is the result of a process inventory, supplied only when
    /// `stall_probe_needed()` asked for one.
    fn keepalive_update(
        &mut self,
        rollout_len: Option<u64>,
        stopped_process: Option<StoppedProcessFact>,
    ) -> Option<BridgeRuntimeUpdate> {
        let entered_stall = self.refresh_stall_state(rollout_len, stopped_process);
        match self.current_phase_update() {
            BridgeRuntimeUpdate::Phase { phase, tool_name }
                if matches!(phase, "thinking" | "running" | "stalled") =>
            {
                // No notification is sent on entering a stall; the served
                // `Stalled` phase is the only signal.
                let _ = entered_stall;
                Some(BridgeRuntimeUpdate::Phase { phase, tool_name })
            }
            _ => None,
        }
    }

    /// Returns true when this tick newly entered a stall episode.
    fn refresh_stall_state(
        &mut self,
        rollout_len: Option<u64>,
        stopped_process: Option<StoppedProcessFact>,
    ) -> bool {
        let now = Instant::now();
        let previous_tick = self.last_keepalive_at.replace(now);

        let Some(turn_epoch) = self.turn_epoch else {
            self.stall_episode = None;
            self.last_rollout_len = None;
            return false;
        };

        // Rollout growth is real provider progress even when the bridge saw no
        // events, because the bridge opts out of token-usage and raw reasoning deltas.
        if let Some(len) = rollout_len {
            let grew = self.last_rollout_len.is_some_and(|prev| len > prev);
            self.last_rollout_len = Some(len);
            if grew {
                self.last_provider_progress_at = Some(now);
                self.stall_episode = None;
                return false;
            }
        }

        // A late tick means the machine slept or the runtime was starved. Rebase
        // the silence clock and skip this evaluation; a stall must accumulate a
        // fresh continuous window after wake.
        if previous_tick.is_some_and(|prev| {
            now.duration_since(prev) > Duration::from_millis(KEEPALIVE_LATE_TICK_MS)
        }) {
            self.last_provider_progress_at = Some(now);
            self.stall_episode = None;
            return false;
        }

        // Waiting on the user is quiescent, not stalled.
        if self.attention_state.is_some() {
            self.stall_episode = None;
            return false;
        }

        if self.stall_episode.is_some() {
            return false;
        }

        let Some(silent) = self.silent_for() else {
            return false;
        };

        let trigger = if stopped_process.is_some()
            && silent >= Duration::from_millis(CORROBORATED_STALL_MS)
        {
            StallTrigger::StoppedProcess
        } else if silent >= Duration::from_millis(PROLONGED_SILENCE_STALL_MS) {
            StallTrigger::ProlongedSilence
        } else {
            return false;
        };

        let (oldest_item_id, oldest_item) = match self.oldest_silent_item() {
            Some((id, item)) => (Some(id.clone()), Some(item.clone())),
            None => (None, None),
        };
        self.stall_episode = Some(StallEpisode {
            turn_epoch,
            trigger,
            silent_ms: silent.as_millis().min(u64::MAX as u128) as u64,
            oldest_item,
            oldest_item_id,
            stopped_process,
        });
        true
    }

    fn primary_running_tool(&self) -> Option<String> {
        self.active_items
            .values()
            .max_by_key(|item| item.sequence)
            .and_then(|item| item.tool_name.clone())
    }
}

fn reset_live_transcript_turn(context: &mut BridgeContext) {
    context.live_transcript_seq = 0;
    context.live_transcript_item_seq = 0;
    context.live_transcript_item_id = None;
    context.live_transcript_item_hint = None;
    context.live_transcript_text.clear();
    context.live_kinds.reset_turn();
}

/// The reasoning, tool and subagent state of the live lane for the current turn.
#[derive(Debug, Default)]
struct LiveKindsState {
    /// Orders reasoning deltas for the host, which drops one it has already applied. It lives as long as the
    /// bridge (reasoning is never stored, so a large starting value costs nothing) and starts at the clock so a
    /// restarted bridge never counts below what the host last saw.
    thinking_seq: u64,
    tool_seq: u64,
    last_tool_update: Option<Instant>,
    tools: BTreeMap<String, crate::codex_live_kinds::LiveToolItem>,
    tool_output: BTreeMap<String, String>,
}

/// A tool's running output is posted at most this often, the rate reply text is posted at.
const LIVE_TOOL_UPDATE_MIN_INTERVAL: Duration = Duration::from_millis(100);

impl LiveKindsState {
    fn reset_turn(&mut self) {
        self.tools.clear();
        self.tool_output.clear();
    }

    fn next_thinking_seq(&mut self) -> u64 {
        if self.thinking_seq == 0 {
            self.thinking_seq = Utc::now().timestamp_millis().max(1) as u64;
        }
        self.thinking_seq += 1;
        self.thinking_seq
    }

    /// The order number for the next tool post. A running-output update that follows the last one too closely gets
    /// none; a start or an end always does.
    fn next_tool_seq(&mut self, is_update: bool) -> Option<u64> {
        if is_update {
            let now = Instant::now();
            if self
                .last_tool_update
                .is_some_and(|last| now.duration_since(last) < LIVE_TOOL_UPDATE_MIN_INTERVAL)
            {
                return None;
            }
            self.last_tool_update = Some(now);
        }
        self.tool_seq += 1;
        Some(self.tool_seq)
    }
}

/// Post a reasoning summary delta as the raw app-server notification, which the host turns into a `thinking` preview.
fn post_live_thinking(context: &mut BridgeContext, method: &str, params: &Value) {
    let seq = context.live_kinds.next_thinking_seq();
    context.runtime.post_live_thinking(
        method,
        params,
        context.state.active_turn_id.as_deref(),
        seq,
    );
}

fn post_live_tool_item(context: &mut BridgeContext, method: &str, params: &Value) {
    let Some(item) = params.get("item") else {
        return;
    };
    let Some(tool) = crate::codex_live_kinds::live_tool_item(item) else {
        return;
    };
    let completed = method == "item/completed";
    let Some(seq) = context.live_kinds.next_tool_seq(false) else {
        return;
    };
    let status = extract_string(item, &["status"])
        .unwrap_or_else(|| if completed { "completed" } else { "inProgress" }.to_string());
    let output = if completed {
        let output = crate::codex_live_kinds::item_output(item)
            .or_else(|| context.live_kinds.tool_output.remove(&tool.item_id));
        context.live_kinds.tools.remove(&tool.item_id);
        output.unwrap_or_default()
    } else {
        context
            .live_kinds
            .tools
            .insert(tool.item_id.clone(), tool.clone());
        String::new()
    };
    context.runtime.post_live_tool(
        &tool,
        &output,
        &status,
        context.state.active_turn_id.as_deref(),
        seq,
        completed,
    );
}

fn post_live_tool_output(context: &mut BridgeContext, params: &Value) {
    let Some(item_id) = extract_string(params, &["itemId"]) else {
        return;
    };
    let Some(delta) = params.get("delta").and_then(Value::as_str) else {
        return;
    };
    let Some(tool) = context.live_kinds.tools.get(&item_id).cloned() else {
        return;
    };
    let output = context
        .live_kinds
        .tool_output
        .entry(item_id.clone())
        .or_default();
    output.push_str(delta);
    if output.len() > 2 * crate::status_slot::MAX_TOOL_TAIL_BYTES {
        *output = crate::status_slot::bounded_tool_tail(output).unwrap_or_default();
    }
    let output = output.clone();
    let Some(seq) = context.live_kinds.next_tool_seq(true) else {
        return;
    };
    context.runtime.post_live_tool(
        &tool,
        &output,
        "inProgress",
        context.state.active_turn_id.as_deref(),
        seq,
        false,
    );
}

fn extract_live_transcript_delta<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    match method {
        "item/agentMessage/delta" => params.get("delta").and_then(Value::as_str),
        _ => None,
    }
}

fn extract_live_transcript_item_id(params: &Value) -> Option<String> {
    extract_string(params, &["itemId"]).or_else(|| extract_string(params, &["item", "id"]))
}

fn extract_assistant_message_item_id(params: &Value) -> Option<String> {
    let item = params.get("item")?;
    let item_type = item.get("type").and_then(Value::as_str)?;
    if item_type != "assistantMessage" {
        return None;
    }
    extract_string(item, &["id"])
}

fn resolve_live_transcript_item_id(context: &BridgeContext, params: &Value) -> String {
    extract_live_transcript_item_id(params)
        .or_else(|| context.live_transcript_item_hint.clone())
        .or_else(|| context.live_transcript_item_id.clone())
        .unwrap_or_else(|| fallback_live_transcript_item_id(context))
}

fn fallback_live_transcript_item_id(context: &BridgeContext) -> String {
    let turn_id = context
        .state
        .active_turn_id
        .as_deref()
        .unwrap_or("unknown-turn");
    format!("{turn_id}:assistant")
}

fn latest_assistant_text_from_rollout(path: &Path) -> Option<String> {
    // This is a preview only. Archive ingestion still reads every record.
    let contents = read_tail(path, ROLLOUT_SCAN_BYTES).ok()?;
    for line in contents.rsplit(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(text) = assistant_text_from_rollout_event(&value) {
            return Some(text);
        }
    }
    None
}

async fn latest_assistant_text_from_rollout_for_completion(
    path: &Path,
    current_live_text: &str,
) -> Option<String> {
    let mut best = None;
    for attempt in 0..5 {
        if let Some(text) = latest_assistant_text_from_rollout(path) {
            let is_better = text.len() >= current_live_text.len()
                && (current_live_text.is_empty() || text.starts_with(current_live_text));
            if is_better {
                return Some(text);
            }
            best = Some(text);
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    if current_live_text.is_empty() {
        return best;
    }
    None
}

fn assistant_text_from_rollout_event(value: &Value) -> Option<String> {
    let payload = value.get("payload")?;
    match payload.get("type").and_then(Value::as_str) {
        Some("agent_message") => {
            let text = payload.get("message").and_then(Value::as_str)?.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Some("message") if payload.get("role").and_then(Value::as_str) == Some("assistant") => {
            let mut out = String::new();
            for item in payload.get("content").and_then(Value::as_array)? {
                if item.get("type").and_then(Value::as_str) != Some("output_text") {
                    continue;
                }
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
            let out = out.trim().to_string();
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn item_supports_runtime_tracking(item_type: &str, item: &Value) -> bool {
    match item_type {
        "commandExecution"
        | "fileChange"
        | "mcpToolCall"
        | "dynamicToolCall"
        | "collabAgentToolCall" => item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status == "inProgress"),
        _ => false,
    }
}

fn tracked_item_tool_name(item_type: &str, item: &Value) -> Option<String> {
    match item_type {
        "commandExecution" => Some("shell".to_string()),
        "fileChange" => Some("edit".to_string()),
        "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall" => {
            extract_string(item, &["tool"])
        }
        _ => None,
    }
}

fn extract_thread_status_type(params: &Value) -> Option<String> {
    extract_string(params, &["status", "type"])
        .or_else(|| extract_string(params, &["thread", "status", "type"]))
}

fn extract_thread_active_flags(params: &Value) -> Vec<String> {
    let status = params
        .get("status")
        .or_else(|| params.get("thread").and_then(|thread| thread.get("status")));
    status
        .and_then(|value| value.get("activeFlags"))
        .and_then(Value::as_array)
        .map(|flags| {
            flags
                .iter()
                .filter_map(|value| value.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

async fn emit_runtime_updates(
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
    updates: Vec<BridgeRuntimeUpdate>,
) {
    for update in updates {
        match update {
            BridgeRuntimeUpdate::Phase { phase, tool_name } => {
                let pause_request_still_pending = matches!(phase, "running" | "thinking")
                    && !context.pending_pause_requests.lock().await.is_empty();
                let stall_evidence = (phase == "stalled").then(|| {
                    context
                        .runtime_tracker
                        .stall_evidence(context.state.active_turn_id.as_deref())
                });
                context
                    .runtime
                    .post_phase(
                        phase,
                        format!(
                            "bridge:{phase}:{}:{}",
                            context.state.session_id,
                            Uuid::new_v4()
                        ),
                        tool_name,
                        pause_request_still_pending,
                        stall_evidence.flatten(),
                    )
                    .await;
            }
            BridgeRuntimeUpdate::Progress => {
                if let Some(path) = context.state.thread_path.as_deref() {
                    wake_daemon_for_transcript(
                        config,
                        path,
                        "running",
                        "progress",
                        context.state.active_turn_id.as_deref(),
                    );
                }
                if should_emit_progress(context.last_progress_emit, DEFAULT_PROGRESS_THROTTLE_MS) {
                    context.last_progress_emit = Some(Instant::now());
                    context
                        .runtime
                        .post_progress(format!(
                            "bridge:progress:{}:{}",
                            context.state.session_id,
                            Uuid::new_v4()
                        ))
                        .await;
                }
            }
        }
    }
}

/// True when the recorded wrapper pid is still running as the same process.
///
/// Start-time matching is what makes this safe: pids recycle, and a recycled
/// pid that happened to match would keep debris alive indefinitely. A bridge
/// with no recorded owner returns false here; the ownership rule treats that
/// case as unprovable rather than dead, so it is never killed on this alone.
/// Observe ownership from one coherent process inventory.
///
/// Returns `None` when `ps` itself failed. That is the difference between "the
/// wrapper is gone" and "we could not look", and conflating them is how a
/// transient scan failure would terminate live work. `process_identity`
/// documents the same rule for durable reconcilers.
fn observe_ownership(
    owner_pid: Option<u32>,
    recorded_start_time: Option<&str>,
    ws_url: Option<&str>,
) -> Option<(bool, bool)> {
    let facts = crate::process_identity::try_collect_process_facts_by_pid()?;

    let owner_alive = match owner_pid {
        None => false,
        Some(pid) => match facts.get(&pid) {
            None => false,
            Some(fact) => match recorded_start_time {
                Some(recorded) if !recorded.trim().is_empty() => {
                    crate::process_identity::lstart_matches_recorded(fact, recorded)
                }
                // No start time was readable at launch, so pid presence is the
                // only evidence there is. Treating that as dead would end a
                // live session on missing evidence.
                _ => true,
            },
        },
    };

    // A codex TUI is launched with `--remote <ws_url>`, so a live process
    // carrying both strings is an attached terminal. This is an argv proxy
    // rather than a socket check: it can keep a bridge alive for a hung or
    // stopped TUI, which errs toward preserving a session rather than ending
    // one. Cross-checked against raw socket state across nine live bridges
    // with no disagreement.
    let terminal_attached = ws_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some_and(|ws| {
            facts
                .values()
                .any(|fact| fact.command.contains(ws) && fact.command.contains("--remote"))
        });

    Some((owner_alive, terminal_attached))
}

/// Observed length of the controlled thread's rollout file. `None` means the file
/// could not be read — missing evidence, never treated as silence or as progress.
fn observe_rollout_len(context: &BridgeContext) -> Option<u64> {
    let path = context.state.thread_path.as_deref()?;
    std::fs::metadata(path).ok().map(|meta| meta.len())
}

/// Look for an owned command subprocess that is stopped or zombied. Ownership
/// requires the recorded app-server PID to still be the same process (guarding
/// PID reuse) and the candidate to be either a descendant or a member of the
/// app-server's recorded process group.
fn probe_stopped_owned_process(context: &BridgeContext) -> Option<StoppedProcessFact> {
    let app_server_pid = context.state.app_server_pid?;
    let fact = crate::process_identity::try_collect_process_fact(app_server_pid)?;
    if let Some(recorded) = context.state.app_server_process_start_time.as_deref() {
        if !crate::process_identity::lstart_matches_recorded(&fact, recorded) {
            // PID was reused by an unrelated process; this inventory proves nothing.
            return None;
        }
    }
    let entries = crate::process_identity::try_collect_process_lineage()?;
    crate::process_identity::owned_processes(
        &entries,
        app_server_pid,
        context.state.app_server_pgid,
    )
    .into_iter()
    .find(|(entry, _)| entry.is_stopped_or_zombie())
    .map(|(entry, matched_by)| StoppedProcessFact {
        pid: entry.pid,
        ppid: entry.ppid,
        pgid: entry.pgid,
        stat: entry.stat.clone(),
        command: entry.command.clone(),
        matched_by,
    })
}

async fn emit_runtime_keepalive(config: &BridgeRunConfig, context: &mut BridgeContext) {
    let rollout_len = observe_rollout_len(context);
    let stopped_process = if context.runtime_tracker.stall_probe_needed() {
        probe_stopped_owned_process(context)
    } else {
        None
    };
    if let Some(update) = context
        .runtime_tracker
        .keepalive_update(rollout_len, stopped_process)
    {
        emit_runtime_updates(config, context, vec![update]).await;
    }
}

async fn fail_pending_pause_requests(
    context: &mut BridgeContext,
    status: &str,
    response_text: &str,
) {
    let pending: Vec<PendingProviderRequest> = {
        let mut guard = context.pending_pause_requests.lock().await;
        let pending = guard.values().cloned().collect();
        guard.clear();
        pending
    };
    if pending.is_empty() {
        return;
    }
    for request in pending {
        context.runtime.post_pause_resolution(
            &request,
            status,
            json!({ "message": response_text }),
            Some(response_text.to_string()),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveIngest {
    Delivered,
    /// Refused for a reason resending cannot fix (a 4xx other than 429).
    Dropped,
    /// Timed out, failed to connect or got a 5xx or 429.
    Retry,
}

fn spawn_runtime_event_worker(
    sink: BridgeRuntimeSink,
    mut rx: mpsc::UnboundedReceiver<Vec<Value>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(first_batch) = rx.recv().await {
            let mut batches = vec![first_batch];
            while let Ok(next_batch) = rx.try_recv() {
                batches.push(next_batch);
            }
            let events = coalesce_runtime_event_batches(batches);
            sink.post_runtime_events_blocking(events).await;
        }
    })
}

fn spawn_live_runtime_event_worker(
    sink: BridgeRuntimeSink,
    rx: mpsc::UnboundedReceiver<Vec<Value>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_live_runtime_event_worker(
        sink,
        rx,
        LIVE_RUNTIME_EVENT_RETRY_DELAYS_MS,
    ))
}

/// Deliver live transcript snapshots, newest first, without ever making fresh text wait on stale text.
///
/// Every live event carries the whole reply so far, so a newer snapshot supersedes every older one. A failed POST
/// therefore keeps its events only to merge them with whatever arrived meanwhile (`coalesce_runtime_event_batches`
/// keeps the highest sequence per item) and sends that merge after a short pause. It used to retry the stale batch on
/// the shared retry schedule (100 ms, 500 ms, 1 s, 2.5 s, ...) while every newer snapshot queued behind it, so one slow
/// or failed request froze the live preview for seconds and then released it all at once. Snapshots still unsent after
/// the delays run out are dropped: the durable transcript path carries the text the live lane cannot.
async fn run_live_runtime_event_worker(
    sink: BridgeRuntimeSink,
    mut rx: mpsc::UnboundedReceiver<Vec<Value>>,
    retry_delays_ms: &[u64],
) {
    let mut carried: Vec<Value> = Vec::new();
    let mut failures = 0usize;
    loop {
        let mut batches = Vec::new();
        if carried.is_empty() {
            match rx.recv().await {
                Some(first_batch) => batches.push(first_batch),
                None => break,
            }
        } else {
            batches.push(std::mem::take(&mut carried));
        }
        while let Ok(next_batch) = rx.try_recv() {
            batches.push(next_batch);
        }
        let events = coalesce_runtime_event_batches(batches);
        match sink.post_runtime_events_live_once(&events).await {
            LiveIngest::Retry => match retry_delays_ms.get(failures) {
                Some(delay_ms) => {
                    failures += 1;
                    carried = events;
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
                None => {
                    eprintln!(
                        "[codex-bridge] live runtime ingest gave up after {failures} retries; newer snapshots follow"
                    );
                    failures = 0;
                }
            },
            LiveIngest::Delivered | LiveIngest::Dropped => failures = 0,
        }
    }
}

fn coalesce_runtime_event_batches(batches: Vec<Vec<Value>>) -> Vec<Value> {
    let mut events = Vec::new();
    let mut live_events: BTreeMap<String, Value> = BTreeMap::new();

    for batch in batches {
        for event in batch {
            if let Some(key) = live_transcript_event_key(&event) {
                let next_seq = live_transcript_event_seq(&event);
                let should_replace = live_events
                    .get(&key)
                    .map(|existing| next_seq >= live_transcript_event_seq(existing))
                    .unwrap_or(true);
                if should_replace {
                    live_events.insert(key, event);
                }
            } else {
                events.push(event);
            }
        }
    }

    events.extend(live_events.into_values());
    events
}

fn live_transcript_event_key(event: &Value) -> Option<String> {
    if event.get("source").and_then(Value::as_str) != Some("codex_bridge_live") {
        return None;
    }
    let payload = event.get("payload")?;
    if payload.get("progress_kind").and_then(Value::as_str) != Some("bridge_live_transcript_delta")
    {
        return None;
    }
    let runtime_key = event
        .get("runtime_key")
        .and_then(Value::as_str)
        .unwrap_or("unknown-runtime");
    let thread_id = payload
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown-thread");
    let turn_id = payload
        .get("turn_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown-turn");
    let item_id = payload
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown-item");
    Some(format!("{runtime_key}:{thread_id}:{turn_id}:{item_id}"))
}

fn live_transcript_event_seq(event: &Value) -> u64 {
    event
        .get("payload")
        .and_then(|payload| payload.get("seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

impl BridgeRuntimeSink {
    async fn post_phase(
        &self,
        phase: &str,
        dedupe_key: String,
        tool_name: Option<String>,
        pause_request_still_pending: bool,
        stall_evidence: Option<Value>,
    ) {
        let observed_at = Utc::now();
        self.persist_local_phase(phase, tool_name.clone(), observed_at);
        if let Some(evidence) = stall_evidence.as_ref() {
            // The bridge log is the local forensic record; the runtime event below
            // is the durable served one. Both, because a wedge is usually
            // diagnosed after the process is gone.
            eprintln!("[codex-bridge] stall detected {evidence}");
        }
        // freshness_ms omitted — backend PHASE_FRESHNESS is the single source of truth.
        self.post_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": BRIDGE_RUNTIME_SOURCE,
            "kind": "phase_signal",
            "phase": phase,
            "tool_name": tool_name,
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": dedupe_key,
            "payload": {
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "pause_request_still_pending": pause_request_still_pending,
                "stall": stall_evidence,
            }
        })]);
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
            BRIDGE_RUNTIME_SOURCE,
            &observed_at.to_rfc3339(),
            self.run_id.as_deref(),
        ) {
            eprintln!(
                "[codex-bridge] enqueue local phase failed for {}: {err}",
                self.session_id
            );
        }
    }

    async fn post_progress(&self, dedupe_key: String) {
        self.post_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": BRIDGE_RUNTIME_SOURCE,
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": dedupe_key,
            "payload": {
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
            }
        })]);
    }

    fn post_pause_request(&self, pending: &PendingProviderRequest, kind: &str, can_respond: bool) {
        let observed_at = Utc::now();
        self.post_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": BRIDGE_RUNTIME_SOURCE,
            "kind": "pause_request",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": format!(
                "bridge:pause_request:{}:{}",
                self.session_id,
                pending.provider_request_id
            ),
            "payload": {
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "request_key": pending.request_key,
                "provider_request_id": pending.provider_request_id,
                "provider_ref": pause_provider_ref(pending),
                "kind": kind,
                "title": pause_request_title(&pending.method, &pending.params),
                "summary": pause_request_summary(&pending.method, &pending.params),
                "request_payload": pause_request_payload(&pending.method, &pending.params),
                "can_respond": can_respond,
                "single_active": true,
            }
        })]);
    }

    fn post_pause_resolution(
        &self,
        pending: &PendingProviderRequest,
        status: &str,
        response_payload: Value,
        response_text: Option<String>,
    ) {
        let observed_at = Utc::now();
        self.post_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": BRIDGE_RUNTIME_SOURCE,
            "kind": "pause_resolution",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": format!(
                "bridge:pause_resolution:{}:{}:{}",
                self.session_id,
                pending.provider_request_id,
                Uuid::new_v4()
            ),
            "payload": {
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "request_key": pending.request_key,
                "provider_request_id": pending.provider_request_id,
                "provider_ref": pause_provider_ref(pending),
                "status": status,
                "response_payload": response_payload,
                "response_text": response_text,
            }
        })]);
    }

    async fn post_live_transcript_delta(
        &self,
        method: &str,
        delta: &str,
        turn_id: Option<&str>,
        item_id: &str,
        seq: u64,
        item_seq: u64,
        live_text: &str,
    ) {
        info!(
            target: "codex_bridge::live_transcript",
            session_id = %self.session_id,
            seq,
            item_seq,
            item_id,
            method,
            delta_len = delta.len(),
            text_len = live_text.len(),
            "live_transcript flush"
        );
        self.post_live_runtime_events_background(vec![self.live_transcript_delta_event(
            method,
            delta,
            turn_id,
            item_id,
            seq,
            item_seq,
            live_text,
            false,
            Utc::now(),
        )]);
    }

    async fn post_live_transcript_completed(
        &self,
        turn_id: Option<&str>,
        item_id: &str,
        seq: u64,
        item_seq: u64,
        live_text: &str,
    ) {
        info!(
            target: "codex_bridge::live_transcript",
            session_id = %self.session_id,
            seq,
            item_seq,
            item_id,
            text_len = live_text.len(),
            "live_transcript completed"
        );
        self.post_live_runtime_events_background(vec![self.live_transcript_delta_event(
            "turn/completed",
            "",
            turn_id,
            item_id,
            seq,
            item_seq,
            live_text,
            true,
            Utc::now(),
        )]);
    }

    fn live_transcript_delta_event(
        &self,
        method: &str,
        delta: &str,
        turn_id: Option<&str>,
        item_id: &str,
        seq: u64,
        item_seq: u64,
        live_text: &str,
        turn_completed: bool,
        observed_at: chrono::DateTime<Utc>,
    ) -> Value {
        let thread_id = self.thread_id.as_deref().unwrap_or("unknown-thread");
        let turn_id = turn_id.unwrap_or("unknown-turn");
        json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_bridge_live",
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": format!(
                "bridge:live:{}:{}:{}:{}:{}",
                self.session_id,
                thread_id,
                turn_id,
                item_id,
                seq
            ),
            "payload": {
                "progress_kind": "bridge_live_transcript_delta",
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "turn_id": turn_id,
                "item_id": item_id,
                "seq": seq,
                "item_seq": item_seq,
                "method": method,
                "delta": delta,
                "live_text": live_text,
                "turn_completed": turn_completed,
            }
        })
    }

    /// A reasoning summary delta, posted as the raw notification (the shape Console posts).
    fn post_live_thinking(&self, method: &str, params: &Value, turn_id: Option<&str>, seq: u64) {
        let thread_id = self.thread_id.as_deref().unwrap_or("unknown-thread");
        let turn_id = turn_id.unwrap_or("unknown-turn");
        self.post_live_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_app_server",
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("bridge:thinking:{}:{}:{}:{}", self.session_id, thread_id, turn_id, seq),
            "payload": {
                "progress_kind": "codex_app_server_jsonrpc",
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "turn_id": turn_id,
                "seq": seq,
                "event": {"method": method, "params": params},
            }
        })]);
    }

    /// A tool or subagent call, posted as its own event (never merged with another) so a call that starts and ends
    /// within one beat is still seen.
    fn post_live_tool(
        &self,
        tool: &crate::codex_live_kinds::LiveToolItem,
        output: &str,
        status: &str,
        turn_id: Option<&str>,
        seq: u64,
        completed: bool,
    ) {
        let thread_id = self.thread_id.as_deref().unwrap_or("unknown-thread");
        let turn_id = turn_id.unwrap_or("unknown-turn");
        self.post_live_runtime_events_background(vec![json!({
            "runtime_key": format!("codex:{}", self.session_id),
            "session_id": self.session_id,
            "run_id": self.run_id,
            "provider": "codex",
            "device_id": self.machine_name,
            "source": "codex_bridge_live",
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("bridge:tool:{}:{}:{}:{}:{}", self.session_id, thread_id, turn_id, tool.item_id, seq),
            "payload": {
                "progress_kind": "console_live_tool_item",
                "managed_transport": "codex_app_server",
                "thread_id": self.thread_id,
                "turn_id": turn_id,
                "item_id": tool.item_id,
                "tool_name": tool.name,
                "command": tool.summary,
                "output": crate::status_slot::bounded_tool_tail(output).unwrap_or_default(),
                "status": status,
                "seq": seq,
                "completed": completed,
            }
        })]);
    }

    fn post_live_runtime_events_background(&self, events: Vec<Value>) {
        let mut events = events;
        if let Some(tx) = &self.live_runtime_tx {
            match tx.send(events) {
                Ok(()) => return,
                Err(err) => {
                    events = err.0;
                }
            }
        }
        let sink = self.clone();
        tokio::spawn(async move {
            sink.post_runtime_events_live(events).await;
        });
    }

    fn post_runtime_events_background(&self, events: Vec<Value>) {
        let mut events = events;
        if let Some(tx) = &self.runtime_tx {
            match tx.send(events) {
                Ok(()) => return,
                Err(err) => {
                    events = err.0;
                }
            }
        }
        let sink = self.clone();
        tokio::spawn(async move {
            sink.post_runtime_events_blocking(events).await;
        });
    }

    /// Fallback for a sink with no live worker: one attempt, then the ordered retry path.
    async fn post_runtime_events_live(&self, events: Vec<Value>) {
        if self.post_runtime_events_live_once(&events).await == LiveIngest::Retry {
            self.post_runtime_events_blocking(events).await;
        }
    }

    async fn post_runtime_events_live_once(&self, events: &[Value]) -> LiveIngest {
        let url = format!(
            "{}/api/agents/runtime/events/batch",
            self.api_url.trim_end_matches('/')
        );
        let started = Instant::now();
        match self
            .http
            .post(&url)
            .header("X-Agents-Token", &self.api_token)
            .tag_request("runtime/events/batch")
            .timeout(LIVE_RUNTIME_EVENT_TIMEOUT)
            .json(&json!({ "events": events }))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                let elapsed_ms = started.elapsed().as_millis();
                let queue_wait_ms =
                    parse_runtime_timing_header(response.headers(), "X-Runtime-Queue-Wait-Ms");
                let exec_ms = parse_runtime_timing_header(response.headers(), "X-Runtime-Exec-Ms");
                if elapsed_ms > LIVE_RUNTIME_EVENT_SLOW_LOG_MS
                    || queue_wait_ms.is_some_and(|value| value > 100.0)
                    || exec_ms.is_some_and(|value| value > 250.0)
                {
                    eprintln!(
                        "[codex-bridge] live runtime ingest slow elapsed_ms={elapsed_ms} queue_wait_ms={queue_wait_ms:?} exec_ms={exec_ms:?} event_count={}",
                        events.len()
                    );
                }
                LiveIngest::Delivered
            }
            Ok(response) => {
                let status = response.status();
                let retryable = status.is_server_error() || status.as_u16() == 429;
                let body = response.text().await.unwrap_or_default();
                if retryable {
                    eprintln!(
                        "[codex-bridge] live runtime ingest retrying after {status}: {}",
                        truncate_tail_chars(&body, 512)
                    );
                    LiveIngest::Retry
                } else {
                    eprintln!(
                        "[codex-bridge] live runtime ingest dropped: {status} {}",
                        truncate_tail_chars(&body, 512)
                    );
                    LiveIngest::Dropped
                }
            }
            Err(err) => {
                eprintln!(
                    "[codex-bridge] live runtime ingest retrying after error: {err} (after {} ms)",
                    started.elapsed().as_millis()
                );
                LiveIngest::Retry
            }
        }
    }

    async fn post_runtime_events_blocking(&self, events: Vec<Value>) {
        let url = format!(
            "{}/api/agents/runtime/events/batch",
            self.api_url.trim_end_matches('/')
        );
        for (attempt, retry_delay_ms) in RUNTIME_EVENT_RETRY_DELAYS_MS
            .iter()
            .copied()
            .chain(std::iter::once(0))
            .enumerate()
        {
            let response = match self
                .http
                .post(&url)
                .header("X-Agents-Token", &self.api_token)
                .tag_request("runtime/events/batch")
                .json(&json!({ "events": events.clone() }))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    if retry_delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
                        continue;
                    }
                    eprintln!("[codex-bridge] runtime ingest network error: {e}");
                    return;
                }
            };
            if response.status().is_success() {
                return;
            }
            let status = response.status();
            let retryable = status.is_server_error() || status.as_u16() == 429;
            let body = response.text().await.unwrap_or_default();
            if retryable && retry_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
                continue;
            }
            eprintln!(
                "[codex-bridge] runtime ingest failed after {} attempts: {status} {}",
                attempt + 1,
                truncate_tail_chars(&body, 512)
            );
            return;
        }
    }
}

fn parse_runtime_timing_header(headers: &HeaderMap, name: &'static str) -> Option<f64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn should_emit_progress(last_emit: Option<Instant>, throttle_ms: u64) -> bool {
    match last_emit {
        None => true,
        Some(last) => last.elapsed() >= Duration::from_millis(throttle_ms),
    }
}

fn record_first_failure(state: &mut BridgeStateFile, kind: &str, detail: &str) {
    if state.first_failure_kind.is_some() {
        return;
    }
    state.first_failure_kind = Some(kind.to_string());
    state.first_failure_at = Some(Utc::now().to_rfc3339());
    state.first_failure_detail = Some(detail.chars().take(1000).collect());
}

/// Records that the bridge lost its upstream connection. This is a degraded
/// connection, not a closed run: process death is never inferred from a lost
/// transport, and the first failure observation is kept so later teardown
/// cannot overwrite the cause.
fn mark_provider_transport_lost(context: &mut BridgeContext, detail: &str) -> Result<()> {
    record_first_failure(&mut context.state, FAILURE_PROVIDER_TRANSPORT_LOST, detail);
    context.state.status = "degraded".to_string();
    context.state.last_error = Some(detail.to_string());
    write_state_file(&context.state_file, &context.state)
}

/// The TUI lost its relay (`terminal_disconnected`). This is a non-terminal
/// observation: it never closes the run, and the bounded TUI reattach loop may
/// still bring the terminal back.
fn mark_tui_detached(context: &mut BridgeContext) -> Result<()> {
    context.state.owner_pid = None;
    context.state.owner_process_start_time = None;
    context.state.owner_detached = true;
    context.state.terminal_disconnected_at = Some(Utc::now().to_rfc3339());
    write_state_file_durable(&context.state_file, &context.state)
        .context("committing Codex terminal detach")
}

fn mark_tui_attached(
    context: &mut BridgeContext,
    owner_pid: u32,
    owner_process_start_time: String,
) -> Result<()> {
    context.state.owner_pid = Some(owner_pid);
    context.state.owner_process_start_time = Some(owner_process_start_time);
    context.state.owner_detached = false;
    context.state.terminal_disconnected_at = None;
    write_state_file_durable(&context.state_file, &context.state)
        .context("committing Codex terminal attachment")
}

fn exit_status_metadata(status: &ExitStatus) -> (Option<i32>, Option<i32>) {
    let exit_code = status.code();
    #[cfg(unix)]
    let exit_signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let exit_signal = None;
    (exit_code, exit_signal)
}

fn commit_bridge_terminal(
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
    terminal_state: &str,
    terminal_reason: &str,
    terminal_reason_raw: Option<&str>,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
) -> Result<()> {
    crate::codex_teardown::stamp_terminal_commit(
        &mut context.state,
        config.machine_name.as_deref(),
        terminal_state,
        terminal_reason,
        terminal_reason_raw,
        exit_code,
        exit_signal,
        BRIDGE_RUNTIME_SOURCE,
    );
    write_state_file_durable(&context.state_file, &context.state)
        .context("committing Codex terminal state")?;
    match crate::config::get_agent_runtime_events_outbox_dir() {
        Ok(outbox_dir) => {
            match crate::codex_teardown::publish_terminal_event(&outbox_dir, &context.state) {
                Ok(()) => {
                    context.state.terminal_published = true;
                    if let Err(error) = write_state_file(&context.state_file, &context.state) {
                        eprintln!(
                            "[codex-bridge] could not mark terminal event published: {error:#}"
                        );
                    }
                }
                Err(error) => {
                    eprintln!(
                        "[codex-bridge] terminal event enqueue failed, leaving for reconciliation: {error:#}"
                    );
                }
            }
        }
        Err(error) => {
            eprintln!(
                "[codex-bridge] could not resolve runtime-events outbox, leaving for reconciliation: {error:#}"
            );
        }
    }
    if let Some(path) = context.state.thread_path.as_deref() {
        wake_daemon_for_transcript(config, path, "idle", terminal_reason, None);
    }
    context
        .runtime
        .persist_local_phase("finished", None, Utc::now());
    Ok(())
}

async fn commit_owned_child_exit(
    config: &BridgeRunConfig,
    client: &mut RpcClient,
    context: &mut BridgeContext,
    status: ExitStatus,
) -> Result<()> {
    let detail = format!("Codex app-server exited with status {status}");
    record_first_failure(&mut context.state, TERMINAL_REASON_PROVIDER_EXIT, &detail);
    let (exit_code, exit_signal) = exit_status_metadata(&status);
    fail_pending_pause_requests(
        context,
        "failed",
        "Codex app-server exited before the request completed.",
    )
    .await;
    crate::codex_attachments::cleanup_session_tmpdir(&context.state.session_id);
    let cleanup = shutdown_child(client).await;
    cleanup?;
    let commit = commit_bridge_terminal(
        config,
        context,
        TERMINAL_REASON_PROCESS_GONE,
        TERMINAL_REASON_PROVIDER_EXIT,
        None,
        exit_code,
        exit_signal,
    );
    commit?;
    eprintln!("[codex-bridge] {detail}; committed provider_exit");
    Ok(())
}

fn update_bridge_error(context: &mut BridgeContext, error: &str) -> Result<()> {
    context.state.status = "error".to_string();
    context.state.last_error = Some(error.to_string());
    write_state_file(&context.state_file, &context.state)
}

async fn shutdown_child(client: &mut RpcClient) -> Result<()> {
    let pgid = client.child_pgid.filter(|value| *value > 0);
    let outcome = match client.child {
        Some(ref mut child) => {
            crate::process_group::shutdown_owned_child(child, pgid, CHILD_SHUTDOWN_GRACE_PERIOD)
                .await
        }
        None => match pgid {
            Some(pgid) => {
                crate::process_group::shutdown_group(pgid, CHILD_SHUTDOWN_GRACE_PERIOD).await
            }
            None => crate::process_group::GroupShutdown::Absent,
        },
    };
    if !outcome.is_gone() {
        bail!(
            "app-server process group {} survived SIGKILL",
            pgid.unwrap_or_default()
        );
    }
    Ok(())
}

async fn observe_owned_child_exit(
    client: &mut RpcClient,
    grace: Duration,
) -> Result<Option<ExitStatus>> {
    let Some(child) = client.child.as_mut() else {
        return Ok(None);
    };
    if let Some(status) = child.try_wait()? {
        return Ok(Some(status));
    }
    if grace.is_zero() {
        return Ok(None);
    }
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(status) => Ok(Some(status?)),
        Err(_) => Ok(None),
    }
}

async fn capture_owned_child_start_time(pid: u32) -> Option<String> {
    for _ in 0..5 {
        if let Some(fact) = crate::process_identity::try_collect_process_fact(pid) {
            let start = fact.lstart.trim();
            if !start.is_empty() {
                return Some(start.to_string());
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

async fn handle_bridge_followup(
    config: &BridgeRunConfig,
    client: &mut RpcClient,
    context: &mut BridgeContext,
    followup: BridgeFollowup,
) -> Result<()> {
    let mut followup = followup;
    loop {
        match followup {
            BridgeFollowup::InspectThread { thread_id } => {
                let controlled_thread = context.state.thread_id.clone();
                let request_id = client.ids.peek();
                let response = tokio::time::timeout(
                    Duration::from_secs(5),
                    send_request_with_runtime(
                        client,
                        "thread/read",
                        json!({"threadId": thread_id, "includeTurns": false}),
                        config,
                        context,
                    ),
                )
                .await;
                if response.is_err() {
                    let _ = client.ids.settle(request_id);
                }
                // A real TUI switch received during the read takes precedence.
                // Its followup was deferred by send_request_with_runtime.
                if context.state.thread_id != controlled_thread {
                    let Some(next) = subscribe_current_thread_without_path(context)? else {
                        return Ok(());
                    };
                    followup = next;
                    continue;
                }
                let response = match response {
                    Ok(Ok(response)) => response,
                    Ok(Err(error)) => {
                        eprintln!(
                            "[codex-bridge] could not classify foreign thread {thread_id}: {error}"
                        );
                        return Ok(());
                    }
                    Err(_) => {
                        eprintln!(
                            "[codex-bridge] timed out classifying foreign thread {thread_id}"
                        );
                        return Ok(());
                    }
                };
                let Some(thread) = response.get("thread") else {
                    return Ok(());
                };
                if thread.get("id").and_then(Value::as_str) != Some(thread_id.as_str()) {
                    return Ok(());
                }
                if codex_thread_value_is_subagent(thread) {
                    context.rejected_thread_ids.insert(thread_id);
                    return Ok(());
                }
                if !codex_thread_value_has_primary_source(thread) {
                    return Ok(());
                }
                let verified_status = json!({
                    "method": "thread/status/changed",
                    "params": {"thread": thread},
                });
                let Some(next) = process_notification(&verified_status, config, context).await?
                else {
                    return Ok(());
                };
                followup = next;
            }
            BridgeFollowup::SubscribeThread {
                thread_id,
                thread_path,
            } => {
                let mut requested_thread_id = thread_id;
                let mut requested_thread_path = thread_path;
                let mut params =
                    thread_resume_params(&requested_thread_id, requested_thread_path.as_deref());
                let mut last_error = None;
                for attempt in 0..=THREAD_SUBSCRIBE_RETRY_ATTEMPTS {
                    context.state.thread_subscription_attempts =
                        context.state.thread_subscription_attempts.saturating_add(1);
                    update_thread_subscription_tracking(
                        context,
                        ThreadSubscriptionStatus::Subscribing,
                        None,
                    )?;
                    match send_request_with_runtime(
                        client,
                        "thread/resume",
                        params.clone(),
                        config,
                        context,
                    )
                    .await
                    {
                        Ok(response) => {
                            let resume_thread =
                                response.get("thread").cloned().unwrap_or(Value::Null);
                            if let Some(subagent) =
                                codex_thread_value_subagent_source(&resume_thread)
                            {
                                let resume_thread_id = extract_string(&resume_thread, &["id"])
                                    .unwrap_or_else(|| requested_thread_id.clone());
                                if let Some(parent_thread_id) = subagent
                                    .parent_thread_id
                                    .filter(|parent| parent != &resume_thread_id)
                                {
                                    context.rejected_thread_ids.insert(resume_thread_id.clone());
                                    if attempt < THREAD_SUBSCRIBE_RETRY_ATTEMPTS {
                                        eprintln!(
                                        "[codex-bridge] redirected resumed Codex subagent {resume_thread_id} to primary parent {parent_thread_id}"
                                    );
                                        requested_thread_id = parent_thread_id;
                                        requested_thread_path = None;
                                        params = thread_resume_params(&requested_thread_id, None);
                                        continue;
                                    }
                                }
                                let error_text = format!(
                                "thread/resume returned Codex subagent thread {resume_thread_id} without a usable parent; refusing to adopt as managed primary"
                            );
                                context.rejected_thread_ids.insert(resume_thread_id);
                                update_thread_subscription_tracking(
                                    context,
                                    ThreadSubscriptionStatus::Failed,
                                    Some(error_text.clone()),
                                )?;
                                bail!("{error_text}");
                            }
                            let resume_thread_id = extract_string(&resume_thread, &["id"])
                                .or_else(|| Some(requested_thread_id.clone()));
                            let resume_thread_path = extract_string(&resume_thread, &["path"])
                                .or_else(|| requested_thread_path.clone());
                            let _ = adopt_thread_identity(
                                config,
                                context,
                                resume_thread_id,
                                resume_thread_path,
                                true,
                            )?;
                            apply_thread_resume_snapshot(config, context, &response).await?;
                            context.subscribed_thread_id = context.state.thread_id.clone();
                            update_thread_subscription_tracking(
                                context,
                                ThreadSubscriptionStatus::Subscribed,
                                None,
                            )?;
                            return Ok(());
                        }
                        Err(err) => {
                            let error_text = err.to_string();
                            // Upstream can emit `thread/started` before the rollout file is
                            // materialized, and the running-thread resume path can also see the
                            // rollout file before its initial contents land on disk.
                            let retryable = is_retryable_thread_subscription_error(&error_text);
                            let status = if retryable {
                                ThreadSubscriptionStatus::Retrying
                            } else {
                                ThreadSubscriptionStatus::Failed
                            };
                            update_thread_subscription_tracking(
                                context,
                                status,
                                Some(error_text.clone()),
                            )?;
                            last_error = Some(err);
                            if retryable && attempt < THREAD_SUBSCRIBE_RETRY_ATTEMPTS {
                                tokio::time::sleep(Duration::from_millis(
                                    THREAD_SUBSCRIBE_RETRY_DELAY_MS,
                                ))
                                .await;
                                continue;
                            }
                            if retryable {
                                update_thread_subscription_tracking(
                                    context,
                                    derive_thread_subscription_status(context),
                                    Some(error_text),
                                )?;
                                return Ok(());
                            }
                            break;
                        }
                    }
                }
                return Err(last_error.expect("subscribe retry loop should capture an error"));
            }
        }
    }
}

fn thread_resume_params(thread_id: &str, thread_path: Option<&str>) -> Value {
    let mut params = json!({
        "threadId": thread_id,
    });
    if let Some(path) = thread_path {
        params["path"] = Value::String(path.to_string());
    }
    params
}

async fn resume_startup_thread_with_retry(
    client: &mut RpcClient,
    config: &BridgeRunConfig,
    state: &mut BridgeStateFile,
    thread_id: &str,
    thread_path: Option<&str>,
) -> Result<Value> {
    let params = thread_resume_params(thread_id, thread_path);
    let mut last_error = None;
    for attempt in 0..=THREAD_SUBSCRIBE_RETRY_ATTEMPTS {
        state.thread_subscription_attempts = state.thread_subscription_attempts.saturating_add(1);
        state.thread_subscription_status =
            Some(ThreadSubscriptionStatus::Subscribing.as_str().to_string());
        state.thread_subscription_last_error = None;
        state.updated_at = Utc::now().to_rfc3339();
        write_state_file(&config.state_file, state)?;

        match send_request(client, "thread/resume", params.clone()).await {
            Ok(response) => return Ok(response),
            Err(err) => {
                let error_text = err.to_string();
                let retryable = is_retryable_thread_subscription_error(&error_text);
                state.thread_subscription_status = Some(
                    if retryable {
                        ThreadSubscriptionStatus::Retrying
                    } else {
                        ThreadSubscriptionStatus::Failed
                    }
                    .as_str()
                    .to_string(),
                );
                state.thread_subscription_last_error = Some(error_text.clone());
                state.last_error = Some(format!("thread/resume failed: {error_text}"));
                state.updated_at = Utc::now().to_rfc3339();
                let _ = write_state_file(&config.state_file, state);
                last_error = Some(err);
                if retryable && attempt < THREAD_SUBSCRIBE_RETRY_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(THREAD_SUBSCRIBE_RETRY_DELAY_MS))
                        .await;
                    continue;
                }
                break;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("thread/resume retry loop exited without an error")))
}

async fn resume_startup_primary_thread_with_redirect(
    client: &mut RpcClient,
    config: &BridgeRunConfig,
    state: &mut BridgeStateFile,
    thread_id: &str,
    thread_path: Option<&str>,
) -> Result<(Value, String, Option<String>)> {
    let mut requested_thread_id = thread_id.to_string();
    let mut requested_thread_path = thread_path.map(str::to_string);
    for _ in 0..=1 {
        let response = resume_startup_thread_with_retry(
            client,
            config,
            state,
            &requested_thread_id,
            requested_thread_path.as_deref(),
        )
        .await?;
        let resume_thread = response.get("thread").cloned().unwrap_or(Value::Null);
        let Some(subagent) = codex_thread_value_subagent_source(&resume_thread) else {
            return Ok((response, requested_thread_id, requested_thread_path));
        };
        let resumed_thread_id =
            extract_string(&resume_thread, &["id"]).unwrap_or_else(|| requested_thread_id.clone());
        let Some(parent_thread_id) = subagent
            .parent_thread_id
            .filter(|parent| parent != &resumed_thread_id)
        else {
            bail!(
                "thread/resume returned Codex subagent thread {resumed_thread_id} without a usable parent; refusing to adopt as managed primary"
            );
        };
        eprintln!(
            "[codex-bridge] redirected resumed Codex subagent {resumed_thread_id} to primary parent {parent_thread_id}"
        );
        requested_thread_id = parent_thread_id;
        requested_thread_path = None;
    }
    bail!("Codex subagent parent redirect did not resolve to a primary thread")
}

async fn apply_thread_resume_snapshot(
    config: &BridgeRunConfig,
    context: &mut BridgeContext,
    response: &Value,
) -> Result<()> {
    let thread = response.get("thread").cloned().unwrap_or(Value::Null);
    if thread.is_null() {
        return Ok(());
    }

    let status_params = json!({
        "thread": {
            "status": thread.get("status").cloned().unwrap_or(Value::Null),
        }
    });
    let _ = context
        .runtime_tracker
        .handle_notification("thread/status/changed", &status_params);

    let resumed_active_turn = extract_in_progress_turn(&thread);
    context.state.active_turn_id =
        resumed_active_turn.and_then(|turn| extract_string(turn, &["id"]));
    context.state.last_turn_status = resumed_active_turn
        .and_then(|turn| extract_string(turn, &["status"]))
        .or_else(|| context.state.last_turn_status.clone());
    if context.state.active_turn_id.is_some() {
        context
            .runtime_tracker
            .mark_turn_started(context.state.active_turn_id.clone());
    } else {
        context.runtime_tracker.clear_active_turn();
    }
    write_state_file(&context.state_file, &context.state)?;
    emit_runtime_updates(
        config,
        context,
        vec![context.runtime_tracker.current_phase_update()],
    )
    .await;
    Ok(())
}

fn extract_in_progress_turn(thread: &Value) -> Option<&Value> {
    thread
        .get("turns")
        .and_then(Value::as_array)
        .and_then(|turns| {
            turns
                .iter()
                .rev()
                .find(|turn| extract_string(turn, &["status"]).as_deref() == Some("inProgress"))
        })
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {

    #[test]
    fn a_message_is_the_user_row_codex_wrote_before_the_event_naming_its_client_id() {
        let temp = tempfile::tempdir().unwrap();
        let rollout = temp.path().join("rollout.jsonl");
        let user = |text: &str| {
            json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": text}]}})
            .to_string()
        };
        let event = |text: &str, client_id: Option<&str>| {
            let mut payload = json!({"type": "user_message", "message": text});
            if let Some(client_id) = client_id {
                payload["client_id"] = json!(client_id);
            }
            json!({"type": "event_msg", "payload": payload}).to_string()
        };
        let lines = [
            json!({"type": "session_meta", "payload": {"id": "t"}}).to_string(),
            // The person typed the same words in the terminal: no client id.
            user("same words"),
            event("same words", None),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant",
                   "content": [{"type": "output_text", "text": "ok"}]}})
            .to_string(),
            user("same words"),
            event("same words", Some("mine")),
        ];
        let mut written = String::new();
        let mut offsets = Vec::new();
        for line in &lines {
            offsets.push(written.len());
            written.push_str(line);
            written.push('\n');
        }
        // Its event not written yet: no row to name.
        let before_event = offsets[5];
        std::fs::write(&rollout, &written[..before_event]).unwrap();
        assert_eq!(rollout_user_row(&rollout, "mine"), None);
        std::fs::write(&rollout, &written).unwrap();
        assert_eq!(
            rollout_user_row(&rollout, "mine"),
            Some(format!("line-{}", offsets[4]))
        );
        assert_eq!(rollout_user_row(&rollout, "other"), None);
        assert_eq!(
            rollout_user_row_from(&rollout, "mine", Some(offsets[4] as u64)),
            Some(format!("line-{}", offsets[4]))
        );
        assert_eq!(
            rollout_user_row_from(&rollout, "mine", Some(offsets[5] as u64)),
            None
        );
        for (kind, expected) in [
            ("AgentMessage", None),
            ("UserMessage", Some(format!("line-{}", offsets[4]))),
        ] {
            let completed = json!({"type":"event_msg","payload":{"type":"item_completed",
                "item":{"type":kind, "client_id":"mine"}}});
            std::fs::write(
                &rollout,
                format!("{}{completed}\n", &written[..before_event]),
            )
            .unwrap();
            assert_eq!(rollout_user_row(&rollout, "mine"), expected);
        }
        // A pre-send cursor past EOF means the rollout was truncated.
        std::fs::write(&rollout, &written).unwrap();
        assert_eq!(
            rollout_user_row_from(&rollout, "mine", Some(u64::MAX)),
            Some(format!("line-{}", offsets[4]))
        );
        // A rewrite can regrow past the old cursor before the first poll.
        let old = written.len() - 1;
        let identity =
            crate::state::file_identity::identity_from_metadata(&rollout.metadata().unwrap());
        let row = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(await_rollout_user_row(
                &rollout,
                "mine",
                Some((identity, old as u64)),
                Duration::ZERO,
            ));
        assert_eq!(row, Some(format!("line-{}", offsets[4])));
        // A half-written event line is not read.
        std::fs::write(&rollout, &written[..written.len() - 3]).unwrap();
        assert_eq!(rollout_user_row(&rollout, "mine"), None);
    }

    use super::*;
    use chrono::DateTime;
    use futures_util::{SinkExt, StreamExt};
    use pretty_assertions::assert_eq;
    use tokio_tungstenite::tungstenite::Message;

    fn make_test_context(temp: &tempfile::TempDir) -> BridgeContext {
        let state_file = temp.path().join("bridge-state.json");
        let log_file = temp.path().join("bridge.log");
        BridgeContext {
            conversation: crate::conversation_lock::ConversationLock::acquire(
                temp.path(),
                "codex",
                "session-123",
                None,
            )
            .unwrap(),
            state_file: state_file.clone(),
            state: BridgeStateFile {
                schema_version: BRIDGE_STATE_SCHEMA_VERSION,
                session_id: "session-123".to_string(),
                run_id: Some("run-123".to_string()),
                connection_id: None,
                lease_generation: None,
                cwd: temp.path().display().to_string(),
                codex_bin: "codex".to_string(),
                launch_mode: Some(LAUNCH_MODE_TUI.to_string()),
                ws_url: Some("ws://example.test".to_string()),
                thread_id: None,
                thread_path: None,
                pid: 42,
                bridge_process_start_time: None,
                app_server_pid: None,
                app_server_process_start_time: None,
                app_server_pgid: None,
                app_server_ws_url: None,
                status: "ready".to_string(),
                log_file: log_file.display().to_string(),
                active_turn_id: None,
                last_turn_status: None,
                last_error: None,
                thread_subscription_status: Some(
                    ThreadSubscriptionStatus::WaitingForThread
                        .as_str()
                        .to_string(),
                ),
                thread_subscription_attempts: 0,
                thread_subscription_last_error: None,
                updated_at: Utc::now().to_rfc3339(),
                ..Default::default()
            },
            runtime: BridgeRuntimeSink {
                http: reqwest::Client::new(),
                api_url: "http://127.0.0.1:9".to_string(),
                api_token: "token".to_string(),
                session_id: "session-123".to_string(),
                run_id: Some("run-123".to_string()),
                machine_name: Some("test-box".to_string()),
                thread_id: None,
                local_db_path: Some(resolve_bridge_agent_db_path(Some(temp.path())).unwrap()),
                runtime_tx: None,
                live_runtime_tx: None,
            },
            last_progress_emit: None,
            live_transcript_seq: 0,
            live_transcript_item_seq: 0,
            live_transcript_item_id: None,
            live_transcript_item_hint: None,
            live_transcript_text: String::new(),
            live_kinds: LiveKindsState::default(),
            runtime_tracker: CodexRuntimeTracker::default(),
            subscribed_thread_id: None,
            tui_owned_resume_pending: false,
            tui_owned_resume_deadline: None,
            rejected_thread_ids: BTreeSet::new(),
            pending_pause_requests: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    #[test]
    fn bridge_state_file_keeps_legacy_state_compatible() {
        let temp = tempfile::tempdir().unwrap();
        let state_file = temp.path().join("legacy-state.json");
        fs::write(
            &state_file,
            json!({
                "session_id": "session-legacy",
                "cwd": temp.path().display().to_string(),
                "codex_bin": "codex",
                "ws_url": "ws://127.0.0.1:51234",
                "thread_id": null,
                "thread_path": null,
                "pid": 42,
                "status": "ready",
                "log_file": temp.path().join("bridge.log").display().to_string(),
                "active_turn_id": null,
                "last_turn_status": null,
                "last_error": null,
                "thread_subscription_status": "waiting_for_thread",
                "thread_subscription_attempts": 0,
                "thread_subscription_last_error": null,
                "updated_at": "2026-04-27T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();

        let state = read_state_file(&state_file).unwrap();

        assert_eq!(state.session_id, "session-legacy");
        assert_eq!(state.schema_version, 0);
        assert_eq!(state.app_server_pid, None);
        assert_eq!(state.app_server_pgid, None);
        assert_eq!(state.app_server_ws_url, None);
    }

    #[tokio::test]
    async fn bridge_start_waits_for_transient_reconciliation_lock() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("bridge.lock");
        let held = try_acquire_bridge_lock(&lock_path).unwrap().unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(75)).await;
            drop(held);
        });
        let acquired = acquire_bridge_lock(&lock_path).await.unwrap();
        release.await.unwrap();
        assert!(try_acquire_bridge_lock(&lock_path).unwrap().is_none());
        drop(acquired);
        assert!(try_acquire_bridge_lock(&lock_path).unwrap().is_some());
    }

    #[test]
    fn bridge_state_publication_keeps_complete_private_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let state_file = temp.path().join("state.json");
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let state_file = &state_file;
                let barrier = &barrier;
                scope.spawn(move || {
                    let session_id = Uuid::new_v4().to_string();
                    let state = BridgeStateFile {
                        cwd: session_id.repeat(1024),
                        session_id,
                        ..Default::default()
                    };
                    barrier.wait();
                    for _ in 0..100 {
                        write_state_file(state_file, &state).unwrap();
                        let observed = read_state_file(state_file).unwrap();
                        assert_eq!(observed.cwd, observed.session_id.repeat(1024));
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            assert_eq!(
                                fs::metadata(state_file).unwrap().permissions().mode() & 0o777,
                                0o600
                            );
                        }
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_bridge_state_publication_preserves_destination() {
        let temp = tempfile::tempdir().unwrap();
        let state_file = temp.path().join("state.json");
        fs::create_dir(&state_file).unwrap();
        assert!(write_state_file(&state_file, &BridgeStateFile::default()).is_err());
        assert!(state_file.is_dir());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn bridge_attach_keeps_tokens_private_and_rejects_stale_authority() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        use std::os::unix::fs::PermissionsExt;

        struct Owner(std::process::Child);
        impl Drop for Owner {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let session_id = "session-attach";
        // A builtin read keeps this identity alive without spawning descendants.
        let mut owner = Owner(
            std::process::Command::new("/bin/sh")
                .env_clear()
                .args([
                    "-c",
                    "read keepalive",
                    "codex-bridge",
                    "run",
                    "--session-id",
                    session_id,
                ])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let state_file = temp.path().join(format!("{session_id}.json"));
        let _lock = try_acquire_bridge_lock(&bridge_lock_path(&state_file))
            .unwrap()
            .unwrap();
        let args_file = temp.path().join("codex-args.txt");
        let session_file = temp.path().join("codex-session.txt");
        let fake_codex = temp.path().join("fake-codex");
        fs::write(
            &fake_codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' \"$LONGHOUSE_MANAGED_SESSION_ID\" > '{}'\n",
                args_file.display(),
                session_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
        let mut state = BridgeStateFile {
            schema_version: BRIDGE_STATE_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            cwd: temp.path().display().to_string(),
            codex_bin: fake_codex.display().to_string(),
            launch_mode: Some(LAUNCH_MODE_TUI.to_string()),
            ws_url: Some("ws://127.0.0.1:4800".to_string()),
            ws_auth_token: Some("relay-test-token".to_string()),
            thread_id: Some("thread-123".to_string()),
            pid: owner.0.id(),
            bridge_process_start_time: crate::turn_claims::process_start_time_for_pid(Some(
                owner.0.id(),
            )),
            status: "ready".to_string(),
            ..Default::default()
        };
        write_state_file(&state_file, &state).unwrap();
        let config = BridgeAttachConfig {
            session_id: session_id.to_string(),
            state_root: Some(temp.path().to_path_buf()),
            codex_bin: None,
        };
        let (mut command, _) = build_codex_bridge_attach_command(&config).unwrap();
        assert!(command.get_envs().any(|(name, value)| {
            name == CODEX_REMOTE_TOKEN_ENV
                && value == Some(std::ffi::OsStr::new("relay-test-token"))
        }));
        assert!(command.status().unwrap().success());
        let args = fs::read_to_string(&args_file).unwrap();
        assert!(args.contains("--remote\nws://127.0.0.1:4800\n"));
        assert!(!args
            .lines()
            .any(|arg| arg == "resume" || arg == "relay-test-token"));
        assert_eq!(fs::read_to_string(&session_file).unwrap().trim(), "");
        fs::remove_file(&args_file).unwrap();
        fs::remove_file(&session_file).unwrap();

        state.thread_id = None;
        write_state_file(&state_file, &state).unwrap();
        assert!(build_codex_bridge_attach_command(&config).is_err());
        assert!(!args_file.exists());

        state.thread_id = Some("thread-123".to_string());
        write_state_file(&state_file, &state).unwrap();
        owner.0.kill().unwrap();
        owner.0.wait().unwrap();
        assert!(build_codex_bridge_attach_command(&config).is_err());
        assert!(!args_file.exists());
        assert!(!session_file.exists());
    }

    #[test]
    fn bridge_launch_mode_separates_tui_from_detached_ui_persistence() {
        assert_eq!(
            BridgeLaunchMode::Tui.persisted_state_value(),
            LAUNCH_MODE_TUI
        );
        assert_eq!(
            BridgeLaunchMode::DetachedUi.persisted_state_value(),
            LAUNCH_MODE_DETACHED_UI
        );
    }

    #[test]
    fn thread_start_contract_rejects_tui_prestart() {
        let err =
            validate_thread_start_contract(BridgeLaunchMode::Tui, true, None, None).unwrap_err();

        assert!(err
            .to_string()
            .contains("create_initial_thread requires detached-ui launch mode"));
    }

    #[test]
    fn thread_start_contract_requires_thread_source_for_detached_ui() {
        let err = validate_thread_start_contract(BridgeLaunchMode::DetachedUi, false, None, None)
            .unwrap_err();

        assert!(err.to_string().contains(
            "detached-ui launch mode requires create_initial_thread or resume_thread_id"
        ));
    }

    #[test]
    fn thread_start_contract_rejects_prestart_with_resume() {
        let err = validate_thread_start_contract(
            BridgeLaunchMode::DetachedUi,
            true,
            Some("thr-123"),
            None,
        )
        .unwrap_err();

        assert!(err
            .to_string()
            .contains("create_initial_thread cannot be combined with resume_thread_id"));
    }

    #[test]
    fn thread_start_contract_accepts_detached_ui_prestart_and_resume() {
        validate_thread_start_contract(BridgeLaunchMode::DetachedUi, true, None, None).unwrap();
        validate_thread_start_contract(
            BridgeLaunchMode::DetachedUi,
            false,
            Some("thr-123"),
            Some("/tmp/thread.jsonl"),
        )
        .unwrap();
    }

    fn make_test_run_config(temp: &tempfile::TempDir) -> BridgeRunConfig {
        BridgeRunConfig {
            owner_pid: None,
            session_id: "session-123".to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            cwd: temp.path().to_path_buf(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            codex_bin: "codex".to_string(),
            approval_policy: None,
            sandbox: None,
            model: None,
            model_reasoning_effort: None,
            machine_name: Some("test-box".to_string()),
            auto_approve: true,
            hold_user_input_requests: false,
            hold_permission_requests: false,
            longhouse_home: Some(temp.path().to_path_buf()),
            state_file: temp.path().join("bridge-state.json"),
            log_file: temp.path().join("bridge.log"),
            create_initial_thread: false,
            resume_thread_id: None,
            resume_thread_path: None,
            launch_mode: BridgeLaunchMode::Tui,
        }
    }

    #[test]
    fn bridge_run_control_identity_rotates_unless_explicitly_forwarded() {
        let first = resolve_launch_identity(None, None, None).unwrap();
        let second = resolve_launch_identity(None, None, None).unwrap();
        assert_ne!(first, second);
        assert!(Uuid::parse_str(&first.0).is_ok());
        assert!(Uuid::parse_str(&first.1).is_ok());
        assert!(Uuid::parse_str(&first.2).is_ok());

        let forwarded = resolve_launch_identity(
            Some(first.0.clone()),
            Some(first.1.clone()),
            Some(first.2.clone()),
        )
        .unwrap();
        assert_eq!(forwarded, first);
        assert!(resolve_launch_identity(Some(first.0), None, None).is_err());
    }

    fn codex_plan_approval_params() -> Value {
        json!({
            "threadId": "thr_test",
            "turnId": "turn-live",
            "itemId": "plan-1",
            "questions": [{
                "id": "plan_decision",
                "header": "Plan approval",
                "question": "Approve this plan?",
                "options": [
                    {"label": "Approve", "description": "Proceed with the plan"},
                    {"label": "Reject", "description": "Revise the plan"}
                ]
            }]
        })
    }

    #[test]
    fn the_device_token_is_never_inherited_by_the_app_server() {
        // `codex-bridge start` hands the permanent device token to the `run`
        // process in this variable, and the app-server is that process's child.
        // Without the key in the scrub list, `codex` -- and every shell command
        // the model runs under it -- inherits owner-wide, non-expiring
        // credentials. The explicit env_remove in spawn_app_server_client is the
        // second layer; this is the one that survives a regenerated contract.
        assert!(
            crate::managed_identity::never_inherited_keys().contains(&CODEX_BRIDGE_TOKEN_ENV),
            "{CODEX_BRIDGE_TOKEN_ENV} must be in NEVER_INHERITED_KEYS; add it to \
             NEVER_INHERITED in scripts/generate/managed_identity_contract_rs.py"
        );
    }

    /// The finding, pinned at the only level that can be wrong: what the child
    /// process actually inherits.
    ///
    /// The contract test above proves the key is in the scrub list; this proves
    /// the scrub list is reaching this spawn site. `codex-bridge start` really
    /// does put the permanent device token in the `run` process's own
    /// environment, so the test poisons the parent the same way and then reads
    /// back a real child's `environ`. Anything that reintroduces the leak —
    /// dropping the `env_remove`, shaping the env before the overlay scrubs it,
    /// or a launcher setting the token back — fails here.
    ///
    /// Mutating the process environment is why `make test-engine` runs each
    /// test in its own process (cargo-nextest); the previous value is restored
    /// before any assert so a failure cannot leave it poisoned under plain
    /// `cargo test` either.
    #[tokio::test]
    async fn the_app_server_child_is_handed_no_device_token() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let mut config = make_test_run_config(&temp);
        config.api_token = "device-token-sentinel-9f3c4d".to_string();

        let previous = std::env::var(CODEX_BRIDGE_TOKEN_ENV).ok();
        std::env::set_var(CODEX_BRIDGE_TOKEN_ENV, &config.api_token);
        let mut command = Command::new("/usr/bin/env");
        apply_app_server_env(&mut command, &config);
        let spawned = command.output().await;
        match previous {
            Some(value) => std::env::set_var(CODEX_BRIDGE_TOKEN_ENV, value),
            None => std::env::remove_var(CODEX_BRIDGE_TOKEN_ENV),
        }

        let output = spawned.expect("running /usr/bin/env");
        assert!(output.status.success(), "/usr/bin/env failed: {output:?}");
        let child_env = String::from_utf8_lossy(&output.stdout);

        assert!(
            !child_env.contains(&config.api_token),
            "the device token reached the app-server child's environment"
        );
        assert!(
            !child_env.contains(CODEX_BRIDGE_TOKEN_ENV),
            "{CODEX_BRIDGE_TOKEN_ENV} reached the app-server child's environment"
        );
        assert!(
            !child_env.contains("LONGHOUSE_HOOK_TOKEN="),
            "the Codex lane sets no hook token; owner authority must stay out of the child"
        );
        assert!(!child_env.contains("LONGHOUSE_MANAGED_PROVIDER="));
        assert!(!child_env.contains("LONGHOUSE_MANAGED_SESSION_ID="));
    }

    /// A stand-in for `codex app-server`: a shell script that appends a line
    /// to `starts` each time it runs, then does what `body` says.
    #[cfg(unix)]
    fn fake_app_server(temp: &tempfile::TempDir, body: &str) -> (Command, PathBuf) {
        let starts = temp.path().join("starts");
        let script = temp.path().join("fake-app-server.sh");
        fs::write(
            &script,
            format!("echo start >> '{}'\n{body}\n", starts.display()),
        )
        .unwrap();
        let mut command = Command::new("sh");
        command
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        (command, starts)
    }

    #[cfg(unix)]
    fn start_count(starts: &Path) -> usize {
        fs::read_to_string(starts).unwrap().lines().count()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_app_server_that_exits_before_it_listens_is_started_again() {
        let temp = tempfile::tempdir().unwrap();
        let (mut command, starts) = fake_app_server(
            &temp,
            &format!(
                "if [ \"$(wc -l < '{}')\" -lt 2 ]; then echo 'Error: failed to initialize sqlite state runtime' >&2; exit 1; fi\n\
                 echo 'codex app-server (WebSockets)' >&2\n\
                 echo '  listening on: ws://127.0.0.1:4601' >&2\n\
                 exec sleep 30",
                temp.path().join("starts").display()
            ),
        );

        let started = start_app_server_listener(&mut command, "codex", Duration::from_secs(10))
            .await
            .expect("the second start listens");

        assert_eq!(started.upstream_ws_url, "ws://127.0.0.1:4601");
        assert_eq!(start_count(&starts), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_app_server_that_never_listens_fails_with_what_it_wrote() {
        let temp = tempfile::tempdir().unwrap();
        let (mut command, starts) = fake_app_server(
            &temp,
            "echo 'WARNING: proceeding without PATH aliases' >&2\n\
             echo 'Error: failed to initialize sqlite state runtime under /h/.codex' >&2\n\
             exit 1",
        );

        let error =
            match start_app_server_listener(&mut command, "codex", Duration::from_secs(10)).await {
                Ok(_) => panic!("an app-server that never listens cannot start"),
                Err(error) => format!("{error:#}"),
            };

        assert!(
            error.contains("failed to initialize sqlite state runtime under /h/.codex"),
            "{error}"
        );
        assert!(
            error.contains("WARNING: proceeding without PATH aliases"),
            "{error}"
        );
        assert!(error.contains("exit status: 1"), "{error}");
        assert!(error.contains("start 3 of 3"), "{error}");
        assert_eq!(start_count(&starts), APP_SERVER_START_ATTEMPTS as usize);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_app_server_times_out_and_is_not_started_again() {
        let temp = tempfile::tempdir().unwrap();
        let (mut command, starts) =
            fake_app_server(&temp, "echo 'still loading history' >&2\nexec sleep 30");

        let error = match start_app_server_listener(
            &mut command,
            "codex",
            Duration::from_millis(400),
        )
        .await
        {
            Ok(_) => panic!("an app-server that says nothing cannot start"),
            Err(error) => format!("{error:#}"),
        };

        assert!(
            error.contains("timed out waiting for app-server websocket listener"),
            "{error}"
        );
        assert!(error.contains("still loading history"), "{error}");
        assert_eq!(start_count(&starts), 1);
    }

    #[test]
    fn codex_app_server_args_carry_zero_prompt_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = make_test_run_config(&temp);
        config.approval_policy = Some("never".to_string());
        config.sandbox = Some("danger-full-access".to_string());
        let coordination_command = temp.path().join("longhouse-engine");
        let coordination_token_file = temp.path().join("session-123.coordination-token");
        let ws_token_file = temp.path().join("session-123.ws-token");

        let args = codex_app_server_args(
            &config,
            &coordination_command,
            Some(coordination_token_file.as_path()),
            ws_token_file.as_path(),
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

        let mut expected = vec![
            "-c".to_string(),
            CODEX_DISABLE_UPDATE_CHECK_CONFIG.to_string(),
            "-c".to_string(),
            format!(
                "mcp_servers.longhouse.command={}",
                serde_json::to_string(&coordination_command.display().to_string()).unwrap()
            ),
            "-c".to_string(),
            "mcp_servers.longhouse.args=[\"claude-channel\",\"serve\",\"--session-id\",\"session-123\"]".to_string(),
        ];
        for tool in LONGHOUSE_COORDINATION_TOOLS {
            expected.extend([
                "-c".to_string(),
                format!("mcp_servers.longhouse.tools.{tool}.approval_mode=\"approve\""),
            ]);
        }
        expected.extend([
            "-c".to_string(),
            "mcp_servers.longhouse.env.LONGHOUSE_MCP_ROLE=\"coordination\"".to_string(),
        ]);
        // The coordination secret itself never reaches argv; Codex is given
        // the path to the 0600 file holding it.
        expected.extend([
            "-c".to_string(),
            format!(
                "mcp_servers.longhouse.env.LONGHOUSE_COORDINATION_TOKEN_FILE={}",
                serde_json::to_string(&coordination_token_file.display().to_string()).unwrap()
            ),
        ]);
        expected.extend([
            "--ask-for-approval".to_string(),
            "never".to_string(),
            "--sandbox".to_string(),
            "danger-full-access".to_string(),
            "app-server".to_string(),
            "--listen".to_string(),
            "ws://127.0.0.1:0".to_string(),
            "--ws-auth".to_string(),
            "capability-token".to_string(),
            "--ws-token-file".to_string(),
            ws_token_file.display().to_string(),
            "--enable".to_string(),
            "hooks".to_string(),
            "--enable".to_string(),
            "exec_permission_approvals".to_string(),
            "--enable".to_string(),
            "request_permissions_tool".to_string(),
        ]);
        assert_eq!(args, expected);
    }

    async fn recv_runtime_event_kind(
        rx: &mut mpsc::UnboundedReceiver<Vec<Value>>,
        expected_kind: &str,
    ) -> Value {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(batch)) =
                tokio::time::timeout(Duration::from_millis(250), rx.recv()).await
            {
                for event in batch {
                    if event.get("kind").and_then(Value::as_str) == Some(expected_kind) {
                        return event;
                    }
                }
            }
        }
        panic!("timed out waiting for runtime event kind {expected_kind}");
    }

    fn assert_phase_update(
        update: BridgeRuntimeUpdate,
        expected_phase: &'static str,
        expected_tool: Option<&str>,
    ) {
        assert_eq!(
            update,
            BridgeRuntimeUpdate::Phase {
                phase: expected_phase,
                tool_name: expected_tool.map(ToString::to_string),
            }
        );
    }

    #[test]
    fn resolve_bridge_paths_defaults_under_longhouse_home() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(temp.path().display().to_string())),
                ("LONGHOUSE_HOME", None::<String>),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let paths = resolve_bridge_paths(None, "session-123", None).unwrap();
                assert_eq!(
                    paths.state_file.parent().unwrap(),
                    temp.path()
                        .join(".longhouse")
                        .join("managed-local")
                        .join("codex-bridge")
                );
                assert_eq!(
                    paths.state_file,
                    temp.path()
                        .join(".longhouse")
                        .join("managed-local")
                        .join("codex-bridge")
                        .join("session-123.json")
                );
                assert_eq!(
                    paths.log_file,
                    temp.path()
                        .join(".longhouse")
                        .join("managed-local")
                        .join("codex-bridge")
                        .join("session-123.log")
                );
            },
        );
    }

    #[test]
    fn resolve_bridge_paths_prefers_longhouse_home_over_home() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("isolated-longhouse");
        temp_env::with_vars(
            [
                ("HOME", Some(home.display().to_string())),
                ("LONGHOUSE_HOME", Some(longhouse_home.display().to_string())),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let paths = resolve_bridge_paths(None, "session-123", None).unwrap();
                assert_eq!(
                    paths.state_file,
                    longhouse_home
                        .join("managed-local")
                        .join("codex-bridge")
                        .join("session-123.json")
                );
                assert_eq!(
                    paths.log_file,
                    longhouse_home
                        .join("managed-local")
                        .join("codex-bridge")
                        .join("session-123.log")
                );
            },
        );
    }

    #[test]
    fn default_bridge_writer_and_scanner_use_same_state_dir() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("isolated-longhouse");
        temp_env::with_vars(
            [
                ("HOME", Some(home.display().to_string())),
                ("LONGHOUSE_HOME", Some(longhouse_home.display().to_string())),
                ("CLAUDE_CONFIG_DIR", None::<String>),
            ],
            || {
                let paths = resolve_bridge_paths(None, "session-123", None).unwrap();
                assert_eq!(
                    paths.state_file.parent().unwrap(),
                    crate::managed_bridge_scan::default_codex_bridge_state_dir()
                        .unwrap()
                        .as_path()
                );
            },
        );
    }

    #[test]
    fn resolve_bridge_paths_maps_claude_config_dir_to_longhouse_sibling() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let claude_home = temp.path().join(".claude");
        temp_env::with_vars(
            [
                ("HOME", Some(home.display().to_string())),
                ("LONGHOUSE_HOME", None::<String>),
                ("CLAUDE_CONFIG_DIR", Some(claude_home.display().to_string())),
            ],
            || {
                let paths = resolve_bridge_paths(None, "session-123", None).unwrap();
                assert_eq!(
                    paths.state_file,
                    temp.path()
                        .join(".longhouse")
                        .join("managed-local")
                        .join("codex-bridge")
                        .join("session-123.json")
                );
            },
        );
    }

    #[test]
    fn codex_managed_bind_allows_matching_primary_thread_path() {
        let temp = tempfile::tempdir().unwrap();
        let session_id = "session-123";
        let rollout = temp.path().join("primary.jsonl");
        fs::write(&rollout, "{}\n").unwrap();
        let state = BridgeStateFile {
            schema_version: BRIDGE_STATE_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            cwd: temp.path().display().to_string(),
            codex_bin: "codex".to_string(),
            launch_mode: Some(LAUNCH_MODE_TUI.to_string()),
            ws_url: Some("ws://127.0.0.1:4800".to_string()),
            ws_auth_token: Some("relay-test-token".to_string()),
            thread_id: Some("thr-primary".to_string()),
            thread_path: Some(rollout.display().to_string()),
            pid: 42,
            bridge_process_start_time: None,
            app_server_pid: None,
            app_server_process_start_time: None,
            app_server_pgid: None,
            app_server_ws_url: None,
            status: "ready".to_string(),
            log_file: temp.path().join("bridge.log").display().to_string(),
            active_turn_id: None,
            last_turn_status: None,
            last_error: None,
            thread_subscription_status: Some(
                ThreadSubscriptionStatus::Subscribed.as_str().to_string(),
            ),
            thread_subscription_attempts: 1,
            thread_subscription_last_error: None,
            updated_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        write_state_file(&temp.path().join(format!("{session_id}.json")), &state).unwrap();

        assert_eq!(
            codex_managed_bind_rejection_reason(
                session_id,
                &rollout.display().to_string(),
                Some(temp.path())
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn codex_managed_bind_rejects_path_mismatch_when_primary_path_is_known() {
        let temp = tempfile::tempdir().unwrap();
        let session_id = "session-123";
        let primary = temp.path().join("primary.jsonl");
        let resumed = temp.path().join("resumed.jsonl");
        fs::write(&primary, "{}\n").unwrap();
        fs::write(&resumed, "{}\n").unwrap();
        let state = BridgeStateFile {
            schema_version: BRIDGE_STATE_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            cwd: temp.path().display().to_string(),
            codex_bin: "codex".to_string(),
            launch_mode: Some(LAUNCH_MODE_TUI.to_string()),
            ws_url: Some("ws://127.0.0.1:4800".to_string()),
            ws_auth_token: Some("relay-test-token".to_string()),
            thread_id: Some("thr-primary".to_string()),
            thread_path: Some(primary.display().to_string()),
            pid: 42,
            bridge_process_start_time: None,
            app_server_pid: None,
            app_server_process_start_time: None,
            app_server_pgid: None,
            app_server_ws_url: None,
            status: "degraded".to_string(),
            log_file: temp.path().join("bridge.log").display().to_string(),
            active_turn_id: None,
            last_turn_status: None,
            last_error: Some(format!("{PROVIDER_THREAD_SWITCHED_REASON}: test")),
            thread_subscription_status: Some(
                ThreadSubscriptionStatus::ProviderThreadSwitched
                    .as_str()
                    .to_string(),
            ),
            thread_subscription_attempts: 1,
            thread_subscription_last_error: None,
            updated_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        write_state_file(&temp.path().join(format!("{session_id}.json")), &state).unwrap();

        let reason = codex_managed_bind_rejection_reason(
            session_id,
            &resumed.display().to_string(),
            Some(temp.path()),
        )
        .unwrap()
        .unwrap();

        assert!(reason.contains(PROVIDER_THREAD_SWITCHED_REASON));
        assert!(reason.contains("refusing to bind Codex transcript"));
        assert!(reason.contains("primary.jsonl"));
        assert!(reason.contains("resumed.jsonl"));
    }

    #[test]
    fn resolve_bridge_agent_db_path_respects_longhouse_home_override() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();
        assert_eq!(
            db_path,
            temp.path().join("agent").join("longhouse-shipper.db")
        );
    }

    #[test]
    fn bridge_runtime_sink_persists_local_phase() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: None,
            local_db_path: Some(db_path.clone()),
            runtime_tx: None,
            live_runtime_tx: None,
        };

        let observed_at = DateTime::parse_from_rfc3339("2026-04-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        crate::state::db::open_db(Some(&db_path)).unwrap();
        sink.persist_local_phase("running", Some("shell".to_string()), observed_at);
        crate::outbox::collect_outbox_with_local_state_result(
            &db_path.parent().unwrap().join("outbox"),
            Some(&db_path),
        );

        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let row: (String, Option<String>, String, Option<String>) = conn
            .query_row(
                "SELECT phase, tool_name, source, run_id
                 FROM session_phase_state
                 WHERE session_id = 'session-123'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();

        assert_eq!(row.0, "running");
        assert_eq!(row.1, Some("shell".to_string()));
        assert_eq!(row.2, BRIDGE_RUNTIME_SOURCE);
        assert_eq!(row.3, Some("run-123".to_string()));

        assert!(conn.prepare("SELECT 1 FROM managed_session_state").is_err());
    }

    #[test]
    fn terminal_event_carries_close_cause() {
        let event = crate::codex_teardown::build_terminal_event(
            "session-123",
            Some("run-1"),
            Some("thread-123"),
            Some("test-box"),
            "session_ended",
            "bridge_stop",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            "2026-04-19T00:00:00+00:00",
            BRIDGE_RUNTIME_SOURCE,
        );

        assert_eq!(event["runtime_key"], "codex:session-123");
        assert_eq!(event["session_id"], "session-123");
        assert_eq!(event["provider"], "codex");
        assert_eq!(event["device_id"], "test-box");
        assert_eq!(event["source"], BRIDGE_RUNTIME_SOURCE);
        assert_eq!(event["kind"], "terminal_signal");
        assert_eq!(event["occurred_at"], "2026-04-19T00:00:00+00:00");
        assert_eq!(event["payload"]["managed_transport"], "codex_app_server");
        assert_eq!(event["payload"]["thread_id"], "thread-123");
        assert_eq!(event["payload"]["terminal_state"], "session_ended");
        assert_eq!(event["payload"]["terminal_reason"], "bridge_stop");
        assert_eq!(event["payload"]["terminal_source"], BRIDGE_RUNTIME_SOURCE);
    }

    #[test]
    fn terminal_event_carries_unknown_raw_reason() {
        let event = crate::codex_teardown::build_terminal_event(
            "session-123",
            Some("run-1"),
            Some("thread-123"),
            Some("test-box"),
            "session_ended",
            TERMINAL_REASON_UNKNOWN,
            Some("terminal_disconnected"),
            None,
            None,
            None,
            None,
            None,
            None,
            "2026-04-19T00:00:00+00:00",
            BRIDGE_RUNTIME_SOURCE,
        );

        assert_eq!(event["payload"]["terminal_state"], "session_ended");
        assert_eq!(event["payload"]["terminal_reason"], TERMINAL_REASON_UNKNOWN);
        assert_eq!(
            event["payload"]["terminal_reason_raw"],
            "terminal_disconnected"
        );
        assert_eq!(event["payload"]["terminal_source"], BRIDGE_RUNTIME_SOURCE);
    }

    /// Teardown no longer posts the terminal event over the network, but it
    /// must still record the local finished phase that `post_terminal` used to
    /// write alongside it.
    #[test]
    fn teardown_persists_finished_phase_locally() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: None,
            local_db_path: Some(db_path.clone()),
            runtime_tx: None,
            live_runtime_tx: None,
        };

        crate::state::db::open_db(Some(&db_path)).unwrap();
        sink.persist_local_phase("finished", None, Utc::now());
        crate::outbox::collect_outbox_with_local_state_result(
            &db_path.parent().unwrap().join("outbox"),
            Some(&db_path),
        );

        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let row: (String, Option<String>, String) = conn
            .query_row(
                "SELECT phase, tool_name, source
                 FROM session_phase_state
                 WHERE session_id = 'session-123'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();

        assert_eq!(row.0, "finished");
        assert_eq!(row.1, None);
        assert_eq!(row.2, BRIDGE_RUNTIME_SOURCE);
    }
    #[test]
    fn codex_bridge_timeouts_enforce_budget_hierarchy() {
        let min_process_teardown =
            CHILD_SHUTDOWN_GRACE_PERIOD + Duration::from_millis(APP_SERVER_EXIT_RECONCILE_MS);
        assert!(
            IPC_STOP_TIMEOUT > min_process_teardown,
            "IPC_STOP_TIMEOUT ({:?}) must exceed minimum process teardown budget ({:?})",
            IPC_STOP_TIMEOUT,
            min_process_teardown
        );
        assert!(IPC_STOP_TIMEOUT >= Duration::from_millis(3000));
    }

    #[test]
    fn persist_local_phase_survives_locked_sqlite_db_without_stalling() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var(
            "LONGHOUSE_HOME",
            Some(temp.path().display().to_string()),
            || {
                let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();

                let blocker_conn =
                    crate::state::db::open_client_connection(&db_path, Duration::from_millis(500))
                        .unwrap();
                blocker_conn.execute("BEGIN EXCLUSIVE", []).unwrap();

                let sink = BridgeRuntimeSink {
                    http: reqwest::Client::new(),
                    api_url: "http://127.0.0.1:9".to_string(),
                    api_token: "token".to_string(),
                    session_id: "session-lock-test".to_string(),
                    run_id: Some("run-123".to_string()),
                    machine_name: Some("test-box".to_string()),
                    thread_id: None,
                    local_db_path: Some(db_path.clone()),
                    runtime_tx: None,
                    live_runtime_tx: None,
                };

                let started = std::time::Instant::now();
                sink.persist_local_phase("running", Some("shell".to_string()), Utc::now());
                let elapsed = started.elapsed();

                assert!(
                    elapsed < Duration::from_millis(1500),
                    "persist_local_phase took {:?}, expected < 1500ms even under lock contention",
                    elapsed
                );
                blocker_conn.execute("ROLLBACK", []).unwrap();
            },
        );
    }

    #[test]
    fn commit_bridge_terminal_persists_stopped_state_even_when_db_is_locked() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var(
            "LONGHOUSE_HOME",
            Some(temp.path().display().to_string()),
            || {
                let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();

                let blocker_conn =
                    crate::state::db::open_client_connection(&db_path, Duration::from_millis(500))
                        .unwrap();
                blocker_conn.execute("BEGIN EXCLUSIVE", []).unwrap();

                let config = make_test_run_config(&temp);
                let mut context = make_test_context(&temp);

                let started = std::time::Instant::now();
                let res = commit_bridge_terminal(
                    &config,
                    &mut context,
                    "session_ended",
                    "user_closed",
                    None,
                    Some(0),
                    None,
                );
                let elapsed = started.elapsed();

                assert!(res.is_ok(), "commit_bridge_terminal failed: {:?}", res);
                assert_eq!(context.state.status, "stopped");
                assert!(
                    context.state_file.is_file(),
                    "state file was not written to disk"
                );

                let on_disk_bytes = std::fs::read(&context.state_file).unwrap();
                let on_disk: serde_json::Value = serde_json::from_slice(&on_disk_bytes).unwrap();
                assert_eq!(on_disk["status"], "stopped");
                assert_eq!(on_disk["terminal_reason"], "user_closed");
                assert!(on_disk["stopped_at"].is_string());

                assert!(
                    elapsed < Duration::from_millis(1500),
                    "commit_bridge_terminal took {:?}, expected < 1500ms even under lock contention",
                    elapsed
                );

                blocker_conn.execute("ROLLBACK", []).unwrap();
            },
        );
    }

    #[test]
    fn codex_bridge_stop_fails_cleanly_when_child_survives_sigkill() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var(
            "LONGHOUSE_HOME",
            Some(temp.path().display().to_string()),
            || {
                let mut context = make_test_context(&temp);

                let msg = "app-server process group 12345 survived SIGKILL".to_string();
                record_first_failure(&mut context.state, "process_survived", &msg);
                context.state.status = "error".to_string();
                context.state.last_error = Some(msg.clone());
                write_state_file_durable(&context.state_file, &context.state).unwrap();

                assert_eq!(context.state.status, "error");
                assert!(context.state.stopped_at.is_none());
                assert!(context.state.terminal_event.is_none());
            },
        );
    }
    #[test]
    fn should_emit_progress_respects_throttle() {
        assert!(should_emit_progress(None, 1000));
        assert!(!should_emit_progress(Some(Instant::now()), 10_000));
    }

    #[test]
    fn parse_runtime_timing_header_ignores_invalid_values() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Runtime-Queue-Wait-Ms", HeaderValue::from_static("12.5"));
        headers.insert("X-Runtime-Exec-Ms", HeaderValue::from_static("inf"));

        assert_eq!(
            parse_runtime_timing_header(&headers, "X-Runtime-Queue-Wait-Ms"),
            Some(12.5)
        );
        assert_eq!(
            parse_runtime_timing_header(&headers, "X-Runtime-Exec-Ms"),
            None
        );
        assert_eq!(
            parse_runtime_timing_header(&headers, "X-Runtime-Missing"),
            None
        );
    }

    #[test]
    fn extract_live_transcript_delta_reads_agent_message_delta() {
        assert_eq!(
            extract_live_transcript_delta("item/agentMessage/delta", &json!({"delta": "hello"})),
            Some("hello")
        );
        assert_eq!(
            extract_live_transcript_delta(
                "item/commandExecution/outputDelta",
                &json!({"delta": "not assistant text"})
            ),
            None
        );
        assert_eq!(
            extract_live_transcript_delta("thread/status/changed", &json!({"delta": "hello"})),
            None
        );
    }

    #[test]
    fn extract_live_transcript_item_id_reads_codex_item_id_shapes() {
        assert_eq!(
            extract_live_transcript_item_id(&json!({"itemId": "item-1"})).as_deref(),
            Some("item-1")
        );
        assert_eq!(
            extract_live_transcript_item_id(&json!({"item": {"id": "item-2"}})).as_deref(),
            Some("item-2")
        );
        assert_eq!(
            extract_assistant_message_item_id(
                &json!({"item": {"id": "item-3", "type": "assistantMessage"}})
            )
            .as_deref(),
            Some("item-3")
        );
        assert_eq!(
            extract_assistant_message_item_id(
                &json!({"item": {"id": "tool-1", "type": "commandExecution"}})
            ),
            None
        );
    }

    #[test]
    fn preview_reads_a_bounded_tail_even_after_invalid_utf8() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thread.jsonl");
        let mut bytes = vec![0xff; ROLLOUT_SCAN_BYTES as usize + 1];
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(
            br#"{"type":"event_msg","payload":{"type":"agent_message","message":"recent"}}"#,
        );
        fs::write(&path, bytes).unwrap();
        assert_eq!(read_tail(&path, 8).unwrap().len(), 8);
        assert_eq!(
            latest_assistant_text_from_rollout(&path).as_deref(),
            Some("recent")
        );
    }

    #[test]
    fn latest_assistant_text_from_rollout_reads_recent_agent_message() {
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(
            &rollout_path,
            [
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"prompt"}]}}"#,
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"hello from event"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        assert_eq!(
            latest_assistant_text_from_rollout(&rollout_path).as_deref(),
            Some("hello from event")
        );
    }

    #[test]
    fn latest_assistant_text_from_rollout_reads_response_item_output_text() {
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(
            &rollout_path,
            [
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"older event"}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello "},{"type":"output_text","text":"world"}]}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        assert_eq!(
            latest_assistant_text_from_rollout(&rollout_path).as_deref(),
            Some("hello world")
        );
    }

    #[tokio::test]
    async fn completion_rollout_text_replaces_partial_live_buffer() {
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(
            &rollout_path,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"LH_PROBE_CODEX_MANAGED_123"}}"#,
        )
        .unwrap();

        assert_eq!(
            latest_assistant_text_from_rollout_for_completion(&rollout_path, "LH_PRO")
                .await
                .as_deref(),
            Some("LH_PROBE_CODEX_MANAGED_123")
        );
    }

    #[tokio::test]
    async fn completion_rollout_text_keeps_partial_buffer_when_latest_text_disagrees() {
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(
            &rollout_path,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"different answer"}}"#,
        )
        .unwrap();

        assert!(
            latest_assistant_text_from_rollout_for_completion(&rollout_path, "LH_PRO")
                .await
                .is_none()
        );
    }

    #[test]
    fn live_transcript_delta_event_uses_stable_sequence_key_and_buffer() {
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: Some("thread-abc".to_string()),
            local_db_path: None,
            runtime_tx: None,
            live_runtime_tx: None,
        };
        let observed_at = DateTime::parse_from_rfc3339("2026-05-08T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let event = sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "lo",
            Some("turn-1"),
            "item-1",
            2,
            2,
            "hello",
            false,
            observed_at,
        );

        assert_eq!(
            event["dedupe_key"],
            "bridge:live:session-123:thread-abc:turn-1:item-1:2"
        );
        assert_eq!(event["run_id"], "run-123");
        assert_eq!(event["source"], "codex_bridge_live");
        assert_eq!(event["payload"]["seq"], 2);
        assert_eq!(event["payload"]["item_id"], "item-1");
        assert_eq!(event["payload"]["item_seq"], 2);
        assert_eq!(event["payload"]["delta"], "lo");
        assert_eq!(event["payload"]["live_text"], "hello");
        assert_eq!(event["payload"]["turn_completed"], false);
        assert_eq!(event["payload"]["turn_id"], "turn-1");
        assert_eq!(event["occurred_at"], "2026-05-08T08:00:00+00:00");
    }

    #[test]
    fn live_transcript_delta_event_can_mark_turn_complete() {
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: Some("thread-abc".to_string()),
            local_db_path: None,
            runtime_tx: None,
            live_runtime_tx: None,
        };
        let observed_at = DateTime::parse_from_rfc3339("2026-05-08T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let event = sink.live_transcript_delta_event(
            "turn/completed",
            "",
            Some("turn-1"),
            "item-1",
            3,
            3,
            "hello",
            true,
            observed_at,
        );

        assert_eq!(
            event["dedupe_key"],
            "bridge:live:session-123:thread-abc:turn-1:item-1:3"
        );
        assert_eq!(event["payload"]["item_id"], "item-1");
        assert_eq!(event["payload"]["item_seq"], 3);
        assert_eq!(event["payload"]["live_text"], "hello");
        assert_eq!(event["payload"]["turn_completed"], true);
    }

    #[test]
    fn coalesce_runtime_event_batches_keeps_latest_live_snapshot() {
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: Some("thread-abc".to_string()),
            local_db_path: None,
            runtime_tx: None,
            live_runtime_tx: None,
        };
        let observed_at = DateTime::parse_from_rfc3339("2026-05-08T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let first_live = sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "L",
            Some("turn-1"),
            "item-1",
            1,
            1,
            "L",
            false,
            observed_at,
        );
        let latest_live = sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "H",
            Some("turn-1"),
            "item-1",
            2,
            2,
            "LH",
            false,
            observed_at,
        );
        let phase_event = json!({
            "runtime_key": "codex:session-123",
            "session_id": "session-123",
            "provider": "codex",
            "source": BRIDGE_RUNTIME_SOURCE,
            "kind": "phase_signal",
            "phase": "running",
            "occurred_at": observed_at.to_rfc3339(),
            "dedupe_key": "bridge:phase:session-123:running",
            "payload": {},
        });

        let events = coalesce_runtime_event_batches(vec![
            vec![first_live],
            vec![phase_event.clone()],
            vec![latest_live],
        ]);
        let live_events: Vec<&Value> = events
            .iter()
            .filter(|event| event["source"] == "codex_bridge_live")
            .collect();

        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|event| event == &phase_event));
        assert_eq!(live_events.len(), 1);
        assert_eq!(live_events[0]["payload"]["seq"], 2);
        assert_eq!(live_events[0]["payload"]["live_text"], "LH");
    }

    #[test]
    fn coalesce_runtime_event_batches_keeps_distinct_live_items_for_same_turn() {
        let sink = BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url: "http://127.0.0.1:9".to_string(),
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: Some("thread-abc".to_string()),
            local_db_path: None,
            runtime_tx: None,
            live_runtime_tx: None,
        };
        let observed_at = DateTime::parse_from_rfc3339("2026-05-08T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let first_item = sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "First.",
            Some("turn-1"),
            "item-1",
            1,
            1,
            "First.",
            false,
            observed_at,
        );
        let second_item = sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "Second.",
            Some("turn-1"),
            "item-2",
            2,
            1,
            "Second.",
            false,
            observed_at,
        );

        let events = coalesce_runtime_event_batches(vec![vec![first_item], vec![second_item]]);
        let live_texts: Vec<&str> = events
            .iter()
            .filter(|event| event["source"] == "codex_bridge_live")
            .filter_map(|event| event["payload"]["live_text"].as_str())
            .collect();

        assert_eq!(events.len(), 2);
        assert!(live_texts.contains(&"First."));
        assert!(live_texts.contains(&"Second."));
        assert!(!live_texts.contains(&"First.Second."));
    }

    /// Local HTTP stand-in for the Runtime Host's batch endpoint: answers the first `fail_first` requests 503 and the rest
    /// 200, and reports each request's JSON body on a channel.
    async fn serve_runtime_batches(
        fail_first: usize,
    ) -> (String, mpsc::UnboundedReceiver<(Instant, Value)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut served = 0usize;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    let Some(head_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buffer.len() >= head_end + 4 + length {
                        break Some(buffer[head_end + 4..head_end + 4 + length].to_vec());
                    }
                };
                let Some(body) = body else { continue };
                let _ = tx.send((Instant::now(), serde_json::from_slice(&body).unwrap()));
                served += 1;
                let status = if served <= fail_first {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        (url, rx)
    }

    fn live_snapshot_sink(api_url: String) -> BridgeRuntimeSink {
        BridgeRuntimeSink {
            http: reqwest::Client::new(),
            api_url,
            api_token: "token".to_string(),
            session_id: "session-123".to_string(),
            run_id: Some("run-123".to_string()),
            machine_name: Some("test-box".to_string()),
            thread_id: Some("thread-abc".to_string()),
            local_db_path: None,
            runtime_tx: None,
            live_runtime_tx: None,
        }
    }

    fn live_snapshot(sink: &BridgeRuntimeSink, seq: u64, text: &str) -> Vec<Value> {
        vec![sink.live_transcript_delta_event(
            "item/agentMessage/delta",
            "x",
            Some("turn-1"),
            "item-1",
            seq,
            seq,
            text,
            false,
            Utc::now(),
        )]
    }

    /// A failed POST must not hold the live preview back: what the Runtime Host receives next is the newest snapshot,
    /// merged with everything that arrived during the pause, not the stale batch that failed.
    #[tokio::test]
    async fn live_worker_sends_the_newest_snapshot_after_a_failed_post() {
        let (url, mut requests) = serve_runtime_batches(1).await;
        let sink = live_snapshot_sink(url);
        let (tx, rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let worker = tokio::spawn(run_live_runtime_event_worker(sink.clone(), rx, &[300]));

        tx.send(live_snapshot(&sink, 1, "A")).unwrap();
        let (failed_at, failed) = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed["events"][0]["payload"]["seq"], 1);

        // These arrive while the worker waits to retry.
        tx.send(live_snapshot(&sink, 2, "AB")).unwrap();
        tx.send(live_snapshot(&sink, 3, "ABC")).unwrap();

        let (retried_at, retried) = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        let events = retried["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "one snapshot per item: {events:?}");
        assert_eq!(events[0]["payload"]["seq"], 3);
        assert_eq!(events[0]["payload"]["live_text"], "ABC");
        assert!(retried_at.duration_since(failed_at) < Duration::from_secs(2));

        // Fresh text after the retry goes straight out; nothing stale is replayed.
        tx.send(live_snapshot(&sink, 4, "ABCD")).unwrap();
        let (_, next) = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next["events"][0]["payload"]["seq"], 4);
        assert!(requests.try_recv().is_err(), "no further requests expected");

        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }

    /// Retrying stops after the configured pauses and the worker keeps serving newer snapshots.
    #[tokio::test]
    async fn live_worker_gives_up_on_a_stale_snapshot_and_serves_the_next() {
        let (url, mut requests) = serve_runtime_batches(3).await;
        let sink = live_snapshot_sink(url);
        let (tx, rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let worker = tokio::spawn(run_live_runtime_event_worker(sink.clone(), rx, &[10, 10]));

        tx.send(live_snapshot(&sink, 1, "A")).unwrap();
        for _ in 0..3 {
            let (_, body) = tokio::time::timeout(Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(body["events"][0]["payload"]["seq"], 1);
        }
        tx.send(live_snapshot(&sink, 2, "AB")).unwrap();
        let (_, body) = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body["events"][0]["payload"]["seq"], 2);

        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn process_notification_posts_thinking_tools_and_subagents_as_labelled_live_events() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<Value>>();
        context.runtime.live_runtime_tx = Some(tx);

        for notification in [
            json!({"method": "turn/started", "params": {"turn": {"id": "turn-1", "status": "inProgress"}}}),
            json!({"method": "item/reasoning/summaryTextDelta", "params": {"itemId": "r1", "delta": "weigh options"}}),
            json!({"method": "item/started", "params": {"item": {"id": "c1", "type": "commandExecution", "command": "ls", "status": "inProgress"}}}),
            json!({"method": "item/commandExecution/outputDelta", "params": {"itemId": "c1", "delta": "a\n"}}),
            json!({"method": "item/completed", "params": {"item": {"id": "c1", "type": "commandExecution", "command": "ls", "aggregatedOutput": "a\nb\n", "status": "completed"}}}),
            json!({"method": "item/started", "params": {"item": {"id": "s1", "type": "collabAgentToolCall", "tool": "spawnAgent", "prompt": "count files", "status": "inProgress"}}}),
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "done"}}),
        ] {
            process_notification(&notification, &config, &mut context)
                .await
                .unwrap();
        }
        let mut events = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            events.extend(batch);
        }
        let payload = |index: usize| events[index]["payload"].clone();

        // reasoning goes out as the raw notification, never as the reply's progress kind
        assert_eq!(events[0]["source"], "codex_app_server");
        assert_eq!(payload(0)["progress_kind"], "codex_app_server_jsonrpc");
        assert_eq!(payload(0)["event"]["params"]["delta"], "weigh options");
        // the shell call starts, streams one output update and ends with the full output
        assert_eq!(payload(1)["tool_name"], "shell");
        assert_eq!(payload(1)["status"], "inProgress");
        assert_eq!(payload(2)["output"], "a\n");
        assert_eq!(payload(3)["output"], "a\nb");
        assert_eq!(payload(3)["completed"], true);
        // a subagent call is named for the host's subagent kind
        assert_eq!(payload(4)["tool_name"], "spawn_agent");
        assert_eq!(payload(4)["command"], "count files");
        // reply text is still the only thing posted as transcript text
        assert_eq!(payload(5)["progress_kind"], "bridge_live_transcript_delta");
        assert_eq!(events.len(), 6);
        assert!(!BRIDGE_OPT_OUT_NOTIFICATION_METHODS.contains(&"item/reasoning/summaryTextDelta"));
    }

    #[tokio::test]
    async fn process_notification_resets_live_buffer_for_new_assistant_item() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);

        process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "turn": {"id": "turn-1", "status": "inProgress"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/started",
                "params": {
                    "item": {"id": "item-1", "type": "assistantMessage"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/agentMessage/delta",
                "params": {"itemId": "item-1", "delta": "First."}
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        process_notification(
            &json!({
                "method": "item/started",
                "params": {
                    "item": {"id": "item-2", "type": "assistantMessage"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/agentMessage/delta",
                "params": {"itemId": "item-2", "delta": "Second."}
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(context.live_transcript_item_id.as_deref(), Some("item-2"));
        assert_eq!(context.live_transcript_item_seq, 1);
        assert_eq!(context.live_transcript_seq, 2);
        assert_eq!(context.live_transcript_text, "Second.");
    }

    #[tokio::test]
    async fn completion_preview_keeps_current_item_boundary_with_rollout_text() {
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(
            &rollout_path,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Second complete."}}"#,
        )
        .unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thread-1".to_string());
        let (live_tx, mut live_rx) = mpsc::unbounded_channel();
        context.runtime.live_runtime_tx = Some(live_tx);

        process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "turn": {"id": "turn-1", "status": "inProgress"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/started",
                "params": {
                    "item": {"id": "item-1", "type": "assistantMessage"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/agentMessage/delta",
                "params": {"itemId": "item-1", "delta": "First."}
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/started",
                "params": {
                    "item": {"id": "item-2", "type": "assistantMessage"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "item/agentMessage/delta",
                "params": {"itemId": "item-2", "delta": "Second"}
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        process_notification(
            &json!({
                "method": "turn/completed",
                "params": {
                    "turn": {"id": "turn-1", "status": "completed"}
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        let mut events = Vec::new();
        while let Ok(batch) = live_rx.try_recv() {
            events.extend(batch);
        }
        let completed = events
            .iter()
            .filter(|event| event["source"] == "codex_bridge_live")
            .find(|event| event["payload"]["turn_completed"] == true)
            .expect("completion preview event");

        assert_eq!(completed["payload"]["item_id"], "item-2");
        assert_eq!(completed["payload"]["item_seq"], 2);
        assert_eq!(completed["payload"]["seq"], 3);
        assert_eq!(completed["payload"]["live_text"], "Second complete.");
        assert!(!completed["payload"]["live_text"]
            .as_str()
            .unwrap()
            .contains("First."));
    }

    #[test]
    fn build_request_user_input_answers_prefers_first_option_when_auto_approved() {
        let answers = rpc::request_user_input_answers(
            &json!({
                "questions": [{
                    "id": "color",
                    "options": [
                        {"label": "blue"},
                        {"label": "red"}
                    ]
                }]
            }),
            true,
            "longhouse",
        );
        assert_eq!(answers["color"]["answers"][0], "blue");
    }

    #[tokio::test]
    async fn initialize_client_opts_out_of_high_volume_notifications() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };

        let initialize_task = tokio::spawn(async move {
            let mut client = client;
            initialize_client(&mut client).await.unwrap();
        });

        let init_payload: Value = serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(init_payload["method"], "initialize");
        assert_eq!(
            init_payload["params"]["capabilities"]["optOutNotificationMethods"],
            serde_json::to_value(BRIDGE_OPT_OUT_NOTIFICATION_METHODS).unwrap()
        );

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {}
            })))
            .unwrap();

        initialize_task.await.unwrap();

        let initialized_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(initialized_payload["method"], "initialized");
    }

    #[test]
    fn ipc_socket_path_is_sibling_of_state_file() {
        let state = Path::new("/tmp/codex-bridge/session-42.json");
        let sock = ipc_socket_path(state);
        assert_eq!(sock, Path::new("/tmp/codex-bridge/session-42.sock"));
    }

    #[test]
    fn normalize_bridge_terminal_reason_preserves_the_shared_vocabulary() {
        assert_eq!(
            normalize_bridge_terminal_reason(None),
            TERMINAL_REASON_BRIDGE_STOP
        );
        assert_eq!(
            normalize_bridge_terminal_reason(Some("")),
            TERMINAL_REASON_BRIDGE_STOP
        );
        assert_eq!(
            normalize_bridge_terminal_reason(Some("future-new-reason")),
            TERMINAL_REASON_UNKNOWN
        );
        assert_eq!(
            normalize_bridge_terminal_reason(Some("clean_tui_exit")),
            TERMINAL_REASON_UNKNOWN
        );
        assert_eq!(
            normalize_bridge_terminal_reason(Some(TERMINAL_REASON_PROVIDER_EXIT)),
            TERMINAL_REASON_PROVIDER_EXIT
        );
        assert_eq!(
            raw_bridge_terminal_reason(Some("future-new-reason")).as_deref(),
            Some("future-new-reason")
        );
        assert_eq!(
            raw_bridge_terminal_reason(Some("clean_tui_exit")).as_deref(),
            Some("clean_tui_exit")
        );
    }

    #[test]
    fn tui_detach_keeps_the_run_nonterminal_and_releases_wrapper_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = make_test_context(&temp);
        context.state.owner_pid = Some(1234);
        context.state.owner_process_start_time = Some("start".to_string());

        mark_tui_detached(&mut context).unwrap();

        assert!(context.state.owner_detached);
        assert_eq!(context.state.owner_pid, None);
        assert_eq!(context.state.owner_process_start_time, None);
        assert!(context.state.terminal_disconnected_at.is_some());
        assert_eq!(context.state.status, "ready");
        assert!(context.state.terminal_reason.is_none());
        assert!(context.state.stopped_at.is_none());

        mark_tui_attached(&mut context, 5678, "new-start".to_string()).unwrap();
        assert!(!context.state.owner_detached);
        assert_eq!(context.state.owner_pid, Some(5678));
        assert_eq!(
            context.state.owner_process_start_time.as_deref(),
            Some("new-start")
        );
        assert_eq!(context.state.terminal_disconnected_at, None);
    }

    #[test]
    fn provider_exit_keeps_the_transport_loss_as_the_first_observation() {
        let mut state = BridgeStateFile {
            session_id: "session-123".to_string(),
            run_id: Some("run-1".to_string()),
            status: "ready".to_string(),
            app_server_pid: Some(4242),
            ..Default::default()
        };
        record_first_failure(
            &mut state,
            FAILURE_PROVIDER_TRANSPORT_LOST,
            "connection reset without closing handshake",
        );
        record_first_failure(
            &mut state,
            TERMINAL_REASON_PROVIDER_EXIT,
            "exited with status 17",
        );

        crate::codex_teardown::stamp_terminal_commit(
            &mut state,
            Some("test-box"),
            TERMINAL_REASON_PROCESS_GONE,
            TERMINAL_REASON_PROVIDER_EXIT,
            None,
            Some(17),
            None,
            BRIDGE_RUNTIME_SOURCE,
        );

        assert_eq!(
            state.first_failure_kind.as_deref(),
            Some(FAILURE_PROVIDER_TRANSPORT_LOST)
        );
        assert_eq!(
            state.terminal_reason.as_deref(),
            Some(TERMINAL_REASON_PROVIDER_EXIT)
        );
        assert_eq!(state.app_server_exit_code, Some(17));
        let event = state.terminal_event.unwrap();
        assert_eq!(
            event["payload"]["first_failure_kind"],
            FAILURE_PROVIDER_TRANSPORT_LOST
        );
        assert_eq!(
            event["payload"]["terminal_reason"],
            TERMINAL_REASON_PROVIDER_EXIT
        );
        assert_eq!(event["payload"]["exit_code"], 17);
        assert_eq!(event["payload"]["app_server_pid"], 4242);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn owned_child_exit_is_observed_while_the_transport_channel_remains_open() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let child = Command::new("sh").args(["-c", "exit 17"]).spawn().unwrap();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
        let mut client = RpcClient {
            child: Some(child),
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://127.0.0.1:1".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };

        let event = recv_event(&mut client).await.unwrap();
        let StreamEvent::ChildExited(status) = event else {
            panic!("owned child exit was not observed: {event:?}");
        };
        assert_eq!(status.code(), Some(17));
        drop(events_tx);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_transport_with_a_live_child_is_not_a_terminal_event() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let child = Command::new("sh").args(["-c", "sleep 30"]).spawn().unwrap();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        drop(events_tx);
        let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
        let mut client = RpcClient {
            child: Some(child),
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://127.0.0.1:1".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };

        let event = recv_event(&mut client).await.unwrap();
        assert!(matches!(event, StreamEvent::TransportClosed(_)));
        client.child.as_mut().unwrap().kill().await.unwrap();
        let _ = client.child.as_mut().unwrap().wait().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detach_reconciliation_does_not_invent_exit_for_a_live_child() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        // `sleep` itself, not a shell around it: killing a shell that forked
        // its command leaves the sleep orphaned. `kill_on_drop` stops it if an
        // assertion below fails before the explicit kill.
        let child = Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
        let mut client = RpcClient {
            child: Some(child),
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://127.0.0.1:1".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };

        let status = observe_owned_child_exit(&mut client, Duration::from_millis(25))
            .await
            .unwrap();
        assert!(status.is_none());
        assert!(client.child.as_mut().unwrap().try_wait().unwrap().is_none());
        client.child.as_mut().unwrap().kill().await.unwrap();
        let _ = client.child.as_mut().unwrap().wait().await;
    }

    #[tokio::test]
    async fn stop_ipc_defaults_missing_reason_to_bridge_stop() {
        let reason = parse_stop_ipc_reason(json!({"kind": "stop"})).await;

        assert_eq!(reason, TERMINAL_REASON_BRIDGE_STOP);
    }

    #[tokio::test]
    async fn stop_ipc_classifies_unknown_reason_and_preserves_raw_value() {
        let reason = parse_stop_ipc_reason(json!({
            "kind": "stop",
            "reason": "terminal_disconnected",
        }))
        .await;

        assert_eq!(reason, TERMINAL_REASON_UNKNOWN);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_requires_explicit_provider_termination_acknowledgement() {
        let error = cmd_codex_bridge_stop(BridgeStopConfig {
            session_id: "session-123".to_string(),
            state_root: None,
            terminal_reason: None,
            force: false,
        })
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("kills the provider execution"));
        assert!(error.contains("--force"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_without_live_ipc_fails_closed_and_preserves_state() {
        let temp = tempfile::tempdir().unwrap();
        let session_id = "session-no-ipc";
        let paths = resolve_bridge_paths(Some(temp.path()), session_id, None).unwrap();
        fs::create_dir_all(paths.state_file.parent().unwrap()).unwrap();
        fs::write(&paths.state_file, "stale-but-owned-elsewhere").unwrap();

        let error = cmd_codex_bridge_stop(BridgeStopConfig {
            session_id: session_id.to_string(),
            state_root: Some(temp.path().to_path_buf()),
            terminal_reason: None,
            force: true,
        })
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("refusing destructive fallback cleanup"));
        assert!(paths.state_file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_ipc_socket_is_owner_only_whatever_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("codex-bridge");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o775)).unwrap();
        let sock_path = ipc_socket_path(&state_dir.join("session.json"));
        let (tx, _rx) = mpsc::unbounded_channel::<IpcCommand>();
        let handle = spawn_ipc_listener(sock_path.clone(), tx, None).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&sock_path), 0o600);
        assert_eq!(mode(&state_dir), 0o700);
        handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_steer_serializes_attachments() {
        let temp = tempfile::tempdir().unwrap();
        let sock_path = temp.path().join("bridge.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request_buf = Vec::new();
            stream.read_to_end(&mut request_buf).await.unwrap();
            let request: Value = serde_json::from_slice(&request_buf).unwrap();

            assert_eq!(request["kind"], "steer");
            assert_eq!(request["text"], "redirect");
            assert_eq!(request["thread_id"], "thread-1");
            assert_eq!(request["expected_turn_id"], "turn-1");
            assert_eq!(
                request["attachments"][0]["id"],
                "11111111-1111-1111-1111-111111111111"
            );
            assert_eq!(request["attachments"][0]["mime_type"], "image/png");
            assert_eq!(
                request["attachments"][0]["sha256"],
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert_eq!(
                request["attachments"][0]["blob_url"],
                "/api/agents/sessions/session-123/inputs/1/attachments/11111111-1111-1111-1111-111111111111/blob"
            );

            stream.write_all(b"{\"ok\":true}\n").await.unwrap();
        });
        let attachment = crate::codex_attachments::AttachmentRef {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            mime_type: "image/png".to_string(),
            sha256: "a".repeat(64),
            blob_url:
                "/api/agents/sessions/session-123/inputs/1/attachments/11111111-1111-1111-1111-111111111111/blob"
                    .to_string(),
        };

        send_via_ipc_steer_inner(
            &sock_path,
            "redirect",
            "thread-1",
            "turn-1",
            std::slice::from_ref(&attachment),
        )
        .await
        .unwrap();

        server.await.unwrap();
    }

    /// A long steer message used to hit a fixed 8 KiB buffer and be dropped
    /// with the connection closed and no reply, so the sender saw the message
    /// simply vanish. Anything within the bound now goes through.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_steer_message_larger_than_eight_kilobytes_is_delivered() {
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(handle_ipc_connection(server, tx, None));

        let long_text = "x".repeat(64 * 1024);
        let mut bytes = serde_json::to_vec(&json!({
            "kind": "steer",
            "text": long_text,
            "thread_id": "thread-1",
            "expected_turn_id": "turn-1",
        }))
        .unwrap();
        assert!(bytes.len() > 8192);
        bytes.push(b'\n');
        client.write_all(&bytes).await.unwrap();

        let command = rx.recv().await.unwrap();
        let IpcCommand::Steer { text, reply, .. } = command else {
            panic!("expected steer command");
        };
        assert_eq!(text.len(), long_text.len());
        reply.send(Ok(json!({}))).unwrap();

        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        let parsed: Value = serde_json::from_slice(response.trim_ascii_end()).unwrap();
        assert_eq!(parsed["ok"], true);
        task.await.unwrap().unwrap();
    }

    /// Past the bound the caller gets a reason, not silence.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_oversized_ipc_request_is_refused_out_loud() {
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(handle_ipc_connection(server, tx, None));

        let writer = tokio::spawn(async move {
            let chunk = vec![b'x'; 64 * 1024];
            // No trailing newline: the connection is refused on size, not EOF.
            while client.write_all(&chunk).await.is_ok() {}
            let mut response = Vec::new();
            let _ = client.read_to_end(&mut response).await;
            response
        });

        assert!(task.await.unwrap().is_err());
        let response = writer.await.unwrap();
        let parsed: Value = serde_json::from_slice(response.trim_ascii_end()).unwrap();
        assert_eq!(parsed["ok"], false);
        assert!(parsed["error"]
            .as_str()
            .is_some_and(|error| error.contains("byte limit")));
    }

    #[cfg(unix)]
    async fn parse_stop_ipc_reason(request: Value) -> String {
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(handle_ipc_connection(server, tx, None));

        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.push(b'\n');
        client.write_all(&bytes).await.unwrap();
        client.shutdown().await.unwrap();

        let command = rx.recv().await.unwrap();
        let IpcCommand::Stop {
            terminal_reason,
            reply,
            ..
        } = command
        else {
            panic!("expected stop command");
        };
        reply.send(Ok(json!({}))).unwrap();

        let mut response_buf = Vec::new();
        client.read_to_end(&mut response_buf).await.unwrap();
        parse_stop_ipc_response(&response_buf).unwrap();
        task.await.unwrap().unwrap();
        terminal_reason
    }

    #[test]
    fn parse_stop_ipc_response_rejects_clean_eof() {
        assert!(parse_stop_ipc_response(&[]).is_err());
    }

    #[test]
    fn parse_stop_ipc_response_rejects_truncated_shutdown_reply() {
        assert!(parse_stop_ipc_response(br#"{"ok":true"#).is_err());
    }

    #[test]
    fn parse_stop_ipc_response_accepts_complete_success_payload() {
        assert!(parse_stop_ipc_response(b"{\"ok\":true}\n").is_ok());
    }

    #[test]
    fn parse_stop_ipc_response_rejects_error_payload() {
        let err = parse_stop_ipc_response(b"{\"ok\":false,\"error\":\"boom\"}\n")
            .expect_err("error payload should fail");
        assert!(err.to_string().contains("daemon IPC error: boom"));
    }

    #[test]
    fn codex_runtime_tracker_reads_a_context_compaction_item_as_compacting() {
        let mut tracker = CodexRuntimeTracker::default();
        let phase = |updates: Vec<BridgeRuntimeUpdate>| updates.into_iter().next().unwrap();
        assert_phase_update(
            phase(tracker.handle_notification(
                "turn/started",
                &json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
            )),
            "thinking",
            None,
        );
        let compaction = json!({"item": {"id": "cmp-1", "type": "contextCompaction"}});
        assert_phase_update(
            phase(tracker.handle_notification("item/started", &compaction)),
            "compacting",
            None,
        );
        // Output from elsewhere in the turn does not end it; only the item's own completion does.
        tracker.handle_notification(
            "item/agentMessage/delta",
            &json!({"itemId": "msg-1", "delta": "x"}),
        );
        assert_phase_update(tracker.current_phase_update(), "compacting", None);
        assert_phase_update(
            phase(tracker.handle_notification("item/completed", &compaction)),
            "thinking",
            None,
        );
        // A compaction the turn never completed ends with the turn.
        tracker.handle_notification("item/started", &compaction);
        tracker.handle_notification(
            "turn/completed",
            &json!({"turn": {"id": "turn-1", "status": "completed"}}),
        );
        assert_ne!(
            tracker.current_phase_update(),
            BridgeRuntimeUpdate::Phase {
                phase: "compacting",
                tool_name: None
            }
        );
    }

    #[test]
    fn codex_runtime_tracker_derives_running_and_thinking_from_item_lifecycle() {
        let mut tracker = CodexRuntimeTracker::default();

        assert_phase_update(
            tracker
                .handle_notification(
                    "turn/started",
                    &json!({
                        "turn": {"id": "turn-1", "status": "inProgress"}
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "thinking",
            None,
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "item/started",
                    &json!({
                        "item": {
                            "id": "cmd-1",
                            "type": "commandExecution",
                            "status": "inProgress",
                            "command": "pwd"
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "running",
            Some("shell"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "item/started",
                    &json!({
                        "item": {
                            "id": "mcp-1",
                            "type": "mcpToolCall",
                            "status": "inProgress",
                            "tool": "smart_home_get_state"
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "running",
            Some("smart_home_get_state"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "item/completed",
                    &json!({
                        "item": {
                            "id": "mcp-1",
                            "type": "mcpToolCall",
                            "status": "completed",
                            "tool": "smart_home_get_state"
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "running",
            Some("shell"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "item/completed",
                    &json!({
                        "item": {
                            "id": "cmd-1",
                            "type": "commandExecution",
                            "status": "completed",
                            "command": "pwd"
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "thinking",
            None,
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "turn/completed",
                    &json!({
                        "turn": {"id": "turn-1", "status": "completed"}
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "idle",
            None,
        );
    }

    #[test]
    fn codex_runtime_tracker_uses_waiting_flags_and_request_types() {
        let mut tracker = CodexRuntimeTracker::default();

        assert_phase_update(
            tracker
                .handle_notification(
                    "turn/started",
                    &json!({
                        "turn": {"id": "turn-1", "status": "inProgress"}
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "thinking",
            None,
        );

        assert_phase_update(
            tracker
                .handle_server_request(
                    "item/commandExecution/requestApproval",
                    &json!({"command": "git status"}),
                )
                .unwrap(),
            "blocked",
            Some("shell"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "thread/status/changed",
                    &json!({
                        "status": {
                            "type": "active",
                            "activeFlags": ["waitingOnApproval"]
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "blocked",
            Some("shell"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "thread/status/changed",
                    &json!({
                        "status": {
                            "type": "active",
                            "activeFlags": ["waitingOnUserInput"]
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "needs_user",
            None,
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "thread/status/changed",
                    &json!({
                        "status": {
                            "type": "active",
                            "activeFlags": []
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "thinking",
            None,
        );

        assert_phase_update(
            tracker
                .handle_server_request(
                    "item/fileChange/requestApproval",
                    &json!({"reason": "Need extra write access"}),
                )
                .unwrap(),
            "blocked",
            Some("edit"),
        );

        assert_phase_update(
            tracker
                .handle_notification(
                    "thread/status/changed",
                    &json!({
                        "status": {
                            "type": "idle"
                        }
                    }),
                )
                .into_iter()
                .next()
                .unwrap(),
            "idle",
            None,
        );
    }

    #[test]
    fn codex_runtime_tracker_keepalive_only_replays_live_execution_phases() {
        let mut tracker = CodexRuntimeTracker::default();
        assert!(tracker.keepalive_update(None, None).is_none());

        tracker.handle_notification(
            "turn/started",
            &json!({
                "turn": {"id": "turn-1", "status": "inProgress"}
            }),
        );
        assert_phase_update(
            tracker
                .keepalive_update(None, None)
                .expect("thinking keepalive"),
            "thinking",
            None,
        );

        tracker.handle_notification(
            "item/started",
            &json!({
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "status": "inProgress",
                    "command": "pwd"
                }
            }),
        );
        assert_phase_update(
            tracker
                .keepalive_update(None, None)
                .expect("running keepalive"),
            "running",
            Some("shell"),
        );

        tracker.handle_notification(
            "thread/status/changed",
            &json!({
                "status": {
                    "type": "active",
                    "activeFlags": ["waitingOnApproval"]
                }
            }),
        );
        assert!(tracker.keepalive_update(None, None).is_none());

        tracker.handle_notification(
            "turn/completed",
            &json!({
                "turn": {"id": "turn-1", "status": "completed"}
            }),
        );
        assert!(tracker.keepalive_update(None, None).is_none());
    }

    fn age_silence(tracker: &mut CodexRuntimeTracker, ms: u64) {
        let past = Instant::now()
            .checked_sub(Duration::from_millis(ms))
            .unwrap();
        tracker.last_provider_progress_at = Some(past);
        tracker.active_turn_started_at = Some(past);
    }

    fn start_turn_with_command(tracker: &mut CodexRuntimeTracker) {
        tracker.handle_notification(
            "turn/started",
            &json!({"turn": {"id": "turn-1", "status": "inProgress"}}),
        );
        tracker.handle_notification(
            "item/started",
            &json!({
                "item": {
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "status": "inProgress",
                    "command": "sleep 300"
                }
            }),
        );
    }

    fn stopped_fact() -> StoppedProcessFact {
        StoppedProcessFact {
            pid: 17210,
            ppid: 1,
            pgid: 16956,
            stat: "Ts".to_string(),
            command: "/bin/zsh -lc for n in {1..10}; do ...".to_string(),
            matched_by: "process_group",
        }
    }

    #[test]
    fn stall_tracking_survives_missing_provider_turn_id() {
        // `turn/started` assigns id and status independently, so a partial
        // notification leaves no provider turn id while a turn is genuinely live.
        let mut tracker = CodexRuntimeTracker::default();
        tracker.handle_notification("turn/started", &json!({"turn": {"status": "inProgress"}}));
        assert!(tracker.active_turn_id.is_none());
        assert!(tracker.turn_epoch.is_some(), "local epoch must still start");

        tracker.handle_notification(
            "item/started",
            &json!({
                "item": {"id": "cmd-1", "type": "commandExecution", "status": "inProgress", "command": "sleep 300"}
            }),
        );
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);

        assert_phase_update(
            tracker
                .keepalive_update(None, Some(stopped_fact()))
                .expect("stalled keepalive"),
            "stalled",
            Some("shell"),
        );
        let evidence = tracker.stall_evidence(None).expect("evidence");
        assert_eq!(evidence["turn_identity_missing"], json!(true));
    }

    #[test]
    fn silent_command_stays_running_without_process_corroboration() {
        // A quiet `sleep`/build/CI wait is legitimate. Silence alone is suspicion.
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);

        assert_phase_update(
            tracker
                .keepalive_update(None, None)
                .expect("running keepalive"),
            "running",
            Some("shell"),
        );
        assert!(tracker.stall_episode.is_none());
    }

    #[test]
    fn silent_command_with_stopped_process_stalls_at_two_minutes() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);

        assert_phase_update(
            tracker
                .keepalive_update(None, Some(stopped_fact()))
                .expect("stalled keepalive"),
            "stalled",
            Some("shell"),
        );
        let evidence = tracker.stall_evidence(Some("turn-1")).expect("evidence");
        assert_eq!(evidence["trigger"], json!("stopped_process"));
        assert_eq!(evidence["stopped_process"]["pid"], json!(17210));
        assert_eq!(
            evidence["stopped_process"]["matched_by"],
            json!("process_group")
        );
    }

    #[test]
    fn silent_command_stalls_after_prolonged_silence_without_corroboration() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, PROLONGED_SILENCE_STALL_MS + 1_000);

        assert_phase_update(
            tracker
                .keepalive_update(None, None)
                .expect("stalled keepalive"),
            "stalled",
            Some("shell"),
        );
        assert_eq!(
            tracker.stall_evidence(Some("turn-1")).expect("evidence")["trigger"],
            json!("prolonged_silence")
        );
    }

    #[test]
    fn rollout_growth_counts_as_progress_and_clears_a_stall() {
        // The bridge opts out of token-usage and raw reasoning deltas, so rollout
        // growth is the only visible evidence of model-only work.
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, PROLONGED_SILENCE_STALL_MS + 1_000);
        tracker.keepalive_update(Some(1_000), None);
        assert!(
            tracker.stall_episode.is_some(),
            "first tick establishes baseline and stalls"
        );

        assert_phase_update(
            tracker
                .keepalive_update(Some(2_000), None)
                .expect("running after growth"),
            "running",
            Some("shell"),
        );
        assert!(tracker.stall_episode.is_none());
    }

    #[test]
    fn item_output_resets_the_silence_clock() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);
        tracker.keepalive_update(None, Some(stopped_fact()));
        assert!(tracker.stall_episode.is_some());

        tracker.handle_notification(
            "item/commandExecution/outputDelta",
            &json!({"item_id": "cmd-1", "chunk": "hello"}),
        );
        assert!(tracker.stall_episode.is_none(), "output clears the episode");
        assert_phase_update(
            tracker
                .keepalive_update(None, None)
                .expect("running after output"),
            "running",
            Some("shell"),
        );
    }

    #[test]
    fn attention_state_never_stalls() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        tracker.handle_notification(
            "thread/status/changed",
            &json!({"status": {"type": "active", "activeFlags": ["waitingOnUserInput"]}}),
        );
        age_silence(&mut tracker, PROLONGED_SILENCE_STALL_MS + 1_000);

        assert!(
            tracker
                .keepalive_update(None, Some(stopped_fact()))
                .is_none(),
            "waiting on the user is quiescent, not stalled"
        );
        assert!(tracker.stall_episode.is_none());
    }

    #[test]
    fn late_keepalive_tick_rebases_clocks_instead_of_stalling() {
        // Machine sleep or a starved event loop produces wall-clock silence that
        // is not a wedge.
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        tracker.keepalive_update(None, None);
        tracker.last_keepalive_at = Some(
            Instant::now()
                .checked_sub(Duration::from_millis(KEEPALIVE_LATE_TICK_MS + 5_000))
                .unwrap(),
        );
        age_silence(&mut tracker, PROLONGED_SILENCE_STALL_MS + 1_000);

        assert_phase_update(
            tracker
                .keepalive_update(None, Some(stopped_fact()))
                .expect("running after wake"),
            "running",
            Some("shell"),
        );
        assert!(tracker.stall_episode.is_none());
    }

    #[test]
    fn stall_episode_is_entered_once_and_can_recur_after_progress() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);

        assert!(
            tracker.refresh_stall_state(None, Some(stopped_fact())),
            "first evaluation enters the episode"
        );
        assert!(
            !tracker.refresh_stall_state(None, Some(stopped_fact())),
            "subsequent keepalives must not re-enter the same episode"
        );
        let first_epoch = tracker.stall_episode.as_ref().unwrap().turn_epoch;

        tracker.handle_notification(
            "item/commandExecution/outputDelta",
            &json!({"item_id": "cmd-1"}),
        );
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);
        assert!(
            tracker.refresh_stall_state(None, Some(stopped_fact())),
            "a later silence is a new episode"
        );
        assert_eq!(
            tracker.stall_episode.as_ref().unwrap().turn_epoch,
            first_epoch
        );
    }

    #[test]
    fn probe_is_only_requested_after_the_corroboration_threshold() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        assert!(
            !tracker.stall_probe_needed(),
            "no process scan on the hot path"
        );

        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);
        assert!(tracker.stall_probe_needed());

        tracker.keepalive_update(None, Some(stopped_fact()));
        assert!(
            !tracker.stall_probe_needed(),
            "an open episode does not need re-probing"
        );
    }

    #[test]
    fn turn_completion_clears_stall_state() {
        let mut tracker = CodexRuntimeTracker::default();
        start_turn_with_command(&mut tracker);
        age_silence(&mut tracker, CORROBORATED_STALL_MS + 1_000);
        tracker.keepalive_update(None, Some(stopped_fact()));
        assert!(tracker.stall_episode.is_some());

        tracker.handle_notification(
            "turn/completed",
            &json!({"turn": {"id": "turn-1", "status": "completed"}}),
        );
        assert!(tracker.stall_episode.is_none());
        assert!(tracker.turn_epoch.is_none());
        assert!(tracker.keepalive_update(None, None).is_none());
    }

    #[test]
    fn keepalive_interval_fits_within_thinking_freshness_budget() {
        // Backend PHASE_FRESHNESS["thinking"] = 90s is the shortest TTL.
        // Keepalive must fire before it expires so the phase stays live.
        const BACKEND_THINKING_FRESHNESS_MS: u64 = 90_000;
        const {
            assert!(
                ACTIVE_PHASE_KEEPALIVE_MS < BACKEND_THINKING_FRESHNESS_MS,
                "keepalive interval must be shorter than backend thinking freshness",
            );
        }
    }

    #[test]
    fn keepalive_suppressed_for_needs_user_attention_state() {
        let mut tracker = CodexRuntimeTracker::default();

        // Enter thinking
        tracker.handle_notification(
            "turn/started",
            &json!({
                "turn": {"id": "turn-1", "status": "inProgress"}
            }),
        );
        assert!(tracker.keepalive_update(None, None).is_some());

        // Transition to needs_user (reply needed)
        tracker.handle_notification(
            "thread/status/changed",
            &json!({
                "status": {
                    "type": "active",
                    "activeFlags": ["waitingOnUserInput"]
                }
            }),
        );
        assert!(
            tracker.keepalive_update(None, None).is_none(),
            "keepalive must be suppressed in needs_user state"
        );
    }

    #[tokio::test]
    async fn process_notification_requests_thread_subscription_after_first_thread_start() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-live",
                        "path": "/tmp/thread.jsonl"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-live"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/thread.jsonl")
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-live"));
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::WaitingForTurn.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_waits_for_rollout_materialization_before_subscribing_known_path()
    {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("missing-rollout.jsonl");
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thr-live".to_string());

        let followup = process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "turn": {
                        "id": "turn-live",
                        "status": "inProgress"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-live"));
        assert_eq!(
            context.state.last_turn_status.as_deref(),
            Some("inProgress")
        );
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::WaitingForRollout.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_subscribes_when_known_rollout_is_ready() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("ready-rollout.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thr-live".to_string());

        let followup = process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "turn": {
                        "id": "turn-live",
                        "status": "inProgress"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            followup,
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-live".to_string(),
                thread_path: Some(rollout_path.display().to_string()),
            })
        );
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_adopts_tui_thread_when_prestarted_thread_unused() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let stale_prestart_path = temp.path().join("missing-prestarted-rollout.jsonl");
        let tui_rollout_path = temp.path().join("tui-rollout.jsonl");
        let tui_rollout_path_string = tui_rollout_path.display().to_string();
        fs::write(&tui_rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.launch_mode = Some(LAUNCH_MODE_TUI.to_string());
        context.state.thread_id = Some("thr-prestarted".to_string());
        context.state.thread_path = Some(stale_prestart_path.display().to_string());
        context.runtime.thread_id = Some("thr-prestarted".to_string());
        context.state.thread_subscription_status = Some(
            ThreadSubscriptionStatus::WaitingForTurn
                .as_str()
                .to_string(),
        );

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-tui",
                        "path": tui_rollout_path_string
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            followup,
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-tui".to_string(),
                thread_path: Some(tui_rollout_path_string.clone()),
            })
        );
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-tui"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some(tui_rollout_path_string.as_str())
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-tui"));
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
        assert!(!context.rejected_thread_ids.contains("thr-tui"));
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_follows_active_tui_thread_switch_after_materialized_thread() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let prestarted_rollout_path = temp.path().join("prestarted-rollout.jsonl");
        let tui_rollout_path = temp.path().join("tui-rollout.jsonl");
        let prestarted_rollout_path_string = prestarted_rollout_path.display().to_string();
        let tui_rollout_path_string = tui_rollout_path.display().to_string();
        fs::write(&prestarted_rollout_path, "{\"ok\":true}\n").unwrap();
        fs::write(&tui_rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.launch_mode = Some(LAUNCH_MODE_TUI.to_string());
        context.state.thread_id = Some("thr-prestarted".to_string());
        context.state.thread_path = Some(prestarted_rollout_path_string.clone());
        context.runtime.thread_id = Some("thr-prestarted".to_string());
        context.state.thread_subscription_status = Some(
            ThreadSubscriptionStatus::WaitingForTurn
                .as_str()
                .to_string(),
        );

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-tui",
                        "path": tui_rollout_path_string
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            followup,
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-tui".to_string(),
                thread_path: Some(tui_rollout_path_string.clone()),
            })
        );
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-tui"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some(tui_rollout_path_string.as_str())
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-tui"));
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
        assert!(!context.rejected_thread_ids.contains("thr-tui"));
    }

    #[test]
    fn resumed_tui_cannot_replace_the_pinned_provider_thread() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = make_test_run_config(&temp);
        config.resume_thread_id = Some("thr-resumed".to_string());
        config.resume_thread_path = Some("/tmp/resumed.jsonl".to_string());
        let mut context = make_test_context(&temp);
        context.state.launch_mode = Some(LAUNCH_MODE_TUI.to_string());
        context.state.thread_id = Some("thr-resumed".to_string());
        context.state.thread_path = Some("/tmp/resumed.jsonl".to_string());

        assert!(!active_tui_thread_switch_can_follow(
            "thread/started",
            &config,
            &context,
        ));
        assert!(!active_tui_thread_switch_can_follow(
            "thread/status/changed",
            &config,
            &context,
        ));
        assert!(!unused_prestarted_tui_thread_can_yield(&config, &context,));
    }

    #[test]
    fn stock_tui_owns_resume_only_for_interactive_launches() {
        assert!(tui_owns_startup_resume(
            BridgeLaunchMode::Tui,
            Some("thr-resumed"),
        ));
        assert!(!tui_owns_startup_resume(BridgeLaunchMode::Tui, None));
        assert!(!tui_owns_startup_resume(
            BridgeLaunchMode::DetachedUi,
            Some("thr-resumed"),
        ));
    }

    #[tokio::test]
    async fn matching_tui_resume_notification_waits_for_loaded_thread_before_subscribing() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = make_test_run_config(&temp);
        let rollout_path = temp.path().join("resumed.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();
        config.resume_thread_id = Some("thr-resumed".to_string());
        config.resume_thread_path = Some(rollout_path.display().to_string());
        let mut context = make_test_context(&temp);
        context.state.launch_mode = Some(LAUNCH_MODE_TUI.to_string());
        context.state.thread_id = Some("thr-resumed".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thr-resumed".to_string());
        context.tui_owned_resume_pending = true;
        context.tui_owned_resume_deadline = Some(Instant::now() + Duration::from_secs(30));
        context.state.thread_subscription_status = Some(
            ThreadSubscriptionStatus::WaitingForTurn
                .as_str()
                .to_string(),
        );

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-resumed",
                        "path": rollout_path.display().to_string()
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.subscribed_thread_id, None);
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::WaitingForTurn.as_str())
        );
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
    }

    #[test]
    fn loaded_tui_thread_releases_bridge_subscription_without_racing_cold_resume() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-resumed".to_string());
        context.state.thread_path = Some("/tmp/resumed.jsonl".to_string());
        context.tui_owned_resume_pending = true;
        context.tui_owned_resume_deadline = Some(Instant::now() + Duration::from_secs(30));

        assert!(loaded_thread_list_contains(
            &json!({"data": ["thr-other", "thr-resumed"], "nextCursor": null}),
            "thr-resumed",
        ));
        assert!(!loaded_thread_list_contains(
            &json!({"data": ["thr-other"], "nextCursor": null}),
            "thr-resumed",
        ));
        assert_eq!(pending_thread_subscription(&mut context).unwrap(), None);

        assert_eq!(
            complete_tui_owned_resume_if_loaded(
                &json!({"data": ["thr-resumed"], "nextCursor": null}),
                "thr-resumed",
                &mut context,
            )
            .unwrap(),
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-resumed".to_string(),
                thread_path: Some("/tmp/resumed.jsonl".to_string()),
            })
        );
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );
        assert!(!context.tui_owned_resume_pending);
        assert_eq!(context.tui_owned_resume_deadline, None);
    }

    #[test]
    fn stalled_tui_owned_resume_becomes_visible_failure_without_bridge_fallback_race() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-resumed".to_string());
        context.tui_owned_resume_pending = true;
        context.tui_owned_resume_deadline = Some(Instant::now());

        assert!(expire_tui_owned_resume_if_needed(&mut context, Instant::now()).unwrap());
        assert!(context.tui_owned_resume_pending);
        assert_eq!(context.tui_owned_resume_deadline, None);
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::Failed.as_str())
        );
        assert!(context
            .state
            .thread_subscription_last_error
            .as_deref()
            .is_some_and(|error| error.contains("did not load the pinned thread")));
        assert_eq!(pending_thread_subscription(&mut context).unwrap(), None);
    }

    #[tokio::test]
    async fn mismatched_tui_resume_notification_detaches_from_unpinned_thread() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = make_test_run_config(&temp);
        config.resume_thread_id = Some("thr-resumed".to_string());
        config.resume_thread_path = Some("/tmp/resumed.jsonl".to_string());
        let mut context = make_test_context(&temp);
        context.state.launch_mode = Some(LAUNCH_MODE_TUI.to_string());
        context.state.thread_id = Some("thr-resumed".to_string());
        context.state.thread_path = Some("/tmp/resumed.jsonl".to_string());
        context.runtime.thread_id = Some("thr-resumed".to_string());
        context.tui_owned_resume_pending = true;
        context.tui_owned_resume_deadline = Some(Instant::now() + Duration::from_secs(30));

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-unexpected",
                        "path": "/tmp/unexpected.jsonl"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.status, "detached");
        assert!(!context.tui_owned_resume_pending);
        assert_eq!(context.tui_owned_resume_deadline, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-resumed"));
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ProviderThreadSwitched.as_str())
        );
        assert!(context
            .state
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("observed_thread=thr-unexpected")));
    }

    #[tokio::test]
    async fn process_notification_does_not_replace_thread_candidate_from_turn_started() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-bad".to_string());
        context.state.thread_path = Some("/tmp/bad-thread.jsonl".to_string());
        context.runtime.thread_id = Some("thr-bad".to_string());

        let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let binding = crate::state::session_binding::SessionBinding::new(&conn);
        binding
            .bind(
                &normalize_binding_path("/tmp/bad-thread.jsonl"),
                &context.state.session_id,
                "codex",
            )
            .unwrap();

        let followup = process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": "thr-live",
                    "turn": {
                        "id": "turn-live",
                        "status": "inProgress"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-bad"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/bad-thread.jsonl")
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-bad"));
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
        assert_eq!(
            binding
                .get_for_provider("/tmp/bad-thread.jsonl", "codex")
                .unwrap()
                .as_deref(),
            Some(context.state.session_id.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_ignores_foreign_turn_completion_without_ownership_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some("/tmp/thread-live.jsonl".to_string());
        context.state.active_turn_id = Some("turn-live".to_string());
        context.runtime.thread_id = Some("thr-live".to_string());
        context
            .runtime_tracker
            .mark_turn_started(Some("turn-live".to_string()));

        let followup = process_notification(
            &json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thr-child",
                    "thread": {"id": "thr-child", "source": "cli"},
                    "turn": {
                        "id": "turn-child",
                        "status": "completed"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-live"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/thread-live.jsonl")
        );
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-live"));
        assert_eq!(
            context.runtime_tracker.active_turn_id.as_deref(),
            Some("turn-live")
        );
        assert_eq!(context.state.last_error, None);
    }

    #[tokio::test]
    async fn process_notification_ignores_subagent_thread_started() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-child",
                        "path": "/tmp/child.jsonl",
                        "source": {
                            "subagent": {
                                "thread_spawn": {
                                    "parent_thread_id": "thr-parent",
                                    "depth": 1
                                }
                            }
                        }
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id, None);
        assert_eq!(context.state.thread_path, None);
        assert_eq!(context.runtime.thread_id, None);
        assert!(context.rejected_thread_ids.contains("thr-child"));
    }

    #[tokio::test]
    async fn process_notification_ignores_camel_subagent_thread_started() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-child",
                        "path": "/tmp/child.jsonl",
                        "source": {
                            "subAgent": {
                                "threadSpawn": {
                                    "parentThreadId": "thr-parent",
                                    "depth": 1
                                }
                            }
                        }
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id, None);
        assert_eq!(context.state.thread_path, None);
        assert_eq!(context.runtime.thread_id, None);
        assert!(context.rejected_thread_ids.contains("thr-child"));
    }

    #[tokio::test]
    async fn process_notification_ignores_ephemeral_fork_without_replacing_parent() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-parent".to_string());
        context.state.thread_path = Some("/tmp/parent.jsonl".to_string());
        context.runtime.thread_id = Some("thr-parent".to_string());
        context.subscribed_thread_id = Some("thr-parent".to_string());

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-side",
                        "sessionId": "thr-side",
                        "forkedFromId": "thr-parent",
                        "parentThreadId": null,
                        "ephemeral": true,
                        "path": null,
                        "status": { "type": "idle" }
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/parent.jsonl")
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.subscribed_thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
        assert!(context.rejected_thread_ids.contains("thr-side"));
    }

    #[tokio::test]
    async fn process_notification_ignores_ephemeral_fork_events_without_degrading_parent() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-parent".to_string());
        context.state.thread_path = Some("/tmp/parent.jsonl".to_string());
        context.runtime.thread_id = Some("thr-parent".to_string());

        let fixture = include_str!("../tests/fixtures/codex/ephemeral_side_chat.jsonl");
        for line in fixture.lines() {
            let notification: Value = serde_json::from_str(line).unwrap();
            let followup = process_notification(&notification, &config, &mut context)
                .await
                .unwrap();
            assert_eq!(followup, None);
        }

        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/parent.jsonl")
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.last_error, None);
        assert_eq!(context.state.active_turn_id, None);
        assert_eq!(context.runtime_tracker.active_turn_id, None);
        assert!(context.live_transcript_text.is_empty());
    }

    #[tokio::test]
    async fn process_notification_ignores_rejected_subagent_turn_without_degrading_parent() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-parent".to_string());
        context.state.thread_path = Some("/tmp/parent.jsonl".to_string());
        context.runtime.thread_id = Some("thr-parent".to_string());

        let subagent = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-child",
                        "path": "/tmp/child.jsonl",
                        "source": {
                            "subagent": {
                                "thread_spawn": {
                                    "parent_thread_id": "thr-parent",
                                    "depth": 1
                                }
                            }
                        }
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();
        assert_eq!(subagent, None);
        assert!(context.rejected_thread_ids.contains("thr-child"));

        let turn = process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": "thr-child",
                    "turn": {
                        "id": "turn-child",
                        "status": "inProgress"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(turn, None);
        assert_eq!(context.state.status, "ready");
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/parent.jsonl")
        );
        assert_eq!(context.state.last_error, None);
        assert_eq!(context.state.active_turn_id, None);
    }

    #[tokio::test]
    async fn process_notification_adopts_provider_side_resume_thread_started() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let parent_path = temp.path().join("parent.jsonl");
        let resumed_path = temp.path().join("resumed.jsonl");
        fs::write(&parent_path, "{}\n").unwrap();
        fs::write(&resumed_path, "{}\n").unwrap();
        let parent = parent_path.display().to_string();
        let resumed = resumed_path.display().to_string();
        context.state.thread_id = Some("thr-parent".to_string());
        context.state.thread_path = Some(parent.clone());
        context.runtime.thread_id = Some("thr-parent".to_string());
        context.subscribed_thread_id = Some("thr-parent".to_string());

        let db_path = resolve_bridge_agent_db_path(Some(temp.path())).unwrap();
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let binding = crate::state::session_binding::SessionBinding::new(&conn);
        binding
            .bind(
                &normalize_binding_path(&parent),
                &context.state.session_id,
                "codex",
            )
            .unwrap();
        binding
            .bind(
                &normalize_binding_path(&resumed),
                &context.state.session_id,
                "codex",
            )
            .unwrap();

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-resumed",
                        "path": resumed
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            followup,
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-resumed".to_string(),
                thread_path: Some(resumed.clone()),
            })
        );
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-resumed"));
        assert_eq!(context.state.thread_path.as_deref(), Some(resumed.as_str()));
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-resumed"));
        assert_eq!(context.state.status, "ready");
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );
        assert_eq!(context.state.last_error, None);
        assert_eq!(
            binding
                .get_for_provider(&normalize_binding_path(&parent), "codex")
                .unwrap()
                .as_deref(),
            None
        );
        assert_eq!(
            binding
                .get_for_provider(&normalize_binding_path(&resumed), "codex")
                .unwrap()
                .as_deref(),
            Some(context.state.session_id.as_str())
        );
    }

    #[tokio::test]
    async fn process_notification_degrades_on_detached_foreign_root_thread_started() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let parent_path = temp.path().join("parent.jsonl");
        let resumed_path = temp.path().join("resumed.jsonl");
        fs::write(&parent_path, "{}\n").unwrap();
        fs::write(&resumed_path, "{}\n").unwrap();
        let parent = parent_path.display().to_string();
        let resumed = resumed_path.display().to_string();
        context.state.launch_mode = Some(LAUNCH_MODE_DETACHED_UI.to_string());
        context.state.thread_id = Some("thr-parent".to_string());
        context.state.thread_path = Some(parent.clone());
        context.runtime.thread_id = Some("thr-parent".to_string());
        context.subscribed_thread_id = Some("thr-parent".to_string());

        let followup = process_notification(
            &json!({
                "method": "thread/started",
                "params": {
                    "thread": {
                        "id": "thr-resumed",
                        "path": resumed
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.state.thread_path.as_deref(), Some(parent.as_str()));
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.state.status, "detached");
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ProviderThreadSwitched.as_str())
        );
        assert!(context
            .state
            .last_error
            .as_deref()
            .is_some_and(|message| message.contains("observed_thread=thr-resumed")));
    }

    #[tokio::test]
    async fn status_only_thread_switch_requires_read_only_source_classification() {
        for (source, child, expected_root) in [
            ("unknown", true, None),
            ("unknown", false, None),
            ("cli", false, Some("thr-candidate")),
            ("unknown", true, Some("thr-newer")),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let config = make_test_run_config(&temp);
            let mut context = make_test_context(&temp);
            context.state.thread_id = Some("thr-parent".to_string());
            context.runtime.thread_id = Some("thr-parent".to_string());
            context.subscribed_thread_id = Some("thr-parent".to_string());
            context.state.active_turn_id = Some("turn-parent".to_string());
            let followup = process_notification(
                &json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": "thr-candidate", "status": {"type": "active"}}
                }),
                &config,
                &mut context,
            )
            .await
            .unwrap()
            .expect("unknown thread requires inspection");
            assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
            assert_eq!(context.state.status, "ready");
            let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
            let (events_tx, events_rx) = mpsc::unbounded_channel();
            if expected_root == Some("thr-newer") {
                events_tx.send(StreamEvent::Rpc(json!({
                    "method": "thread/status/changed",
                    "params": {"thread": {"id": "thr-newer", "source": "cli", "status": {"type": "active"}}}
                }))).unwrap();
            }
            events_tx.send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {"thread": {"id": "thr-candidate", "source": source, "parentThreadId": child.then_some("thr-parent"), "forkedFromId": (source == "cli").then_some("thr-parent"), "status": {"type": "active"}}}
            }))).unwrap();
            if let Some(expected_root) = expected_root {
                events_tx
                    .send(StreamEvent::Rpc(json!({
                        "id": 2,
                        "result": {"thread": {"id": expected_root, "source": "cli", "turns": []}}
                    })))
                    .unwrap();
            }
            let mut client = RpcClient {
                child: None,
                child_pid: None,
                child_pgid: None,
                child_ws_url: None,
                outbound: RpcOutbound::WebSocket(outbound_tx),
                events_rx,
                ids: RequestIds::starting_at(1),
                ws_url: "ws://example.test".to_string(),
                ws_auth_token: None,
                token_files: Vec::new(),
            };
            handle_bridge_followup(&config, &mut client, &mut context, followup)
                .await
                .unwrap();
            let first: Value = serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
            assert_eq!(first["method"], "thread/read");
            assert_eq!(first["params"]["includeTurns"], false);
            if let Some(root) = expected_root {
                let resumed: Value =
                    serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
                assert_eq!(resumed["method"], "thread/resume");
                assert_eq!(resumed["params"]["threadId"], root);
                assert_eq!(context.state.thread_id.as_deref(), Some(root));
                assert_eq!(context.state.status, "ready");
            } else {
                assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
                assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-parent"));
                assert_eq!(context.state.status, "ready");
                assert_eq!(context.state.last_error, None);
                assert!(
                    outbound_rx.try_recv().is_err(),
                    "a child or unclassified thread must never be resumed"
                );
                assert_eq!(process_notification(
                    &json!({"method": "item/agentMessage/delta", "params": {"threadId": "thr-candidate", "delta": "child output"}}),
                    &config,
                    &mut context,
                ).await.unwrap(), None);
                assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
                if !child {
                    process_notification(
                        &json!({
                            "method": "thread/status/changed",
                            "params": {"thread": {"id": "thr-candidate", "source": "cli", "status": {"type": "active"}}}
                        }),
                        &config,
                        &mut context,
                    ).await.unwrap();
                    assert_eq!(context.state.thread_id.as_deref(), Some("thr-candidate"));
                }
            }
        }
    }

    #[tokio::test]
    async fn adopt_thread_identity_refuses_subagent_rollout_path() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("child-rollout.jsonl");
        fs::write(
            &rollout_path,
            r#"{"type":"session_meta","timestamp":"2026-04-29T19:48:36Z","payload":{"id":"019ddb6e-114f-7643-89db-86c31a2aa706","source":{"subagent":{"thread_spawn":{"parent_thread_id":"019dd708-573a-7131-a4d9-9ee855520483","depth":1}}}}}"#,
        )
        .unwrap();

        let changed = adopt_thread_identity(
            &config,
            &mut context,
            Some("thr-child".to_string()),
            Some(rollout_path.display().to_string()),
            false,
        )
        .unwrap();

        assert!(!changed);
        assert_eq!(context.state.thread_id, None);
        assert_eq!(context.state.thread_path, None);
    }

    #[test]
    fn pending_thread_subscription_does_not_retry_rejected_thread() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("child-rollout.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.thread_id = Some("thr-child".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.state.thread_subscription_status =
            Some(ThreadSubscriptionStatus::Failed.as_str().to_string());
        context.state.thread_subscription_last_error = Some(
            "thread/resume returned Codex subagent thread thr-child; refusing to adopt as managed primary"
                .to_string(),
        );
        context.rejected_thread_ids.insert("thr-child".to_string());

        let followup = pending_thread_subscription(&mut context).unwrap();

        assert_eq!(followup, None);
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::Failed.as_str())
        );
        assert_eq!(
            context.state.thread_subscription_last_error.as_deref(),
            Some(
                "thread/resume returned Codex subagent thread thr-child; refusing to adopt as managed primary"
            )
        );
    }

    #[tokio::test]
    async fn handle_bridge_followup_redirects_subagent_resume_to_parent() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let parent_path = temp.path().join("parent-rollout.jsonl");
        let child_path = temp.path().join("child-rollout.jsonl");
        fs::write(&parent_path, "{\"ok\":true}\n").unwrap();
        fs::write(&child_path, "{\"ok\":true}\n").unwrap();
        let parent_path_string = parent_path.display().to_string();
        let child_path_string = child_path.display().to_string();
        context.state.thread_id = Some("thr-child".to_string());
        context.state.thread_path = Some(child_path_string.clone());
        context.runtime.thread_id = Some("thr-child".to_string());

        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "thread": {
                        "id": "thr-child",
                        "path": child_path_string,
                        "source": {
                            "subagent": {
                                "thread_spawn": {
                                    "parent_thread_id": "thr-parent",
                                    "depth": 1
                                }
                            }
                        }
                    }
                }
            })))
            .unwrap();
        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 2,
                "result": {
                    "thread": {
                        "id": "thr-parent",
                        "path": parent_path_string
                    }
                }
            })))
            .unwrap();
        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };

        handle_bridge_followup(
            &config,
            &mut client,
            &mut context,
            BridgeFollowup::SubscribeThread {
                thread_id: "thr-child".to_string(),
                thread_path: Some(child_path_string.clone()),
            },
        )
        .await
        .unwrap();

        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some(parent_path_string.as_str())
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.subscribed_thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::Subscribed.as_str())
        );
        assert_eq!(
            context.state.thread_subscription_attempts, 0,
            "adopting the parent starts a fresh subscription-attempt window"
        );
        assert_eq!(context.state.thread_subscription_last_error, None);
        assert!(context.rejected_thread_ids.contains("thr-child"));

        let first_outbound = outbound_rx.recv().await.unwrap();
        let first_payload: Value = serde_json::from_str(&first_outbound).unwrap();
        assert_eq!(
            first_payload.get("method").and_then(Value::as_str),
            Some("thread/resume")
        );
        assert_eq!(
            first_payload
                .pointer("/params/threadId")
                .and_then(Value::as_str),
            Some("thr-child")
        );
        let second_outbound = outbound_rx.recv().await.unwrap();
        let second_payload: Value = serde_json::from_str(&second_outbound).unwrap();
        assert_eq!(
            second_payload
                .pointer("/params/threadId")
                .and_then(Value::as_str),
            Some("thr-parent")
        );
        assert!(second_payload.pointer("/params/path").is_none());
    }

    #[tokio::test]
    async fn adopt_thread_identity_does_not_replace_locked_thread() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some("/tmp/thread-live.jsonl".to_string());
        context.runtime.thread_id = Some("thr-live".to_string());
        context.subscribed_thread_id = Some("thr-live".to_string());

        let changed = adopt_thread_identity(
            &config,
            &mut context,
            Some("thr-other".to_string()),
            Some("/tmp/thread-other.jsonl".to_string()),
            false,
        )
        .unwrap();

        assert!(!changed);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-live"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/thread-live.jsonl")
        );
    }

    #[tokio::test]
    async fn adopt_thread_identity_resets_subscription_tracking_for_new_thread() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-old".to_string());
        context.state.thread_path = Some("/tmp/thread-old.jsonl".to_string());
        context.runtime.thread_id = Some("thr-old".to_string());
        context.state.thread_subscription_status =
            Some(ThreadSubscriptionStatus::Retrying.as_str().to_string());
        context.state.thread_subscription_attempts = 3;
        context.state.thread_subscription_last_error =
            Some("thread/resume failed: no rollout found".to_string());

        let changed = adopt_thread_identity(
            &config,
            &mut context,
            Some("thr-new".to_string()),
            Some("/tmp/thread-new.jsonl".to_string()),
            false,
        )
        .unwrap();

        assert!(changed);
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-new"));
        assert_eq!(
            context.state.thread_path.as_deref(),
            Some("/tmp/thread-new.jsonl")
        );
        assert_eq!(context.runtime.thread_id.as_deref(), Some("thr-new"));
        assert_eq!(context.subscribed_thread_id, None);
        assert_eq!(context.state.thread_subscription_attempts, 0);
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::WaitingForTurn.as_str())
        );
        assert_eq!(context.state.thread_subscription_last_error, None);
    }

    #[tokio::test]
    async fn apply_thread_resume_snapshot_hydrates_active_turn_from_resume_response() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);

        apply_thread_resume_snapshot(
            &config,
            &mut context,
            &json!({
                "thread": {
                    "status": {
                        "type": "active",
                        "activeFlags": []
                    },
                    "turns": [
                        {"id": "turn-old", "status": "completed"},
                        {"id": "turn-live", "status": "inProgress"}
                    ]
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-live"));
        assert_eq!(
            context.state.last_turn_status.as_deref(),
            Some("inProgress")
        );
        assert_eq!(
            context.runtime_tracker.active_turn_id.as_deref(),
            Some("turn-live")
        );
    }

    #[tokio::test]
    async fn process_notification_stops_requesting_thread_subscription_after_bridge_is_subscribed()
    {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thr-live".to_string());

        let followup = process_notification(
            &json!({
                "method": "turn/started",
                "params": {
                    "turn": {
                        "id": "turn-live",
                        "status": "inProgress"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            followup,
            Some(BridgeFollowup::SubscribeThread {
                thread_id: "thr-live".to_string(),
                thread_path: Some(rollout_path.display().to_string()),
            })
        );
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::ReadyToSubscribe.as_str())
        );

        context.subscribed_thread_id = Some("thr-live".to_string());
        let followup = process_notification(
            &json!({
                "method": "item/started",
                "params": {
                    "item": {
                        "id": "item-1",
                        "type": "commandExecution"
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(
            context.state.thread_subscription_status.as_deref(),
            Some(ThreadSubscriptionStatus::Subscribed.as_str())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_notification_wakes_daemon_for_agent_message_delta() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();
        context.state.thread_id = Some("thr-live".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.state.active_turn_id = Some("turn-live".to_string());
        context.runtime.thread_id = Some("thr-live".to_string());

        let socket_path = resolve_bridge_transcript_wake_socket_path(Some(temp.path())).unwrap();
        fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();

        let followup = process_notification(
            &json!({
                "method": "item/agentMessage/delta",
                "params": {
                    "threadId": "thr-live",
                    "delta": "hello"
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .expect("wake connection")
            .unwrap();
        let mut body = Vec::new();
        stream.read_to_end(&mut body).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["provider"], "codex");
        assert_eq!(payload["path"], rollout_path.display().to_string());
        assert_eq!(payload["phase"], "running");
        assert_eq!(payload["session_id"], config.session_id);
        assert_eq!(payload["turn_id"], "turn-live");
        assert_eq!(payload["wake_reason"], "progress");
        assert!(payload["observed_at_ms"].as_i64().is_some());
        assert_eq!(
            payload["file_len_hint"].as_u64(),
            Some(fs::metadata(&rollout_path).unwrap().len())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_turn_start_marks_active_and_wakes_daemon() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let rollout_path = temp.path().join("thread.jsonl");
        fs::write(&rollout_path, "{\"ok\":true}\n").unwrap();

        let socket_path = resolve_bridge_transcript_wake_socket_path(Some(temp.path())).unwrap();
        fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.state.thread_path = Some(rollout_path.display().to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        let config = make_test_run_config(&temp);

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "turn": {"id": "turn-live", "status": "inProgress"}
                }
            })))
            .unwrap();

        let summary = handle_ipc_turn_start(
            &config,
            &mut client,
            &mut context,
            "continue",
            "thr_test",
            &[],
        )
        .await
        .unwrap();

        assert_eq!(summary.turn_id, "turn-live");
        assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-live"));
        assert_eq!(
            context.state.last_turn_status.as_deref(),
            Some("inProgress")
        );
        assert_eq!(
            context.runtime_tracker.active_turn_id.as_deref(),
            Some("turn-live")
        );

        let request_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(request_payload["method"], "turn/start");

        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .expect("wake connection")
            .unwrap();
        let mut body = Vec::new();
        stream.read_to_end(&mut body).await.unwrap();
        let payload: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["provider"], "codex");
        assert_eq!(payload["path"], rollout_path.display().to_string());
        assert_eq!(payload["phase"], "running");
        assert_eq!(payload["session_id"], config.session_id);
        assert_eq!(payload["turn_id"], "turn-live");
        assert_eq!(payload["wake_reason"], "turn_started");
        assert!(payload["observed_at_ms"].as_i64().is_some());
        assert_eq!(
            payload["file_len_hint"].as_u64(),
            Some(fs::metadata(&rollout_path).unwrap().len())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_turn_start_sends_a_literal_as_a_message_with_one_slash_dropped() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();
        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        let config = make_test_run_config(&temp);
        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {"turn": {"id": "turn-live", "status": "inProgress"}}
            })))
            .unwrap();

        let summary = handle_ipc_turn_start(
            &config,
            &mut client,
            &mut context,
            "//goal is a word",
            "thr_test",
            &[],
        )
        .await
        .unwrap();

        assert_eq!(summary.command, None);
        let request: Value = serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(request["method"], "turn/start", "a literal is not /goal");
        assert_eq!(request["params"]["input"][0]["text"], "/goal is a word");
    }

    #[test]
    fn thread_resume_params_omits_missing_path() {
        let params = thread_resume_params("thr-live", None);

        assert_eq!(
            params.get("threadId").and_then(Value::as_str),
            Some("thr-live")
        );
        assert!(params.get("path").is_none());
    }

    #[test]
    fn thread_resume_params_includes_path_when_available() {
        let params = thread_resume_params("thr-live", Some("/tmp/thread.jsonl"));

        assert_eq!(
            params.get("threadId").and_then(Value::as_str),
            Some("thr-live")
        );
        assert_eq!(
            params.get("path").and_then(Value::as_str),
            Some("/tmp/thread.jsonl")
        );
    }

    #[test]
    fn retryable_thread_subscription_errors_cover_missing_and_empty_rollouts() {
        assert!(is_retryable_thread_subscription_error(
            "thread/resume failed: {\"code\":-32600,\"message\":\"no rollout found for thread id thr-live\"}"
        ));
        assert!(is_retryable_thread_subscription_error(
            "thread/resume failed: {\"code\":-32603,\"message\":\"failed to load rollout `/tmp/thread.jsonl` for thread thr-live: rollout at /tmp/thread.jsonl is empty\"}"
        ));
        assert!(!is_retryable_thread_subscription_error(
            "thread/resume failed: {\"code\":-32000,\"message\":\"permission denied\"}"
        ));
    }

    #[tokio::test]
    async fn send_request_with_runtime_handles_interleaved_requests_and_notifications() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        let config = make_test_run_config(&temp);

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": "srv-1",
                "method": "item/tool/requestUserInput",
                "params": {
                    "questions": [{
                        "id": "color",
                        "options": [{"label": "blue"}, {"label": "red"}],
                    }]
                }
            })))
            .unwrap();
        events_tx
            .send(StreamEvent::Rpc(json!({
                "method": "turn/started",
                "params": {
                    "threadId": "thr_test",
                    "turn": {"id": "turn-live", "status": "inProgress", "items": []}
                }
            })))
            .unwrap();
        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "turn": {"id": "turn-live", "status": "inProgress"}
                }
            })))
            .unwrap();

        let response = send_request_with_runtime(
            &mut client,
            "turn/start",
            json!({
                "threadId": "thr_test",
                "input": [{"type": "text", "text": "continue"}],
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(
            extract_string(&response, &["turn", "id"]).as_deref(),
            Some("turn-live")
        );
        assert_eq!(context.state.active_turn_id.as_deref(), Some("turn-live"));
        assert_eq!(
            context.state.last_turn_status.as_deref(),
            Some("inProgress")
        );

        let request_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(request_payload["method"], "turn/start");

        let approval_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(approval_payload["id"], "srv-1");
        assert_eq!(
            approval_payload["result"]["answers"]["color"]["answers"][0],
            "blue"
        );
    }

    #[tokio::test]
    async fn user_input_request_detection_emits_non_answerable_pause_event() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;

        handle_server_request(
            &config,
            json!({
                "id": "srv-1",
                "method": "item/tool/requestUserInput",
                "params": {
                    "threadId": "thr_test",
                    "turnId": "turn-live",
                    "itemId": "input-1",
                    "questions": [{
                        "id": "color",
                        "header": "Color",
                        "question": "Pick one",
                        "options": [{"label": "blue"}, {"label": "red"}]
                    }]
                }
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], "srv-1");
        assert_eq!(
            response_payload["result"]["answers"]["color"]["answers"],
            json!([])
        );
        assert!(context.pending_pause_requests.lock().await.is_empty());

        // A phase and its pause edge are semantic transitions on one ordered
        // bridge stream; receiving by kind would hide a reordering regression.
        let events = tokio::time::timeout(Duration::from_secs(2), async {
            let mut events = Vec::new();
            while events.len() < 2 {
                events.extend(
                    runtime_rx
                        .recv()
                        .await
                        .expect("runtime event channel closed"),
                );
            }
            events
        })
        .await
        .expect("timed out waiting for runtime transitions");
        let phase_event = &events[0];
        assert_eq!(phase_event["kind"], "phase_signal");
        assert_eq!(phase_event["run_id"], "run-123");
        assert_eq!(phase_event["phase"], "needs_user");
        assert_eq!(phase_event["payload"]["pause_request_still_pending"], false);

        let pause_event = &events[1];
        assert_eq!(pause_event["kind"], "pause_request");
        assert_eq!(pause_event["run_id"], "run-123");
        assert_eq!(pause_event["provider"], "codex");
        assert_eq!(pause_event["payload"]["provider_request_id"], "srv-1");

        assert_eq!(
            pause_event["payload"]["request_key"],
            "codex:codex:session-123:srv-1"
        );
        assert_eq!(pause_event["payload"]["can_respond"], false);
        assert_eq!(
            pause_event["payload"]["request_payload"]["questions"][0]["id"],
            "color"
        );
    }

    #[test]
    fn plan_approval_detection_requires_plan_context_and_binary_decision() {
        assert!(is_plan_approval_request(
            "item/tool/requestUserInput",
            &json!({
                "questions": [{
                    "id": "plan_decision",
                    "header": "Plan approval",
                    "question": "Approve this plan?",
                    "options": [
                        {"label": "Approve", "description": "Proceed"},
                        {"label": "Reject", "description": "Revise"}
                    ]
                }]
            }),
        ));

        assert!(!is_plan_approval_request(
            "item/tool/requestUserInput",
            &json!({
                "questions": [{
                    "id": "access",
                    "header": "Approval",
                    "question": "Approve shell access?",
                    "options": [
                        {"label": "Approve", "description": "Allow"},
                        {"label": "Reject", "description": "Deny"}
                    ]
                }]
            }),
        ));

        assert!(!is_plan_approval_request(
            "item/tool/requestUserInput",
            &json!({
                "questions": [{
                    "id": "explanation",
                    "header": "Explanation approval",
                    "question": "Approve this explanation?",
                    "options": [
                        {"label": "Disapprove", "description": "No"},
                        {"label": "Reject", "description": "Revise"}
                    ]
                }]
            }),
        ));

        assert!(!is_plan_approval_request(
            "mcpServer/elicitation/request",
            &json!({"message": "Approve this plan?"}),
        ));
    }

    #[tokio::test]
    async fn plan_approval_request_declines_immediately_without_hold() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;
        config.hold_user_input_requests = false;

        handle_server_request(
            &config,
            json!({
                "id": "srv-plan-1",
                "method": "item/tool/requestUserInput",
                "params": codex_plan_approval_params(),
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], "srv-plan-1");
        assert_eq!(
            response_payload["result"]["answers"]["plan_decision"]["answers"],
            json!([])
        );
        assert!(context.pending_pause_requests.lock().await.is_empty());

        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        assert_eq!(pause_event["payload"]["kind"], "plan_approval");
        assert_eq!(pause_event["payload"]["can_respond"], false);
        assert_eq!(
            pause_event["payload"]["provider_ref"]["reply_transport"],
            REPLY_TRANSPORT_MANAGED_PUSH
        );
    }

    #[tokio::test]
    async fn plan_approval_auto_answers_first_option_without_hold() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let config = make_test_run_config(&temp);

        handle_server_request(
            &config,
            json!({
                "id": "srv-plan-1",
                "method": "item/tool/requestUserInput",
                "params": codex_plan_approval_params(),
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], "srv-plan-1");
        assert_eq!(
            response_payload["result"]["answers"]["plan_decision"]["answers"],
            json!(["Approve"])
        );
        assert!(context.pending_pause_requests.lock().await.is_empty());

        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        assert_eq!(pause_event["payload"]["kind"], "plan_approval");
        assert_eq!(pause_event["payload"]["can_respond"], false);
        assert_eq!(
            pause_event["payload"]["provider_ref"]["reply_transport"],
            REPLY_TRANSPORT_MANAGED_PUSH
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_user_input_request_can_be_answered_over_ipc_while_turn_start_waits() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx.clone()),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let responder = PauseRequestResponder {
            pending: context.pending_pause_requests.clone(),
            outbound: outbound_tx,
            runtime: context.runtime.clone(),
        };
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;
        config.hold_user_input_requests = true;

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": "srv-1",
                "method": "item/tool/requestUserInput",
                "params": {
                    "threadId": "thr_test",
                    "turnId": "turn-live",
                    "itemId": "input-1",
                    "questions": [{
                        "id": "color",
                        "header": "Color",
                        "question": "Pick one",
                        "options": [{"label": "blue"}, {"label": "red"}]
                    }]
                }
            })))
            .unwrap();

        let task = tokio::spawn(async move {
            let mut client = client;
            let mut context = context;
            send_request_with_runtime(
                &mut client,
                "turn/start",
                json!({
                    "threadId": "thr_test",
                    "input": [{"type": "text", "text": "continue"}],
                }),
                &config,
                &mut context,
            )
            .await
        });

        let turn_start_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(turn_start_payload["method"], "turn/start");

        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        assert_eq!(pause_event["run_id"], "run-123");
        let request_key = pause_event["payload"]["request_key"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(pause_event["payload"]["can_respond"], true);

        events_tx
            .send(StreamEvent::Rpc(json!({
                "method": "turn/started",
                "params": {
                    "threadId": "thr_test",
                    "turn": {"id": "turn-live", "status": "inProgress", "items": []}
                }
            })))
            .unwrap();
        let phase_event = recv_runtime_event_kind(&mut runtime_rx, "phase_signal").await;
        assert_eq!(phase_event["run_id"], "run-123");
        assert_eq!(phase_event["phase"], "thinking");
        assert_eq!(phase_event["payload"]["pause_request_still_pending"], true);

        let (mut ipc_client, ipc_server) = tokio::net::UnixStream::pair().unwrap();
        let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
        let ipc_task = tokio::spawn(handle_ipc_connection(ipc_server, ipc_tx, Some(responder)));
        let mut request = serde_json::to_vec(&json!({
            "kind": "pause_response",
            "request_key": request_key,
            "decision": "answer",
            "answers": {"color": ["red"]},
            "message": "Use red."
        }))
        .unwrap();
        request.push(b'\n');
        ipc_client.write_all(&request).await.unwrap();
        ipc_client.shutdown().await.unwrap();

        let provider_response: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(provider_response["id"], "srv-1");
        assert_eq!(
            provider_response["result"]["answers"]["color"]["answers"],
            json!(["red"])
        );

        let pause_resolution = recv_runtime_event_kind(&mut runtime_rx, "pause_resolution").await;
        assert_eq!(pause_resolution["run_id"], "run-123");
        assert_eq!(pause_resolution["payload"]["status"], "resolved");
        assert_eq!(pause_resolution["payload"]["provider_request_id"], "srv-1");

        let mut ipc_response = Vec::new();
        ipc_client.read_to_end(&mut ipc_response).await.unwrap();
        let ipc_response: Value = serde_json::from_slice(&ipc_response).unwrap();
        assert_eq!(ipc_response["ok"], true);
        assert_eq!(ipc_response["status"], "resolved");
        assert_eq!(
            ipc_response["response_payload"],
            pause_resolution["payload"]["response_payload"]
        );
        assert_eq!(ipc_response["response_text"], "Use red.");
        ipc_task.await.unwrap().unwrap();

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "turn": {"id": "turn-live", "status": "inProgress"}
                }
            })))
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(
            extract_string(&response, &["turn", "id"]).as_deref(),
            Some("turn-live")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_plan_approval_request_projects_distinct_kind_and_roundtrips() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx.clone()),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let responder = PauseRequestResponder {
            pending: context.pending_pause_requests.clone(),
            outbound: outbound_tx,
            runtime: context.runtime.clone(),
        };
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;
        config.hold_user_input_requests = true;

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": "srv-plan-1",
                "method": "item/tool/requestUserInput",
                "params": codex_plan_approval_params()
            })))
            .unwrap();

        let task = tokio::spawn(async move {
            let mut client = client;
            let mut context = context;
            send_request_with_runtime(
                &mut client,
                "turn/start",
                json!({
                    "threadId": "thr_test",
                    "input": [{"type": "text", "text": "continue"}],
                }),
                &config,
                &mut context,
            )
            .await
        });

        let turn_start_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(turn_start_payload["method"], "turn/start");

        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        let request_key = pause_event["payload"]["request_key"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(pause_event["payload"]["kind"], "plan_approval");
        assert_eq!(pause_event["payload"]["can_respond"], true);
        assert_eq!(
            pause_event["payload"]["provider_ref"]["reply_transport"],
            REPLY_TRANSPORT_MANAGED_PUSH
        );
        assert_eq!(pause_event["payload"]["title"], "Plan approval required");
        assert_eq!(
            pause_event["payload"]["summary"],
            "The agent needs approval before it can continue with this plan."
        );
        assert_eq!(
            pause_event["payload"]["request_payload"]["questions"][0]["id"],
            "plan_decision"
        );

        let (mut ipc_client, ipc_server) = tokio::net::UnixStream::pair().unwrap();
        let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
        let ipc_task = tokio::spawn(handle_ipc_connection(ipc_server, ipc_tx, Some(responder)));
        let mut request = serde_json::to_vec(&json!({
            "kind": "pause_response",
            "request_key": request_key,
            "decision": "answer",
            "answers": {"plan_decision": ["Approve"]},
            "message": "Approved."
        }))
        .unwrap();
        request.push(b'\n');
        ipc_client.write_all(&request).await.unwrap();
        ipc_client.shutdown().await.unwrap();

        let provider_response: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(provider_response["id"], "srv-plan-1");
        assert_eq!(
            provider_response["result"]["answers"]["plan_decision"]["answers"],
            json!(["Approve"])
        );

        let pause_resolution = recv_runtime_event_kind(&mut runtime_rx, "pause_resolution").await;
        assert_eq!(pause_resolution["payload"]["status"], "resolved");
        assert_eq!(
            pause_resolution["payload"]["provider_request_id"],
            "srv-plan-1"
        );

        let mut ipc_response = Vec::new();
        ipc_client.read_to_end(&mut ipc_response).await.unwrap();
        let ipc_response: Value = serde_json::from_slice(&ipc_response).unwrap();
        assert_eq!(ipc_response["ok"], true);
        assert_eq!(ipc_response["status"], "resolved");
        ipc_task.await.unwrap().unwrap();

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "turn": {"id": "turn-live", "status": "inProgress"}
                }
            })))
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(
            extract_string(&response, &["turn", "id"]).as_deref(),
            Some("turn-live")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_permission_approval_can_be_answered_over_ipc() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx.clone()),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr_test".to_string());
        context.runtime.thread_id = Some("thr_test".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        let responder = PauseRequestResponder {
            pending: context.pending_pause_requests.clone(),
            outbound: outbound_tx,
            runtime: context.runtime.clone(),
        };
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;
        config.hold_permission_requests = true;

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": "srv-approval-1",
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "threadId": "thr_test",
                    "turnId": "turn-live",
                    "itemId": "cmd-1",
                    "command": "rm -rf build"
                }
            })))
            .unwrap();

        let task = tokio::spawn(async move {
            let mut client = client;
            let mut context = context;
            send_request_with_runtime(
                &mut client,
                "turn/start",
                json!({
                    "threadId": "thr_test",
                    "input": [{"type": "text", "text": "continue"}],
                }),
                &config,
                &mut context,
            )
            .await
        });

        let turn_start_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(turn_start_payload["method"], "turn/start");

        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        let request_key = pause_event["payload"]["request_key"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(pause_event["payload"]["can_respond"], true);
        assert_eq!(pause_event["payload"]["kind"], "permission_prompt");
        assert_eq!(
            pause_event["payload"]["request_payload"]["approval"]["command"],
            "rm -rf build"
        );

        // The provider JSON-RPC response must NOT be sent immediately: the only
        // thing on the wire so far is turn/start. Answering over IPC produces it.
        let (mut ipc_client, ipc_server) = tokio::net::UnixStream::pair().unwrap();
        let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
        let ipc_task = tokio::spawn(handle_ipc_connection(ipc_server, ipc_tx, Some(responder)));
        let mut request = serde_json::to_vec(&json!({
            "kind": "pause_response",
            "request_key": request_key,
            "decision": "allow",
            "message": "Approved."
        }))
        .unwrap();
        request.push(b'\n');
        ipc_client.write_all(&request).await.unwrap();
        ipc_client.shutdown().await.unwrap();

        let provider_response: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(provider_response["id"], "srv-approval-1");
        assert_eq!(provider_response["result"], json!({ "decision": "accept" }));

        let pause_resolution = recv_runtime_event_kind(&mut runtime_rx, "pause_resolution").await;
        assert_eq!(pause_resolution["payload"]["status"], "resolved");
        assert_eq!(
            pause_resolution["payload"]["provider_request_id"],
            "srv-approval-1"
        );

        let mut ipc_response = Vec::new();
        ipc_client.read_to_end(&mut ipc_response).await.unwrap();
        let ipc_response: Value = serde_json::from_slice(&ipc_response).unwrap();
        assert_eq!(ipc_response["ok"], true);
        assert_eq!(ipc_response["status"], "resolved");
        ipc_task.await.unwrap().unwrap();

        events_tx
            .send(StreamEvent::Rpc(json!({
                "id": 1,
                "result": {
                    "turn": {"id": "turn-live", "status": "inProgress"}
                }
            })))
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(
            extract_string(&response, &["turn", "id"]).as_deref(),
            Some("turn-live")
        );
    }

    #[tokio::test]
    async fn permission_approval_auto_accepts_immediately_without_hold() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.runtime.runtime_tx = Some(runtime_tx);
        let mut config = make_test_run_config(&temp);
        // Zero-prompt detached bridge posture: auto_approve on, hold off.
        config.auto_approve = true;
        config.hold_permission_requests = false;

        handle_server_request(
            &config,
            json!({
                "id": 7,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "threadId": "thr_test",
                    "turnId": "turn-live",
                    "itemId": "cmd-1",
                    "command": "echo hi"
                }
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        // Immediate auto-accept on the wire, no held pause request.
        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], 7);
        assert_eq!(response_payload["result"], json!({ "decision": "accept" }));
        assert!(context.pending_pause_requests.lock().await.is_empty());

        // The emitted pause_request must advertise can_respond=false (detection only).
        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        assert_eq!(pause_event["payload"]["can_respond"], false);
        assert_eq!(pause_event["payload"]["kind"], "permission_prompt");
    }

    #[tokio::test]
    async fn rejected_ephemeral_thread_request_declines_without_parent_attention() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-parent".to_string());
        context.runtime.thread_id = Some("thr-parent".to_string());
        context.runtime.runtime_tx = Some(runtime_tx);
        context.rejected_thread_ids.insert("thr-side".to_string());
        let mut config = make_test_run_config(&temp);
        config.auto_approve = true;

        handle_server_request(
            &config,
            json!({
                "id": 7,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "threadId": "thr-side",
                    "turnId": "turn-side",
                    "itemId": "cmd-side",
                    "command": "touch should-not-run"
                }
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], 7);
        assert_eq!(response_payload["result"], json!({ "decision": "decline" }));
        assert!(context.pending_pause_requests.lock().await.is_empty());
        assert_eq!(context.runtime_tracker.attention_state, None);
        assert!(runtime_rx.try_recv().is_err());
        assert_eq!(context.state.thread_id.as_deref(), Some("thr-parent"));
        assert_eq!(context.state.status, "ready");
    }

    #[tokio::test]
    async fn mcp_elicitation_detection_emits_pause_event_and_declines_by_default() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();

        let mut client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        let mut context = make_test_context(&temp);
        context.runtime.runtime_tx = Some(runtime_tx);
        let mut config = make_test_run_config(&temp);
        config.auto_approve = false;

        handle_server_request(
            &config,
            json!({
                "id": 42,
                "method": "mcpServer/elicitation/request",
                "params": {
                    "serverName": "prefs",
                    "message": "Choose a storage backend",
                    "mode": "form",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"storage": {"type": "string"}}
                    }
                }
            }),
            &mut client,
            &mut context,
        )
        .await
        .unwrap();

        let response_payload: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(response_payload["id"], 42);
        assert_eq!(response_payload["result"]["action"], "decline");
        assert_eq!(response_payload["result"]["content"], Value::Null);

        let phase_event = recv_runtime_event_kind(&mut runtime_rx, "phase_signal").await;
        assert_eq!(phase_event["run_id"], "run-123");
        assert_eq!(phase_event["phase"], "needs_user");
        let pause_event = recv_runtime_event_kind(&mut runtime_rx, "pause_request").await;
        assert_eq!(pause_event["run_id"], "run-123");
        assert_eq!(pause_event["payload"]["provider_request_id"], "42");
        assert_eq!(pause_event["payload"]["can_respond"], false);
        assert_eq!(
            pause_event["payload"]["summary"],
            "prefs needs your answer before the agent can continue."
        );
        assert_eq!(
            pause_event["payload"]["request_payload"]["questions"][0]["question"],
            "Choose a storage backend"
        );
        assert_eq!(
            pause_event["payload"]["request_payload"]["requestedSchema"]["properties"]["storage"]
                ["type"],
            "string"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_mcp_elicitation_accepts_content_over_ipc() {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let (runtime_tx, mut runtime_rx) = mpsc::unbounded_channel::<Vec<Value>>();
        let temp = tempfile::tempdir().unwrap();
        let pending = Arc::new(Mutex::new(BTreeMap::new()));
        let provider_request = PendingProviderRequest {
            request_key: "codex:codex:session-123:99".to_string(),
            provider_request_id: "99".to_string(),
            method: "mcpServer/elicitation/request".to_string(),
            request_id: json!(99),
            params: json!({
                "serverName": "prefs",
                "message": "Choose a storage backend",
                "mode": "form"
            }),
        };
        pending
            .lock()
            .await
            .insert(provider_request.request_key.clone(), provider_request);
        let mut runtime = make_test_context(&temp).runtime;
        runtime.runtime_tx = Some(runtime_tx);
        let responder = PauseRequestResponder {
            pending,
            outbound: outbound_tx,
            runtime,
        };

        let (mut ipc_client, ipc_server) = tokio::net::UnixStream::pair().unwrap();
        let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
        let ipc_task = tokio::spawn(handle_ipc_connection(ipc_server, ipc_tx, Some(responder)));
        let mut request = serde_json::to_vec(&json!({
            "kind": "pause_response",
            "request_key": "codex:codex:session-123:99",
            "decision": "answer",
            "content": {"storage": "sqlite"}
        }))
        .unwrap();
        request.push(b'\n');
        ipc_client.write_all(&request).await.unwrap();
        ipc_client.shutdown().await.unwrap();

        let provider_response: Value =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(provider_response["id"], 99);
        assert_eq!(provider_response["result"]["action"], "accept");
        assert_eq!(provider_response["result"]["content"]["storage"], "sqlite");

        let pause_resolution = recv_runtime_event_kind(&mut runtime_rx, "pause_resolution").await;
        assert_eq!(pause_resolution["payload"]["status"], "resolved");
        assert_eq!(pause_resolution["payload"]["provider_request_id"], "99");

        let mut ipc_response = Vec::new();
        ipc_client.read_to_end(&mut ipc_response).await.unwrap();
        let ipc_response: Value = serde_json::from_slice(&ipc_response).unwrap();
        assert_eq!(ipc_response["ok"], true);
        assert_eq!(ipc_response["status"], "resolved");
        assert_eq!(
            ipc_response["response_payload"],
            pause_resolution["payload"]["response_payload"]
        );
        ipc_task.await.unwrap().unwrap();
    }

    #[test]
    fn classify_steer_error_recognizes_turn_state_races() {
        for sample in [
            "turn/steer failed: { code: -32602, message: \"turn is not active\" }",
            "turn/steer failed: expected turn id does not match active turn",
            "turn/steer failed: expectedTurnId mismatch",
            "turn/steer failed: turn has already completed",
            "turn/steer failed: turn interrupted before steer",
            "turn/steer failed: no active turn",
            "turn/steer failed: turn ended",
        ] {
            assert!(
                classify_steer_error_as_turn_ended(sample),
                "expected {sample:?} to classify as turn_ended",
            );
        }
    }

    #[tokio::test]
    async fn send_via_ipc_steer_roundtrips_ok_response() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("steer.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        let sock_clone = sock.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _addr) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
                .await
                .unwrap();
            let request: Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(request["kind"], "steer");
            assert_eq!(request["text"], "ipc steer");
            assert_eq!(request["thread_id"], "thr-1");
            assert_eq!(request["expected_turn_id"], "turn-1");
            let response = b"{\"ok\": true}\n";
            tokio::io::AsyncWriteExt::write_all(&mut stream, response)
                .await
                .unwrap();
            drop(stream);
            let _ = sock_clone;
        });

        send_via_ipc_steer(&sock, "ipc steer", "thr-1", "turn-1", &[])
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn send_via_ipc_steer_surfaces_daemon_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("steer-err.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        tokio::spawn(async move {
            let (mut stream, _addr) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
                .await
                .unwrap();
            let response = b"{\"ok\": false, \"error\": \"turn/steer failed: no active turn\"}\n";
            tokio::io::AsyncWriteExt::write_all(&mut stream, response)
                .await
                .unwrap();
        });

        let err = send_via_ipc_steer(&sock, "x", "thr", "turn", &[])
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("no active turn"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn send_via_ipc_pause_response_roundtrips_ok_response() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("pause.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _addr) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
                .await
                .unwrap();
            let request: Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(request["kind"], "pause_response");
            assert_eq!(request["request_key"], "codex:codex:session-123:req-1");
            assert_eq!(request["decision"], "answer");
            assert_eq!(request["answers"]["storage"], json!(["SQLite"]));
            assert_eq!(request["content"]["notes"], "small app");
            assert_eq!(request["message"], "Use SQLite.");
            let response = b"{\"ok\": true, \"status\": \"resolved\", \"request_key\": \"codex:codex:session-123:req-1\"}\n";
            tokio::io::AsyncWriteExt::write_all(&mut stream, response)
                .await
                .unwrap();
        });

        let response = send_via_ipc_pause_response(
            &sock,
            &BridgePauseResponseConfig {
                session_id: "session-123".to_string(),
                state_root: None,
                request_key: "codex:codex:session-123:req-1".to_string(),
                decision: "answer".to_string(),
                answers: Some(json!({"storage": ["SQLite"]})),
                content: Some(json!({"notes": "small app"})),
                message: Some("Use SQLite.".to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(response["status"], "resolved");
        server.await.unwrap();
    }

    #[test]
    fn request_user_input_response_accepts_scalar_and_array_answers() {
        let params = json!({
            "questions": [
                {"id": "color", "question": "Color?"},
                {"id": "storage", "question": "Storage?"},
            ]
        });
        let answers = build_request_user_input_answers_from_response(
            &params,
            Some(&json!({
                "color": "red",
                "storage": ["SQLite"],
            })),
        );

        assert_eq!(answers["color"]["answers"], json!(["red"]));
        assert_eq!(answers["storage"]["answers"], json!(["SQLite"]));
    }

    #[tokio::test]
    async fn send_via_ipc_pause_response_surfaces_daemon_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("pause-err.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        tokio::spawn(async move {
            let (mut stream, _addr) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
                .await
                .unwrap();
            let response = b"{\"ok\": false, \"error\": \"no pending pause request\"}\n";
            tokio::io::AsyncWriteExt::write_all(&mut stream, response)
                .await
                .unwrap();
        });

        let err = send_via_ipc_pause_response(
            &sock,
            &BridgePauseResponseConfig {
                session_id: "session-123".to_string(),
                state_root: None,
                request_key: "codex:codex:session-123:req-missing".to_string(),
                decision: "answer".to_string(),
                answers: None,
                content: None,
                message: None,
            },
        )
        .await
        .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("no pending pause request"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn classify_steer_error_does_not_flag_generic_protocol_errors() {
        for sample in [
            "turn/steer failed: connection reset",
            "turn/steer failed: protocol parse error",
            "turn/steer failed: thread not found",
            "turn/steer failed: unauthorized",
            // Bare `expected` should no longer be enough to trip the
            // classifier — a real protocol-shape bug would otherwise
            // silently convert to a user-actionable turn-ended prompt.
            "turn/steer failed: expected turn/steer response to include result",
        ] {
            assert!(
                !classify_steer_error_as_turn_ended(sample),
                "expected {sample:?} NOT to be mis-classified as turn_ended",
            );
        }
    }

    fn golden_channel_client() -> (
        RpcClient,
        mpsc::UnboundedSender<StreamEvent>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let client = RpcClient {
            child: None,
            child_pid: None,
            child_pgid: None,
            child_ws_url: None,
            outbound: RpcOutbound::WebSocket(outbound_tx),
            events_rx,
            ids: RequestIds::starting_at(1),
            ws_url: "ws://example.test".to_string(),
            ws_auth_token: None,
            token_files: Vec::new(),
        };
        (client, events_tx, outbound_rx)
    }

    fn golden_drain(outbound_rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        let mut lines = Vec::new();
        while let Ok(line) = outbound_rx.try_recv() {
            lines.push(Value::String(crate::codex_rpc_golden::normalize_text(
                &line,
                &[],
            )));
        }
        lines
    }

    fn golden_server_requests() -> Vec<Value> {
        let params = json!({
            "threadId": "thr_golden",
            "questions": [
                {"id": "color", "options": [{"label": "blue"}, {"label": "red"}]},
                {"id": "free"}
            ],
            "permissions": {"network": {"hosts": ["example.com"]}}
        });
        [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
            "item/permissions/requestApproval",
            "item/tool/requestUserInput",
            "mcpServer/elicitation/request",
            "applyPatchApproval",
            "execCommandApproval",
        ]
        .iter()
        .enumerate()
        .map(|(index, method)| {
            json!({"id": format!("srv-{index}"), "method": method, "params": params})
        })
        .collect()
    }

    #[tokio::test]
    async fn codex_rpc_golden_bridge_requests() {
        use crate::codex_rpc_golden::{assert_golden, outcome};
        let mut steps = Vec::new();

        // initialize + initialized
        let (mut client, events_tx, mut outbound_rx) = golden_channel_client();
        events_tx
            .send(StreamEvent::Rpc(json!({"id": 1, "result": {}})))
            .unwrap();
        let result = initialize_client(&mut client).await.map(|()| Value::Null);
        steps.push(json!({"step": "initialize", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        // success with stderr, a notification and another id interleaved
        for event in [
            StreamEvent::Stderr("noise on stderr".to_string()),
            StreamEvent::Rpc(json!({"method": "thread/status/changed", "params": {}})),
            StreamEvent::Rpc(json!({"id": 77, "result": {"other": true}})),
            StreamEvent::Rpc(json!({"id": "text-id", "result": {}})),
            StreamEvent::Rpc(json!({"id": 2, "result": {"thread": {"id": "thr_golden"}}})),
        ] {
            events_tx.send(event).unwrap();
        }
        let result = send_request(
            &mut client,
            "thread/read",
            json!({"threadId": "thr_golden"}),
        )
        .await;
        steps.push(json!({"step": "send_request ok", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        events_tx
            .send(StreamEvent::Rpc(
                json!({"id": 3, "error": {"code": -32000, "message": "boom"}}),
            ))
            .unwrap();
        let result = send_request(&mut client, "thread/list", json!({})).await;
        steps.push(json!({"step": "send_request error", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        events_tx.send(StreamEvent::Rpc(json!({"id": 4}))).unwrap();
        let result = send_request(&mut client, "thread/list", json!({})).await;
        steps.push(json!({"step": "send_request missing result", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        events_tx
            .send(StreamEvent::Rpc(
                json!({"id": "srv-x", "method": "item/tool/requestUserInput", "params": {}}),
            ))
            .unwrap();
        let result = send_request(&mut client, "turn/start", json!({})).await;
        steps.push(json!({"step": "send_request server request", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        events_tx
            .send(StreamEvent::StdoutParseError("bad json".to_string()))
            .unwrap();
        let result = send_request(&mut client, "turn/start", json!({})).await;
        steps.push(json!({"step": "send_request parse error", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        events_tx
            .send(StreamEvent::TransportClosed("gone".to_string()))
            .unwrap();
        let result = send_request(&mut client, "turn/start", json!({})).await;
        steps.push(json!({"step": "send_request transport closed", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        let result = send_notification(&mut client, "custom/notify", json!({"a": 1}))
            .await
            .map(|()| Value::Null);
        steps.push(json!({"step": "send_notification", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        drop(events_tx);
        let result = send_request(&mut client, "turn/start", json!({})).await;
        steps.push(json!({"step": "send_request events closed", "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

        // send_request_with_runtime answers every server request immediately
        for auto_approve in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (mut client, events_tx, mut outbound_rx) = golden_channel_client();
            let mut context = make_test_context(&temp);
            context.state.thread_id = Some("thr_golden".to_string());
            context.runtime.thread_id = Some("thr_golden".to_string());
            let mut config = make_test_run_config(&temp);
            config.auto_approve = auto_approve;
            for request in golden_server_requests() {
                events_tx.send(StreamEvent::Rpc(request)).unwrap();
            }
            events_tx
                .send(StreamEvent::Rpc(json!({"id": 9, "result": {}})))
                .unwrap();
            events_tx
                .send(StreamEvent::Rpc(json!({"id": 1, "result": {"turn": {"id": "turn-golden", "status": "inProgress"}}})))
                .unwrap();
            let result = send_request_with_runtime(
                &mut client,
                "turn/start",
                json!({"threadId": "thr_golden", "input": []}),
                &config,
                &mut context,
            )
            .await;
            steps.push(json!({"step": format!("with_runtime auto_approve={auto_approve}"), "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

            events_tx
                .send(StreamEvent::Rpc(
                    json!({"id": "srv-bad", "method": "bogus/request", "params": {}}),
                ))
                .unwrap();
            let result = send_request_with_runtime(
                &mut client,
                "turn/start",
                json!({}),
                &config,
                &mut context,
            )
            .await;
            steps.push(json!({"step": format!("with_runtime unsupported auto_approve={auto_approve}"), "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));

            events_tx
                .send(StreamEvent::Rpc(
                    json!({"id": 3, "error": {"code": 1, "message": "nope"}}),
                ))
                .unwrap();
            let result = send_request_with_runtime(
                &mut client,
                "turn/steer",
                json!({}),
                &config,
                &mut context,
            )
            .await;
            steps.push(json!({"step": format!("with_runtime error auto_approve={auto_approve}"), "outcome": outcome(&result, &[]), "wire": golden_drain(&mut outbound_rx)}));
        }

        assert_golden("bridge_requests", &Value::Array(steps));
    }

    #[tokio::test]
    async fn codex_rpc_golden_bridge_websocket_pump() {
        use crate::codex_rpc_golden::assert_golden;
        use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

        let mut cases = Vec::new();
        for ending in ["close_frame", "drop"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let first = websocket.next().await.unwrap().unwrap();
                websocket
                    .send(Message::Text(r#"{"method":"hello","params":{}}"#.into()))
                    .await
                    .unwrap();
                websocket
                    .send(Message::Text("not json".into()))
                    .await
                    .unwrap();
                websocket
                    .send(Message::Binary(vec![1, 2, 3].into()))
                    .await
                    .unwrap();
                if ending == "close_frame" {
                    websocket
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Normal,
                            reason: "bye".into(),
                        })))
                        .await
                        .unwrap();
                }
                drop(websocket);
                first.into_text().unwrap().to_string()
            });
            let mut client = connect_remote_client(&format!("ws://127.0.0.1:{port}"), "tok")
                .await
                .unwrap();
            send_notification(&mut client, "client/hello", json!({"x": 1}))
                .await
                .unwrap();
            let mut events = Vec::new();
            loop {
                let event = tokio::time::timeout(Duration::from_secs(5), recv_event(&mut client))
                    .await
                    .unwrap()
                    .unwrap();
                let done = matches!(event, StreamEvent::TransportClosed(_));
                events.push(Value::String(format!("{event:?}")));
                if done {
                    break;
                }
            }
            let received = server.await.unwrap();
            cases.push(json!({"ending": ending, "server_received": received, "events": events}));
        }
        assert_golden("bridge_websocket_pump", &Value::Array(cases));
    }

    #[tokio::test]
    async fn process_notification_records_failed_turn_error_message_in_bridge_state() {
        let temp = tempfile::tempdir().unwrap();
        let config = make_test_run_config(&temp);
        let mut context = make_test_context(&temp);
        context.state.thread_id = Some("thr-main".to_string());
        context.state.active_turn_id = Some("turn-1".to_string());

        let followup = process_notification(
            &json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thr-main",
                    "turn": {
                        "id": "turn-1",
                        "status": "failed",
                        "error": {
                            "message": "Quota exceeded. Check your plan and billing details."
                        }
                    }
                }
            }),
            &config,
            &mut context,
        )
        .await
        .unwrap();

        assert_eq!(followup, None);
        assert_eq!(context.state.active_turn_id, None);
        assert_eq!(context.state.last_turn_status.as_deref(), Some("failed"));
        assert_eq!(
            context.state.last_error.as_deref(),
            Some("Quota exceeded. Check your plan and billing details.")
        );
        let persisted: Value =
            serde_json::from_str(&fs::read_to_string(&context.state_file).unwrap()).unwrap();
        assert_eq!(
            persisted["last_error"].as_str(),
            Some("Quota exceeded. Check your plan and billing details.")
        );
    }
}
