//! Longhouse owns the lifetime of a Console turn. Elapsed time alone never
//! ends active work, including after monitor recovery. Adapters may bound
//! individual protocol exchanges (startup, acknowledgement, shutdown) and
//! report provider evidence. A turn ends on settlement, cancellation or
//! failure. A parked invocation can outlive that turn to collect background work.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type InputFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

pub const USER_STOP_INPUT_GRACE: Duration = Duration::from_secs(2);

/// How long a self-starting provider must stay quiet, with no pending work and
/// no turn, before Longhouse ends its process. A provider such as Claude starts
/// a follow-up run by itself the moment it finishes one when a background
/// result is waiting (measured at 45 ms); ending the process at the idle signal
/// killed that run. The fence only delays the process exit: the turn already
/// settled at the idle signal. (2026-12-05: two subagent reports finished
/// while Claude was still writing a reply; at the reply's `result` nothing was
/// running, the process group was killed, and the follow-up run that would
/// have read them died in flight.)
pub fn drain_fence() -> Duration {
    if cfg!(test) {
        Duration::from_millis(300)
    } else {
        Duration::from_secs(2)
    }
}

/// A leak guard, not a work cap: a provider that says it is busy holds its
/// process, but one that has said nothing at all for this long, with no turn
/// and no pending work, is in a contradictory state no user can reach (Stop is
/// offered only for pending work), so its process ends.
pub fn busy_silence_limit() -> Duration {
    if cfg!(test) {
        Duration::from_millis(1500)
    } else {
        Duration::from_secs(10 * 60)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvocationCloseReason {
    UserStop,
    MachineAgentRestart,
}

impl InvocationCloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserStop => "user_stop",
            Self::MachineAgentRestart => "machine_agent_restart",
        }
    }
}

/// What a close proved about the invocation's processes.
///
/// Closing provider input closes the invocation; whether its process group is
/// gone is a separate fact, and the user is told when it is not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvocationCleanup {
    /// No process of the invocation's group is left.
    Complete,
    /// The group was proven ours and killed, but a process outlived SIGKILL.
    Survivors,
    /// The group could not be proven ours or gone (a live group that is not
    /// provably ours, or no recorded group); nothing was signalled.
    Unverified,
}

impl InvocationCleanup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Survivors => "survivors",
            Self::Unverified => "unverified",
        }
    }
}

/// The cleanup a restart-recovery close can prove when it publishes: complete
/// only when a recorded process group has no running member (unreaped zombies
/// have stopped). With no recorded group, or one still running, nothing proves
/// the processes are gone.
pub fn recovered_invocation_cleanup(claim: &crate::turn_claims::TurnClaim) -> InvocationCleanup {
    match claim.process_group_id {
        Some(pgid) if pgid > 0 && !crate::process_group::group_has_running_member(pgid) => {
            InvocationCleanup::Complete
        }
        _ => InvocationCleanup::Unverified,
    }
}

pub trait ConsoleInput: Send + Sync {
    fn send_input<'a>(&'a self, text: &'a str, images: &'a [PathBuf]) -> InputFuture<'a>;
    /// A user turn's input. A provider that lets the sender choose its row's
    /// id writes it with [`crate::input_identity::input_event_id`] for this
    /// client request, so the Runtime Host links the send by identity; the
    /// others send it as [`ConsoleInput::send_input`] does.
    fn send_turn_input<'a>(
        &'a self,
        text: &'a str,
        images: &'a [PathBuf],
        client_request_id: Option<&'a str>,
    ) -> InputFuture<'a> {
        let _ = client_request_id;
        self.send_input(text, images)
    }
    fn close_input(&self) -> InputFuture<'_>;
    /// The provider echoes each input it consumes (Claude
    /// `--replay-user-messages`), so a turn can wait for that echo.
    fn echoes_consumed_input(&self) -> bool {
        false
    }
}

/// How a provider starts runs by itself, which decides when its process may
/// end. A provider that never does (Pi) closes as soon as it is idle
/// with nothing pending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelfStart {
    /// It may start a run right after its idle signal: Claude reads a
    /// notification that queued during a reply in a follow-up run it starts
    /// the moment the reply's `result` is out. Every idle drains.
    AfterIdle,
    /// Its idle signal already waits for queued results (OMP withholds
    /// `agent_end` while async results are owed), so an idle with nothing
    /// pending closes at once; it starts a run only when pending work finishes
    /// while parked, so only that drains.
    ForPendingWork,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvocationState {
    Responding,
    Parked,
    Closed,
}

impl InvocationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responding => "responding",
            Self::Parked => "parked",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnOrigin {
    User,
    Wake,
}

impl TurnOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Wake => "wake",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TurnBinding {
    pub run_id: String,
    pub turn_id: Option<String>,
    pub client_request_id: Option<String>,
    pub origin: TurnOrigin,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PendingItem {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_progress: Option<Value>,
    /// When the provider says the work started (ISO 8601). Without it the
    /// server can only time the work from when Longhouse first saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

impl PendingItem {
    fn value(&self) -> Value {
        let mut value = serde_json::json!({
            "id": self.id,
            "kind": self.kind,
            "status": self.status,
        });
        if let Some(description) = &self.description {
            value["description"] = Value::String(description.clone());
        }
        if let Some(parent_tool_call_id) = &self.parent_tool_call_id {
            value["parent_tool_call_id"] = Value::String(parent_tool_call_id.clone());
        }
        if let Some(agent_type) = &self.agent_type {
            value["agent_type"] = Value::String(agent_type.clone());
        }
        if let Some(parent_agent_id) = &self.parent_agent_id {
            value["parent_agent_id"] = Value::String(parent_agent_id.clone());
        }
        if let Some(spawn_depth) = self.spawn_depth {
            value["spawn_depth"] = Value::from(spawn_depth);
        }
        if let Some(native_progress) = &self.native_progress {
            value["native_progress"] = native_progress.clone();
        }
        if let Some(started_at) = &self.started_at {
            value["started_at"] = Value::String(started_at.clone());
        }
        value
    }

    pub fn merge_from(&mut self, previous: &PendingItem) {
        if self.kind == "other" && previous.kind != "other" {
            self.kind = previous.kind.clone();
        }
        if self.description.is_none() {
            self.description = previous.description.clone();
        }
        if self.parent_tool_call_id.is_none() {
            self.parent_tool_call_id = previous.parent_tool_call_id.clone();
        }
        if self.agent_type.is_none() {
            self.agent_type = previous.agent_type.clone();
        }
        if self.parent_agent_id.is_none() {
            self.parent_agent_id = previous.parent_agent_id.clone();
        }
        if self.spawn_depth.is_none() {
            self.spawn_depth = previous.spawn_depth;
        }
        if self.native_progress.is_none() {
            self.native_progress = previous.native_progress.clone();
        }
        if self.started_at.is_none() {
            self.started_at = previous.started_at.clone();
        }
    }
}

#[derive(Clone, Debug)]
pub struct BufferedEvent {
    pub sequence: u64,
    pub value: Value,
}

#[derive(Clone, Debug)]
pub struct WakeRequest {
    pub invocation_id: String,
    pub wake_id: String,
    pub provider_thread_id: String,
    pub trigger: Value,
}

#[derive(Clone, Debug)]
pub struct IdleSignal {
    pub terminal_state: String,
    pub exit_code: Option<i32>,
    pub stderr: Option<String>,
    pub terminal_reason: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct IdleOutcome {
    pub binding: TurnBinding,
    pub signal: IdleSignal,
    pub invocation_state: InvocationState,
    pub pending_count: usize,
    pub has_active_turn: bool,
}

/// A user turn found the invocation no longer parked when it went to write
/// (the provider started a run, or a close won). Nothing was written; the
/// caller dispatches again.
#[derive(Debug)]
pub struct InvocationNotParked;

impl std::fmt::Display for InvocationNotParked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Console invocation is not parked")
    }
}

impl std::error::Error for InvocationNotParked {}

#[derive(Debug)]
pub struct WakeTargetGone;

impl std::fmt::Display for WakeTargetGone {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("wake target is gone or wake_id is unknown")
    }
}

impl std::error::Error for WakeTargetGone {}
#[derive(Clone)]
struct RetainedWake {
    invocation: Arc<ConsoleInvocation>,
    wake_id: String,
    buffered_events: Vec<BufferedEvent>,
    signal: IdleSignal,
    expires_at: Instant,
}

pub(crate) const RETAINED_WAKE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug)]
pub struct WakeBinding {
    pub buffered_events: Vec<BufferedEvent>,
    pub deferred_idle: Option<IdleOutcome>,
}
struct State {
    phase: InvocationState,
    current_turn: Option<TurnBinding>,
    latest_turn: TurnBinding,
    queued_turn: Option<TurnBinding>,
    pending: BTreeMap<String, PendingItem>,
    recent_items: Vec<PendingItem>,
    wake_seq: u64,
    pending_wake_id: Option<String>,
    buffered_events: Vec<BufferedEvent>,
    deferred_idle: Option<IdleSignal>,
    input_pending: bool,
    /// A user input was written to a provider that echoes each input it
    /// consumes (Claude `--replay-user-messages`), and the echo has not come
    /// back yet. Until it does, an idle signal ends work the provider started
    /// on its own (a resume-time orphan notice, a wake), not this user turn.
    /// (2026-10-07: Claude's resume-time orphan notice emitted a `result`
    /// before it read the queued message; ending the turn on it lost two
    /// messages. A process that exits before the echo fails the turn.)
    awaiting_input_ack: bool,
    closing: bool,
    /// Whether and how the provider starts runs by itself (a background
    /// result, a monitor event, a timer). Where it can, the invocation drains
    /// and closes only after [`drain_fence`] of quiet.
    self_start: Option<SelfStart>,
    /// When the current quiet stretch began, for a parked invocation with no
    /// pending work. Any provider event restarts it.
    quiet_since: Option<Instant>,
    /// The provider's own report of whether it is busy, for providers that
    /// emit one (Claude `session_state_changed`). `None` until the first
    /// report; a provider that never reports is judged by its idle signal.
    provider_busy: Option<bool>,
    /// A user turn chose this parked invocation and is about to write into it;
    /// a drain close must not end the process under it.
    input_reserved: bool,
}

pub struct ConsoleInvocation {
    pub provider: String,
    pub provider_thread_id: String,
    pub launch_id: String,
    process: Mutex<(u32, i32)>,
    input: Mutex<Arc<dyn ConsoleInput>>,
    state: Mutex<State>,
    stopped: AtomicBool,
    stopped_notify: tokio::sync::Notify,
    /// The conversation lock the launch took, released when the invocation is
    /// marked stopped and before anyone waiting on that wakes. A caller that
    /// saw the invocation stop can then take the conversation at once.
    conversation_lock: Mutex<Option<crate::conversation_lock::ConversationLock>>,
}

impl ConsoleInvocation {
    pub fn new(
        provider: impl Into<String>,
        provider_thread_id: impl Into<String>,
        launch_id: impl Into<String>,
        pid: u32,
        process_group_id: i32,
        binding: TurnBinding,
        input: Arc<dyn ConsoleInput>,
    ) -> Self {
        Self {
            provider: provider.into(),
            provider_thread_id: provider_thread_id.into(),
            launch_id: launch_id.into(),
            process: Mutex::new((pid, process_group_id)),
            input: Mutex::new(input),
            state: Mutex::new(State {
                phase: InvocationState::Responding,
                current_turn: Some(binding.clone()),
                latest_turn: binding,
                queued_turn: None,
                pending: BTreeMap::new(),
                recent_items: Vec::new(),
                wake_seq: 0,
                pending_wake_id: None,
                buffered_events: Vec::new(),
                deferred_idle: None,
                input_pending: false,
                awaiting_input_ack: false,
                closing: false,
                self_start: None,
                quiet_since: None,
                provider_busy: None,
                input_reserved: false,
            }),
            stopped: AtomicBool::new(false),
            stopped_notify: tokio::sync::Notify::new(),
            conversation_lock: Mutex::new(None),
        }
    }

    /// Hold the launch's conversation lock for as long as this invocation's
    /// provider runs. [`Self::mark_stopped`] releases it.
    pub fn hold_conversation_lock(&self, lock: crate::conversation_lock::ConversationLock) {
        *self
            .conversation_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(lock);
    }

    /// Preserve any published owner record on disk when this Machine Agent
    /// shuts down cleanly while leaving the live provider process for the next
    /// daemon to adopt.
    pub fn handoff_conversation_lock_for_restart(&self) {
        if let Some(mut lock) = self
            .conversation_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            lock.handoff_for_restart();
            drop(lock);
        }
    }
    pub fn from_claim(
        claim: &crate::turn_claims::TurnClaim,
        input: Arc<dyn ConsoleInput>,
    ) -> Result<Self> {
        let binding = TurnBinding {
            run_id: claim.run_id.clone(),
            turn_id: claim.turn_id.clone(),
            client_request_id: claim.client_request_id.clone(),
            origin: if claim.origin.as_deref() == Some("wake") {
                TurnOrigin::Wake
            } else {
                TurnOrigin::User
            },
        };
        let invocation = Self::new(
            claim.provider.clone(),
            claim
                .provider_thread_id
                .as_deref()
                .context("recovered Console claim has no provider thread id")?,
            claim
                .launch_id
                .as_deref()
                .context("recovered Console claim has no launch id")?,
            claim
                .pid
                .context("recovered Console claim has no process id")?,
            claim
                .process_group_id
                .context("recovered Console claim has no process group id")?,
            binding,
            input,
        );
        invocation.restore_after_restart(
            claim.invocation_state.as_deref() == Some("parked"),
            claim.pending_items.clone(),
        );
        Ok(invocation)
    }

    pub fn restore_after_restart(&self, parked: bool, pending_items: Vec<PendingItem>) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.phase = if parked {
            InvocationState::Parked
        } else {
            InvocationState::Responding
        };
        state.current_turn = if parked {
            None
        } else {
            Some(state.latest_turn.clone())
        };
        state.pending = pending_items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        state.recent_items = state.pending.values().cloned().collect();
        state.queued_turn = None;
        state.wake_seq = 0;
        state.pending_wake_id = None;
        state.buffered_events.clear();
        state.deferred_idle = None;
        state.input_pending = false;
        state.awaiting_input_ack = false;
        state.closing = false;
        state.provider_busy = None;
        state.input_reserved = false;
        state.quiet_since = (parked && state.pending.is_empty()).then(Instant::now);
    }

    /// Mark the provider as one that starts runs by itself (see [`SelfStart`]
    /// and [`drain_fence`]).
    pub fn set_self_starting(&self, self_start: SelfStart) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.self_start = Some(self_start);
        if state.phase == InvocationState::Parked
            && state.pending.is_empty()
            && state.quiet_since.is_none()
        {
            state.quiet_since = Some(Instant::now());
        }
    }

    /// The provider reported whether it is busy. Idle restarts the quiet
    /// fence; busy holds the invocation open until the next idle report.
    pub fn provider_reported_busy(&self, busy: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.provider_busy = Some(busy);
        if state.phase == InvocationState::Parked && state.pending.is_empty() {
            state.quiet_since = Some(Instant::now());
        }
    }

    /// Close a drained self-starting invocation once it has been quiet for
    /// [`drain_fence`]: parked, no turn, no pending work, the provider not busy
    /// by its own report. Returns true exactly once, with the invocation now
    /// Closed; the caller then ends the process.
    pub fn try_drain_close(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let quiet_for = if state.provider_busy == Some(true) {
            busy_silence_limit()
        } else {
            drain_fence()
        };
        let due = state.self_start.is_some()
            && state.phase == InvocationState::Parked
            && !state.closing
            && !state.input_reserved
            && state.current_turn.is_none()
            && state.queued_turn.is_none()
            && state.pending_wake_id.is_none()
            && state.pending.is_empty()
            && state
                .quiet_since
                .is_some_and(|since| since.elapsed() >= quiet_for);
        if due && state.provider_busy == Some(true) {
            tracing::warn!(
                launch_id = %self.launch_id,
                provider = %self.provider,
                "Console provider reported busy but stayed silent with nothing pending; ending its process"
            );
        }
        if due {
            state.phase = InvocationState::Closed;
            state.quiet_since = None;
        }
        due
    }

    /// A user turn takes this parked invocation: hold it against a drain close
    /// until [`Self::send_user_input`] binds the turn. False when it is no
    /// longer parked (a drain close won), so the caller starts a new process.
    pub fn reserve_for_user_input(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.phase != InvocationState::Parked || state.closing {
            return false;
        }
        state.input_reserved = true;
        true
    }

    /// The reserved user turn did not bind: the invocation drains again.
    pub fn release_input_reservation(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.input_reserved {
            return;
        }
        state.input_reserved = false;
        if state.phase == InvocationState::Parked && state.pending.is_empty() {
            state.quiet_since = Some(Instant::now());
        }
    }

    pub fn state(&self) -> InvocationState {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .phase
    }

    pub fn pending_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .len()
    }

    pub fn pending_items(&self) -> Vec<PendingItem> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .values()
            .cloned()
            .collect()
    }
    pub fn persist_pending_claim(&self) -> Result<()> {
        let binding = self.latest_turn();
        crate::turn_claims::default_registry()?
            .record_invocation_pending_items(&binding.run_id, self.pending_items())?;
        Ok(())
    }
    pub fn latest_turn(&self) -> TurnBinding {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .latest_turn
            .clone()
    }
    pub fn process_identity(&self) -> (u32, i32) {
        *self
            .process
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[allow(dead_code)]
    pub fn replace_process(&self, pid: u32, process_group_id: i32) {
        *self
            .process
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = (pid, process_group_id);
    }

    pub async fn send_user_input(
        &self,
        binding: TurnBinding,
        text: &str,
        images: &[PathBuf],
    ) -> Result<()> {
        self.send_user_input_with_fence(binding, text, images, || Ok(()))
            .await
    }

    /// Transition a parked invocation to `Responding`, run `before_write`
    /// (typically persisting `PromptFence::WriteIntended`) AFTER confirming
    /// `InvocationState::Parked` and BEFORE writing the first byte, then write
    /// the prompt. If `before_write` fails, rolls back to `Parked` without
    /// writing anything to the provider.
    pub async fn send_user_input_with_fence(
        &self,
        binding: TurnBinding,
        text: &str,
        images: &[PathBuf],
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let echoes = self
            .input
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .echoes_consumed_input();
        let client_request_id;
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.phase != InvocationState::Parked || state.closing {
                return Err(InvocationNotParked.into());
            }
            if binding.origin != TurnOrigin::User {
                bail!("only a user turn can write input into a parked invocation");
            }
            before_write()?;
            client_request_id = binding.client_request_id.clone();
            state.phase = InvocationState::Responding;
            state.current_turn = Some(binding.clone());
            state.latest_turn = binding;
            state.pending_wake_id = None;
            state.buffered_events.clear();
            state.deferred_idle = None;
            state.input_pending = false;
            state.awaiting_input_ack = echoes;
            state.quiet_since = None;
            state.input_reserved = false;
            discard_retained_wakes(&self.provider, &self.provider_thread_id);
        }
        self.write_turn_input(text, images, client_request_id.as_deref())
            .await
    }

    /// Roll back a `send_user_input` transition back to `Parked` when the
    /// worker loop refused the start before taking ownership of the turn.
    pub fn revert_parked_start(&self, rejected_run_id: &str, previous_latest: TurnBinding) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.phase == InvocationState::Responding
            && !state.closing
            && state
                .current_turn
                .as_ref()
                .is_some_and(|binding| binding.run_id == rejected_run_id)
        {
            state.phase = InvocationState::Parked;
            state.current_turn = None;
            state.latest_turn = previous_latest;
            state.awaiting_input_ack = false;
        }
    }
    pub async fn queue_user_input(
        &self,
        binding: TurnBinding,
        text: &str,
        images: &[PathBuf],
    ) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.phase != InvocationState::Responding
                || state.current_turn.is_none()
                || state.pending_wake_id.is_some()
                || state.queued_turn.is_some()
                || state.closing
            {
                bail!("Console invocation cannot queue another user turn");
            }
            if binding.origin != TurnOrigin::User {
                bail!("only a user turn can be queued during a response");
            }
            state.queued_turn = Some(binding.clone());
        }
        self.write_turn_input(text, images, binding.client_request_id.as_deref())
            .await
    }
    pub fn has_queued_user_turn(&self, run_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .queued_turn
            .as_ref()
            .is_some_and(|binding| binding.run_id == run_id)
    }
    pub async fn write_input(&self, text: &str, images: &[PathBuf]) -> Result<()> {
        self.write_turn_input(text, images, None).await
    }
    /// [`Self::write_input`] for the user turn of `client_request_id`.
    pub async fn write_turn_input(
        &self,
        text: &str,
        images: &[PathBuf],
        client_request_id: Option<&str>,
    ) -> Result<()> {
        let input = self
            .input
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if input.echoes_consumed_input() {
            self.expect_input_ack();
        }
        input.send_turn_input(text, images, client_request_id).await
    }

    #[cfg(test)]
    pub fn replace_input(&self, input: Arc<dyn ConsoleInput>) {
        *self.input.lock().unwrap_or_else(|error| error.into_inner()) = input;
    }
    pub fn pending_wake_id(&self) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (state.phase == InvocationState::Responding && state.current_turn.is_none())
            .then(|| state.pending_wake_id.clone())
            .flatten()
    }
    pub fn expire_pending_wake(&self, wake_id: &str, signal: IdleSignal) -> Option<IdleOutcome> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.phase != InvocationState::Responding
            || state.current_turn.is_some()
            || state.pending_wake_id.as_deref() != Some(wake_id)
        {
            return None;
        }
        state.buffered_events.clear();
        Some(complete_idle(&mut state, signal))
    }

    pub fn response_started(&self, trigger: Value) -> Option<WakeRequest> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.phase == InvocationState::Responding && state.current_turn.is_none() {
            if let Some(binding) = state.queued_turn.take() {
                state.latest_turn = binding.clone();
                state.current_turn = Some(binding);
                state.pending_wake_id = None;
                state.buffered_events.clear();
                state.deferred_idle = None;
                return None;
            }
        }
        if state.phase != InvocationState::Parked || state.closing {
            return None;
        }
        state.phase = InvocationState::Responding;
        state.current_turn = None;
        state.quiet_since = None;
        state.wake_seq += 1;
        let wake_id = format!("{}:{}", self.launch_id, state.wake_seq);
        state.pending_wake_id = Some(wake_id.clone());
        state.buffered_events.clear();
        Some(WakeRequest {
            invocation_id: self.launch_id.clone(),
            wake_id,
            provider_thread_id: self.provider_thread_id.clone(),
            trigger,
        })
    }

    pub fn bind_wake<F>(
        &self,
        invocation_id: &str,
        wake_id: &str,
        binding: TurnBinding,
        persist: F,
    ) -> Result<WakeBinding>
    where
        F: FnOnce() -> Result<()>,
    {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if invocation_id != self.launch_id
            || state.phase != InvocationState::Responding
            || state.current_turn.is_some()
            || state.pending_wake_id.as_deref() != Some(wake_id)
            || state.closing
        {
            return Err(WakeTargetGone.into());
        }
        persist()?;
        state.current_turn = Some(binding.clone());
        state.latest_turn = binding.clone();
        state.pending_wake_id = None;
        state.input_pending = binding.origin == TurnOrigin::User;
        let buffered_events = std::mem::take(&mut state.buffered_events);
        let deferred_idle = if state.input_pending {
            None
        } else {
            state
                .deferred_idle
                .take()
                .map(|signal| complete_idle(&mut state, signal))
        };
        Ok(WakeBinding {
            buffered_events,
            deferred_idle,
        })
    }
    pub fn bind_retained_wake<F>(
        &self,
        invocation_id: &str,
        wake_id: &str,
        binding: TurnBinding,
        persist: F,
    ) -> Result<WakeBinding>
    where
        F: FnOnce(InvocationState) -> Result<()>,
    {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if invocation_id != self.launch_id
            || binding.origin != TurnOrigin::Wake
            || state.current_turn.is_some()
            || state.pending_wake_id.is_some()
            || state.closing
            || !matches!(
                state.phase,
                InvocationState::Parked | InvocationState::Closed
            )
        {
            return Err(WakeTargetGone.into());
        }
        let mut retained = retained_wakes()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        prune_retained_wakes(&mut retained);
        let Some(response) = retained.get(wake_id) else {
            return Err(WakeTargetGone.into());
        };
        if response.invocation.launch_id != self.launch_id
            || response.invocation.provider != self.provider
            || response.invocation.provider_thread_id != self.provider_thread_id
        {
            return Err(WakeTargetGone.into());
        }
        persist(state.phase)?;
        let response = retained.remove(wake_id).ok_or(WakeTargetGone)?;
        state.latest_turn = binding.clone();
        state.input_pending = false;
        state.deferred_idle = None;
        state.buffered_events.clear();
        // A process that already exited stays closed: a late bind only
        // delivers the retained response, it never revives the invocation.
        let invocation_state = if state.phase == InvocationState::Closed
            || self.stopped.load(Ordering::Acquire)
            || (state.pending.is_empty() && state.self_start != Some(SelfStart::AfterIdle))
        {
            InvocationState::Closed
        } else {
            InvocationState::Parked
        };
        state.phase = invocation_state;
        if invocation_state == InvocationState::Parked && state.pending.is_empty() {
            state.quiet_since = Some(Instant::now());
        }
        Ok(WakeBinding {
            buffered_events: response.buffered_events,
            deferred_idle: Some(IdleOutcome {
                binding,
                signal: response.signal,
                invocation_state,
                pending_count: state.pending.len(),
                has_active_turn: true,
            }),
        })
    }

    pub fn finish_pending_user_input(&self) -> Option<IdleOutcome> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.input_pending {
            return None;
        }
        state.input_pending = false;
        if state.awaiting_input_ack {
            // The deferred idle closed the response the user input was bound
            // to; the provider has not consumed the input yet, so the user
            // turn keeps running until the idle signal that follows it.
            state.deferred_idle = None;
            return None;
        }
        state
            .deferred_idle
            .take()
            .map(|signal| complete_idle(&mut state, signal))
    }

    /// Call before writing a user input to a provider that echoes consumed
    /// inputs; the active turn then ends only at an idle signal after the echo.
    pub fn expect_input_ack(&self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .awaiting_input_ack = true;
    }

    /// The provider echoed the user input: it has consumed it.
    pub fn input_acknowledged(&self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .awaiting_input_ack = false;
    }

    pub fn route_stream_event(&self, sequence: u64, value: Value) -> Option<(TurnBinding, Value)> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.quiet_since.is_some() {
            state.quiet_since = Some(Instant::now());
        }
        if let Some(binding) = state.current_turn.clone() {
            Some((binding, value))
        } else if state.pending_wake_id.is_some() {
            state
                .buffered_events
                .push(BufferedEvent { sequence, value });
            None
        } else if state.queued_turn.is_some() {
            None
        } else {
            Some((state.latest_turn.clone(), value))
        }
    }

    pub fn replace_pending(
        &self,
        items: Vec<PendingItem>,
        recent_items: Vec<PendingItem>,
    ) -> (bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return (false, false);
        }
        let mut pending = BTreeMap::new();
        for mut item in items {
            if let Some(previous) = state.pending.get(&item.id) {
                item.merge_from(previous);
            }
            pending.insert(item.id.clone(), item);
        }
        let merged_recent: Vec<PendingItem> = recent_items
            .into_iter()
            .map(|mut item| {
                if let Some(previous) = state
                    .pending
                    .get(&item.id)
                    .or_else(|| state.recent_items.iter().find(|r| r.id == item.id))
                {
                    item.merge_from(previous);
                }
                item
            })
            .collect();
        let changed = pending != state.pending || merged_recent != state.recent_items;
        state.pending = pending;
        state.recent_items = merged_recent;
        let close = settle_drained_pending(&mut state);
        (changed, close)
    }
    pub fn remove_pending_item(&self, id: &str) -> (bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return (false, false);
        }
        let changed = state.pending.remove(id).is_some();
        if changed {
            state.recent_items.retain(|item| item.id != id);
        }
        let close = settle_drained_pending(&mut state);
        (changed, close)
    }
    pub fn replace_pending_placeholder(
        &self,
        placeholder_id: &str,
        updates: Vec<(PendingItem, bool)>,
    ) -> (bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return (false, false);
        }
        let mut changed = state.pending.remove(placeholder_id).is_some();
        let recent_len = state.recent_items.len();
        state.recent_items.retain(|item| item.id != placeholder_id);
        changed |= state.recent_items.len() != recent_len;
        for (item, is_pending) in updates {
            changed |= update_pending_item(&mut state, item, is_pending);
        }
        let close = settle_drained_pending(&mut state);
        (changed, close)
    }
    pub fn update_pending_item(&self, item: PendingItem, is_pending: bool) -> (bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return (false, false);
        }
        let changed = update_pending_item(&mut state, item, is_pending);
        let close = settle_drained_pending(&mut state);
        (changed, close)
    }

    pub fn retire_pending_item_if_tracked(&self, item: PendingItem) -> (bool, bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing || !state.pending.contains_key(&item.id) {
            return (false, false);
        }
        let changed = update_pending_item(&mut state, item, false);
        let close = settle_drained_pending(&mut state);
        (changed, close)
    }

    pub fn update_pending_progress(
        &self,
        id: &str,
        parent_tool_call_id: Option<String>,
        agent_type: Option<String>,
        progress: Value,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return false;
        }
        let Some(existing) = state.pending.get_mut(id) else {
            return false;
        };
        let mut changed = false;
        if existing.parent_tool_call_id.is_none() && parent_tool_call_id.is_some() {
            existing.parent_tool_call_id = parent_tool_call_id;
            changed = true;
        }
        if existing.agent_type.is_none() && agent_type.is_some() {
            existing.agent_type = agent_type;
            changed = true;
        }
        let mut merged = existing
            .native_progress
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(incoming) = progress.as_object() {
            for (k, v) in incoming {
                if !v.is_null() {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        if !merged.contains_key("status") {
            let fallback_status = if existing.status.trim().is_empty() {
                "running"
            } else {
                existing.status.as_str()
            };
            merged.insert(
                "status".to_string(),
                Value::String(fallback_status.to_string()),
            );
        }
        let next = Value::Object(merged);
        if existing.native_progress.as_ref() != Some(&next) {
            existing.native_progress = Some(next);
            changed = true;
        }
        changed
    }

    pub fn delegation_snapshot(&self) -> Option<(TurnBinding, Value)> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let binding = state
            .current_turn
            .as_ref()
            .unwrap_or(&state.latest_turn)
            .clone();
        if state.pending_wake_id.is_some() {
            return None;
        }
        let mut kinds = serde_json::Map::new();
        for item in state.pending.values() {
            let count = kinds
                .get(&item.kind)
                .and_then(Value::as_u64)
                .unwrap_or_default()
                + 1;
            kinds.insert(item.kind.clone(), Value::from(count));
        }
        Some((
            binding,
            serde_json::json!({
                "count": state.pending.len(),
                "kinds": kinds,
                "items": state.pending.values().map(PendingItem::value).collect::<Vec<_>>(),
                "recent_items": state.recent_items.iter().map(PendingItem::value).collect::<Vec<_>>(),
                "observed_at": chrono::Utc::now().to_rfc3339(),
            }),
        ))
    }

    pub fn idle(self: &Arc<Self>, signal: IdleSignal) -> Option<IdleOutcome> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closing {
            return None;
        }
        if state.input_pending {
            state.deferred_idle = Some(signal);
            return None;
        }
        if state.awaiting_input_ack && state.current_turn.is_some() {
            // The provider went idle before consuming the user's input: this
            // signal ends work it started itself. Ending the user turn here
            // would close the invocation with the input still queued.
            return None;
        }
        if state.queued_turn.is_some() {
            if let Some(binding) = state.current_turn.take() {
                state.latest_turn = binding.clone();
                state.phase = InvocationState::Responding;
                state.pending_wake_id = None;
                state.buffered_events.clear();
                state.deferred_idle = None;
                return Some(IdleOutcome {
                    binding,
                    signal,
                    invocation_state: InvocationState::Responding,
                    pending_count: state.pending.len(),
                    has_active_turn: true,
                });
            }
        }
        let retained = if state.current_turn.is_none() {
            state.pending_wake_id.take().map(|wake_id| RetainedWake {
                invocation: self.clone(),
                wake_id,
                buffered_events: std::mem::take(&mut state.buffered_events),
                signal: signal.clone(),
                expires_at: Instant::now() + RETAINED_WAKE_TTL,
            })
        } else {
            None
        };
        let outcome = complete_idle(&mut state, signal);
        if let Some(response) = retained {
            retain_unbound_wake(response);
        }
        Some(outcome)
    }

    fn begin_user_close(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.phase != InvocationState::Parked
            || state.current_turn.is_some()
            || state.queued_turn.is_some()
            || state.closing
        {
            return false;
        }
        state.closing = true;
        true
    }

    fn cancel_user_close(&self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .closing = false;
    }

    fn finish_user_close(&self) -> InvocationCloseOutcome {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.phase = InvocationState::Closed;
        state.closing = false;
        state.pending_wake_id = None;
        state.buffered_events.clear();
        state.deferred_idle = None;
        state.input_pending = false;
        state.awaiting_input_ack = false;
        state.recent_items.clear();
        let outcome = InvocationCloseOutcome {
            invocation_id: self.launch_id.clone(),
            stopped: std::mem::take(&mut state.pending).into_values().collect(),
            cleanup: InvocationCleanup::Complete,
            error_note: None,
        };
        discard_retained_wakes(&self.provider, &self.provider_thread_id);
        outcome
    }

    pub async fn close_input(&self) -> Result<()> {
        let input = self
            .input
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        input.close_input().await
    }

    pub fn take_active_turn(&self) -> Option<TurnBinding> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.phase = InvocationState::Closed;
        state.pending_wake_id = None;
        state.buffered_events.clear();
        state.deferred_idle = None;
        state.input_pending = false;
        state.awaiting_input_ack = false;
        state.current_turn.take()
    }
    pub fn take_queued_turn(&self) -> Option<TurnBinding> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .queued_turn
            .take()
    }

    pub fn process_exited(&self) {
        self.take_active_turn();
        self.mark_stopped();
    }

    pub fn mark_stopped(&self) {
        drop(
            self.conversation_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
        );
        self.stopped.store(true, Ordering::Release);
        self.stopped_notify.notify_waiters();
    }

    pub async fn wait_stopped(&self) {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            let notified = self.stopped_notify.notified();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}
fn update_pending_item(state: &mut State, mut item: PendingItem, is_pending: bool) -> bool {
    if is_pending {
        state.recent_items.retain(|recent| recent.id != item.id);
        if let Some(previous) = state.pending.get(&item.id) {
            item.merge_from(previous);
        }
        let id = item.id.clone();
        state
            .pending
            .insert(id, item.clone())
            .is_none_or(|previous| previous != item)
    } else {
        let removed = state.pending.remove(&item.id);
        let was_pending = removed.is_some();
        if let Some(previous) = removed.as_ref() {
            item.merge_from(previous);
        }
        let previous = state
            .recent_items
            .iter()
            .find(|recent| recent.id == item.id);
        let changed = was_pending || previous != Some(&item);
        state.recent_items.retain(|recent| recent.id != item.id);
        state.recent_items.push(item);
        if state.recent_items.len() > 32 {
            state.recent_items.remove(0);
        }
        changed
    }
}

/// Pending work changed while the invocation is parked. A provider that never
/// starts runs by itself has nothing left to do once its work drains, so it
/// closes now; a self-starting one is about to respond to what finished, so it
/// only starts its quiet fence (see [`drain_fence`]).
fn settle_drained_pending(state: &mut State) -> bool {
    if state.phase != InvocationState::Parked {
        return false;
    }
    if !state.pending.is_empty() {
        state.quiet_since = None;
        return false;
    }
    if state.self_start.is_some() {
        if state.quiet_since.is_none() {
            state.quiet_since = Some(Instant::now());
        }
        return false;
    }
    state.phase = InvocationState::Closed;
    true
}

fn complete_idle(state: &mut State, signal: IdleSignal) -> IdleOutcome {
    let active_turn = state.current_turn.take();
    let has_active_turn = active_turn.is_some();
    let binding = active_turn.unwrap_or_else(|| state.latest_turn.clone());
    state.latest_turn = binding.clone();
    state.pending_wake_id = None;
    state.input_pending = false;
    state.awaiting_input_ack = false;
    state.deferred_idle = None;
    let invocation_state =
        if state.pending.is_empty() && state.self_start != Some(SelfStart::AfterIdle) {
            InvocationState::Closed
        } else {
            InvocationState::Parked
        };
    state.phase = invocation_state;
    state.quiet_since = (invocation_state == InvocationState::Parked && state.pending.is_empty())
        .then(Instant::now);
    IdleOutcome {
        binding,
        signal,
        invocation_state,
        pending_count: state.pending.len(),
        has_active_turn,
    }
}
type InvocationKey = (String, String);
static INVOCATIONS: LazyLock<Mutex<HashMap<InvocationKey, Arc<ConsoleInvocation>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn invocations() -> &'static Mutex<HashMap<InvocationKey, Arc<ConsoleInvocation>>> {
    &INVOCATIONS
}

pub fn register(invocation: Arc<ConsoleInvocation>) -> Result<()> {
    let key = (
        invocation.provider.clone(),
        invocation.provider_thread_id.clone(),
    );
    let mut registered = invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if registered.contains_key(&key) {
        bail!("a Console invocation already owns this provider thread");
    }
    registered.insert(key, invocation);
    Ok(())
}

pub fn lookup(provider: &str, provider_thread_id: &str) -> Option<Arc<ConsoleInvocation>> {
    invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(provider.to_string(), provider_thread_id.to_string()))
        .cloned()
}

/// Whether the Console turn that took a conversation lock (run `run_id` of
/// launch `launch_id`) has begun to end, for
/// [`crate::conversation_lock::ConversationLock::ending_when`]: its claim is
/// terminal and no live invocation of that launch remains (none was ever
/// registered, it was unregistered, or it is closed). A parked or responding
/// invocation is not ending, so a start that meets its lock fails at once.
pub fn conversation_lock_ending_probe(
    run_id: String,
    launch_id: String,
) -> impl Fn() -> bool + Send + Sync + 'static {
    move || {
        // A run whose Stop was requested is ending too: a start stopped before
        // its invocation exists still holds the lock until its terminal is
        // posted, and a turn sent meanwhile waits for that release.
        let ending = crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&run_id))
            .is_ok_and(|claim| claim.state == "terminal" || claim.cancel_requested_at.is_some());
        ending
            && lookup_launch(&launch_id)
                .is_none_or(|invocation| invocation.state() == InvocationState::Closed)
    }
}

pub fn lookup_launch(launch_id: &str) -> Option<Arc<ConsoleInvocation>> {
    invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .find(|invocation| invocation.launch_id == launch_id)
        .cloned()
}

/// Process IDs of all Console processes owned by this Machine Agent across
/// both persistent [`ConsoleInvocation`]s (including closing ones whose
/// process group has not yet been verified gone) and active published
/// [`crate::conversation_lock::ConversationLock`]s (including one-shot
/// adapters), used to keep unmanaged-terminal scanners from claiming them.
pub fn live_process_ids() -> HashSet<u32> {
    let mut pids = crate::conversation_lock::published_live_process_ids();
    pids.extend(
        invocations()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .map(|invocation| invocation.process_identity().0),
    );
    pids
}

/// Whether `pid` belongs to a Console process owned by this Machine Agent for
/// `provider` (via either a published [`crate::conversation_lock::ConversationLock`]
/// or a registered [`ConsoleInvocation`]).
pub fn owns_pid(provider: &str, pid: u32) -> bool {
    if crate::conversation_lock::published_owns_pid(provider, pid) {
        return true;
    }
    invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .any(|invocation| invocation.provider == provider && invocation.process_identity().0 == pid)
}

/// Prepare every live Console conversation lock in this process for a graceful
/// daemon restart so published owner records survive until the next daemon
/// adopts them.
pub fn handoff_locks_for_daemon_restart() {
    crate::conversation_lock::handoff_all_published_for_daemon_restart();
    let live: Vec<Arc<ConsoleInvocation>> = invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .filter(|invocation| invocation.state() != InvocationState::Closed)
        .cloned()
        .collect();
    for invocation in live {
        invocation.handoff_conversation_lock_for_restart();
    }
}

/// Enter graceful daemon shutdown mode: preserve every currently published
/// Console owner record AND any owner published concurrently before the daemon
/// process exits.
pub fn begin_daemon_restart_handoff() {
    crate::conversation_lock::begin_daemon_restart_handoff();
    handoff_locks_for_daemon_restart();
}

fn publish_recovered_owner_if_alive(
    conversation_lock: &mut crate::conversation_lock::ConversationLock,
    claim: &crate::turn_claims::TurnClaim,
    pid: u32,
    inventory: Option<&HashMap<u32, crate::process_identity::ProcessFact>>,
    channel: Option<Value>,
) {
    // `claim_liveness` can report `Live` when a recorded child is still
    // running after the main provider process exited; only publish an owner
    // record when the main PID itself is live with its recorded start time.
    let main_pid_alive = inventory
        .and_then(|facts| facts.get(&pid))
        .is_some_and(|fact| {
            claim
                .process_start_time
                .as_deref()
                .is_none_or(|expected| fact.lstart == expected)
        });
    if !main_pid_alive {
        return;
    }
    let publish_result = match channel {
        Some(ch) => conversation_lock.publish_channel(&claim.run_id, pid, ch),
        None => conversation_lock.publish_owner(&claim.run_id, pid),
    };
    if let Err(error) = publish_result {
        tracing::warn!(
            %error,
            provider = %claim.provider,
            run_id = %claim.run_id,
            "Cannot re-publish Console owner record during recovery"
        );
    }
}

/// Re-acquire the shared [`crate::conversation_lock::ConversationLock`],
/// refresh its owner record (when the main provider PID is live), install its
/// ending probe, and clear any stale unmanaged-terminal binding for a
/// recovered Console turn.
#[allow(clippy::too_many_arguments)]
pub fn adopt_recovered_owner(
    provider: &str,
    claim: &crate::turn_claims::TurnClaim,
    provider_thread_id: Option<&str>,
    pid: u32,
    inventory: Option<&HashMap<u32, crate::process_identity::ProcessFact>>,
    local_db_path: Option<&Path>,
    channel: Option<Value>,
    launch_id_for_ending_probe: &str,
) -> Result<crate::conversation_lock::ConversationLock> {
    let home = crate::config::get_longhouse_home()?;
    let mut conversation_lock = crate::conversation_lock::ConversationLock::adopt_recovered(
        &home,
        provider,
        &claim.session_id,
        provider_thread_id,
        pid,
    )?;
    conversation_lock.ending_when(conversation_lock_ending_probe(
        claim.run_id.clone(),
        launch_id_for_ending_probe.to_string(),
    ));
    publish_recovered_owner_if_alive(&mut conversation_lock, claim, pid, inventory, channel);
    clear_stale_unmanaged_binding(local_db_path, provider, pid);
    Ok(conversation_lock)
}

/// Re-acquire the shared [`crate::conversation_lock::ConversationLock`],
/// register `invocation`, refresh its owner record (when the main PID is live),
/// hand the lock to `invocation`, and clear any stale unmanaged binding.
///
/// Acquires the lock before registering `invocation` and publishes the owner
/// record only after registration succeeds, so a failed registration never
/// unlinks a live owner file on disk.
#[allow(clippy::too_many_arguments)]
pub fn adopt_recovered_invocation(
    provider: &str,
    claim: &crate::turn_claims::TurnClaim,
    provider_thread_id: Option<&str>,
    invocation: &Arc<ConsoleInvocation>,
    inventory: Option<&HashMap<u32, crate::process_identity::ProcessFact>>,
    local_db_path: Option<&Path>,
    channel: Option<Value>,
) -> Result<()> {
    let (pid, _) = invocation.process_identity();
    let home = crate::config::get_longhouse_home()?;
    let mut conversation_lock = crate::conversation_lock::ConversationLock::adopt_recovered(
        &home,
        provider,
        &claim.session_id,
        provider_thread_id,
        pid,
    )?;
    conversation_lock.ending_when(conversation_lock_ending_probe(
        claim.run_id.clone(),
        invocation.launch_id.clone(),
    ));
    register(invocation.clone())?;
    publish_recovered_owner_if_alive(&mut conversation_lock, claim, pid, inventory, channel);
    invocation.hold_conversation_lock(conversation_lock);
    clear_stale_unmanaged_binding(local_db_path, provider, pid);
    Ok(())
}

/// Remove any stale unmanaged-terminal binding recorded for a PID this Machine
/// Agent owns as a Console invocation.
pub fn clear_stale_unmanaged_binding(local_db_path: Option<&Path>, provider: &str, pid: u32) {
    let Some(db_path) = local_db_path.filter(|path| path.is_file()) else {
        return;
    };
    let conn = match crate::state::db::open_existing_connection(db_path) {
        Ok(conn) => conn,
        Err(error) => {
            tracing::warn!(%error, provider, pid, "Failed to open local DB to clear stale unmanaged binding");
            return;
        }
    };
    if let Err(error) =
        crate::state::unmanaged_process_binding::UnmanagedProcessBindingStore::new(&conn)
            .delete_for_pid(provider, pid)
    {
        tracing::warn!(%error, provider, pid, "Failed to clear stale unmanaged binding for Console PID");
    }
}

pub fn unregister(launch_id: &str) {
    let mut registered = invocations()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registered.retain(|_, invocation| invocation.launch_id != launch_id);
    #[cfg(test)]
    let _ = TEST_MONITORS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(launch_id);
}

#[cfg(test)]
static TEST_MONITORS: LazyLock<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) fn track_test_monitor(launch_id: String, monitor: tokio::task::JoinHandle<()>) {
    TEST_MONITORS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(launch_id, monitor);
}

#[cfg(test)]
pub(crate) async fn stop_test_monitor(launch_id: &str) {
    let monitor = TEST_MONITORS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(launch_id);
    if let Some(monitor) = monitor {
        monitor.abort();
        let _ = monitor.await;
    }
}

#[derive(Clone, Debug)]
pub struct InvocationCloseOutcome {
    pub invocation_id: String,
    pub stopped: Vec<PendingItem>,
    pub cleanup: InvocationCleanup,
    /// Everything that went wrong, cleanup and bookkeeping alike.
    pub error_note: Option<String>,
}

pub async fn close_parked_invocation(
    invocation: &Arc<ConsoleInvocation>,
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    source: &str,
    outbox_dir: Result<PathBuf>,
) -> Result<Option<InvocationCloseOutcome>> {
    let latest_turn = invocation.latest_turn();
    if claim.launch_id.as_deref() != Some(invocation.launch_id.as_str())
        || claim.provider != invocation.provider
        || claim.provider_thread_id.as_deref() != Some(invocation.provider_thread_id.as_str())
        || claim.run_id != latest_turn.run_id
        || claim.state != "terminal"
        || claim.invocation_state.as_deref() != Some("parked")
        || !invocation.begin_user_close()
    {
        return Ok(None);
    }

    if let Err(error) = invocation.close_input().await {
        invocation.cancel_user_close();
        return Err(error).context("closing Console provider input");
    }
    tokio::time::sleep(USER_STOP_INPUT_GRACE).await;

    // Stop the group before anything is recorded or announced. Provider input
    // is already closed, so the invocation can never take another turn: it is
    // closed from here on even if a process survives SIGKILL (an
    // uninterruptible kernel wait) or the group cannot be proven ours. Either
    // way the error note says what was left, and the managed-process janitor
    // owns it.
    let (_, process_group_id) = invocation.process_identity();
    let stopped = invocation.pending_items();
    let (cleanup, mut error_note) = stop_invocation_group(claim, process_group_id).await;
    if let Some(message) = &error_note {
        tracing::error!(run_id = %claim.run_id, "{message}");
    }

    // Provider input is closed, so the invocation is closed whatever happens
    // below: every failure only adds to the note.
    match crate::turn_claims::default_registry() {
        Ok(claims) => {
            if let Err(error) =
                claims.record_invocation_pending_items(&claim.run_id, stopped.clone())
            {
                tracing::warn!(
                    %error,
                    run_id = %claim.run_id,
                    "Failed to persist stopped Console pending items"
                );
                append_close_error(
                    &mut error_note,
                    format!("failed to persist stopped Console pending items: {error}"),
                );
            }
            let outbox_dir = outbox_dir.context("resolving Console close event outbox");
            let published = publish_invocation_closed(
                &claims,
                outbox_dir
                    .as_deref()
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
                claim,
                machine_name,
                source,
                InvocationCloseReason::UserStop,
                cleanup,
                &stopped,
            );
            if let Ok(false) = published {
                append_close_error(
                    &mut error_note,
                    "Console invocation close event is retained for replay".to_string(),
                );
            }
            if let Err(error) = published {
                tracing::warn!(
                    %error,
                    run_id = %claim.run_id,
                    "Failed to publish Console invocation close"
                );
                append_close_error(
                    &mut error_note,
                    format!("failed to publish Console invocation close: {error}"),
                );
            }
            if let Err(error) =
                claims.record_invocation_state(&claim.run_id, "closed", stopped.len())
            {
                tracing::warn!(
                    %error,
                    run_id = %claim.run_id,
                    "Failed to mark Console invocation claim closed"
                );
                append_close_error(
                    &mut error_note,
                    format!("failed to mark Console invocation claim closed: {error}"),
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                %error,
                run_id = %claim.run_id,
                "Failed to open Console turn claim registry while closing invocation"
            );
            append_close_error(
                &mut error_note,
                format!("failed to open Console turn claim registry: {error}"),
            );
        }
    }

    unregister(&invocation.launch_id);

    let mut outcome = invocation.finish_user_close();
    invocation.process_exited();
    outcome.cleanup = cleanup;
    outcome.error_note = error_note;
    Ok(Some(outcome))
}

/// How long the provider's own monitor gets to finish with the group before a
/// close calls anything left a survivor.
///
/// The leader is our child, held by the monitor task, and `killpg(pgid, 0)`
/// counts it until that task reaps it. Claude and OMP monitors poll
/// `try_wait` every 100 ms; Codex tears its worker down with
/// `shutdown_owned_child` as soon as input closes, which the 2 s
/// `USER_STOP_INPUT_GRACE` already covers. One second is ten monitor polls,
/// enough to absorb a slow process-inventory scan in a monitor iteration.
const OWNER_REAP_SETTLE: Duration = Duration::from_secs(1);

/// Stop the invocation's process group if it is still provably ours, and
/// return what that proved plus a note for anything left alive.
///
/// The group is signalled only after a recorded process (pid, birth time and
/// current pgid) shows it is still ours, checked immediately before signalling.
/// A pgid is never reallocated while any member lives, so a live group that
/// fails that check is either ours with no recorded member left to prove it,
/// or a reused id and ours is gone. Neither is signalled.
async fn stop_invocation_group(
    claim: &crate::turn_claims::TurnClaim,
    process_group_id: i32,
) -> (InvocationCleanup, Option<String>) {
    // A group whose only members are unreaped zombies has stopped; the monitor
    // reaps the leader on its next poll.
    if !crate::process_group::running_member_off_runtime(process_group_id).await {
        return (InvocationCleanup::Complete, None);
    }
    let verified = claim.process_group_id == Some(process_group_id)
        && claim.process_group_is_from_this_boot()
        && crate::process_identity::try_collect_process_facts_by_pid()
            .is_some_and(|inventory| claim.has_live_group_identity(&inventory));
    if !verified {
        if crate::process_group::wait_for_group_exit(process_group_id, OWNER_REAP_SETTLE).await
            || !crate::process_group::running_member_off_runtime(process_group_id).await
        {
            return (InvocationCleanup::Complete, None);
        }
        return (
            InvocationCleanup::Unverified,
            Some(format!(
                "Console process group {process_group_id} is still alive but could not be \
                 verified as this invocation's, so it was not signalled"
            )),
        );
    }
    let shutdown = crate::process_group::shutdown_group(process_group_id, Duration::ZERO).await;
    if shutdown.is_gone()
        || crate::process_group::wait_for_group_exit(process_group_id, OWNER_REAP_SETTLE).await
        || !crate::process_group::running_member_off_runtime(process_group_id).await
    {
        return (InvocationCleanup::Complete, None);
    }
    (
        InvocationCleanup::Survivors,
        Some(format!(
            "Console process group {process_group_id} survived close: {}",
            shutdown.as_str()
        )),
    )
}

fn append_close_error(error_note: &mut Option<String>, message: String) {
    if let Some(existing) = error_note {
        existing.push_str("; ");
        existing.push_str(&message);
    } else {
        *error_note = Some(message);
    }
}

pub fn stopped_items_for_claim(claim: &crate::turn_claims::TurnClaim) -> Vec<PendingItem> {
    if !claim.pending_items.is_empty() {
        return claim.pending_items.clone();
    }
    if claim.pending_count == 0 {
        return Vec::new();
    }
    vec![PendingItem {
        id: "unknown".to_string(),
        kind: "background".to_string(),
        status: "stopped".to_string(),
        description: Some(format!(
            "{} background task(s); task details were not recorded",
            claim.pending_count
        )),
        ..Default::default()
    }]
}

/// Publish an invocation's closure through its claim.
///
/// The exact `invocation_closed` event is retained in the claim before any
/// handoff, so the daemon replays it (with the empty delegation snapshot that
/// clears the pending work) until it reaches the durable outbox; that handoff
/// is what makes the claim's `closed` final. Returns whether it was handed off
/// now. Without an outbox the event is still retained, and this reports why it
/// could not be handed off.
pub fn publish_invocation_closed(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: Result<&std::path::Path>,
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    source: &str,
    reason: InvocationCloseReason,
    cleanup: InvocationCleanup,
    stopped: &[PendingItem],
) -> Result<bool> {
    anyhow::ensure!(
        !stopped.is_empty(),
        "an invocation close must name what it stopped"
    );
    let stopped = stopped
        .iter()
        .map(|item| {
            serde_json::json!({
                "id": item.id,
                "kind": item.kind,
                "description": item.description,
            })
        })
        .collect::<Vec<_>>();
    let invocation_id = claim.launch_id.as_deref().unwrap_or(&claim.run_id);
    registry.retain_invocation_close_event(
        &claim.run_id,
        serde_json::json!({
            "runtime_key": format!("{}:{}", claim.provider, claim.session_id),
            "session_id": claim.session_id,
            "thread_id": claim.thread_id,
            "run_id": claim.run_id,
            "provider": claim.provider,
            "device_id": machine_name,
            "source": source,
            "kind": "invocation_closed",
            "occurred_at": chrono::Utc::now().to_rfc3339(),
            "dedupe_key": format!("close:{invocation_id}"),
            "payload": {
                "invocation_id": invocation_id,
                "reason": reason.as_str(),
                "cleanup": cleanup.as_str(),
                "stopped": stopped,
            }
        }),
    )?;
    crate::outbox::retry_retained_invocation_close_event(registry, outbox_dir?, &claim.run_id)
}

type RetainedWakeRegistry = HashMap<String, RetainedWake>;
static RETAINED_WAKES: LazyLock<Mutex<RetainedWakeRegistry>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn retained_wakes() -> &'static Mutex<RetainedWakeRegistry> {
    &RETAINED_WAKES
}

fn prune_retained_wakes(retained: &mut RetainedWakeRegistry) {
    let now = Instant::now();
    retained.retain(|_, wake| wake.expires_at > now);
}

fn retain_unbound_wake(response: RetainedWake) {
    let wake_id = response.wake_id.clone();
    let expires_at = response.expires_at;
    let mut retained = retained_wakes()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    prune_retained_wakes(&mut retained);
    retained.retain(|_, wake| {
        wake.invocation.provider != response.invocation.provider
            || wake.invocation.provider_thread_id != response.invocation.provider_thread_id
    });
    retained.insert(wake_id.clone(), response);
    drop(retained);

    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(expires_at)).await;
            let mut retained = retained_wakes()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if retained
                .get(&wake_id)
                .is_some_and(|wake| wake.expires_at <= Instant::now())
            {
                retained.remove(&wake_id);
            }
        });
    }
}

pub fn lookup_retained_wake(invocation_id: &str, wake_id: &str) -> Option<Arc<ConsoleInvocation>> {
    let mut retained = retained_wakes()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    prune_retained_wakes(&mut retained);
    retained.get(wake_id).and_then(|wake| {
        (wake.invocation.launch_id == invocation_id).then(|| wake.invocation.clone())
    })
}

pub fn discard_retained_wakes(provider: &str, provider_thread_id: &str) {
    let mut retained = retained_wakes()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    prune_retained_wakes(&mut retained);
    retained.retain(|_, wake| {
        wake.invocation.provider != provider
            || wake.invocation.provider_thread_id != provider_thread_id
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct FakeInput;

    impl ConsoleInput for FakeInput {
        fn send_input<'a>(&'a self, _text: &'a str, _images: &'a [PathBuf]) -> InputFuture<'a> {
            Box::pin(async { Ok(()) })
        }

        fn close_input(&self) -> InputFuture<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    fn invocation() -> Arc<ConsoleInvocation> {
        let identity = uuid::Uuid::new_v4().to_string();
        Arc::new(ConsoleInvocation::new(
            "claude",
            format!("provider-thread-{identity}"),
            format!("launch-{identity}"),
            1,
            1,
            TurnBinding {
                run_id: "run-1".to_string(),
                turn_id: None,
                client_request_id: None,
                origin: TurnOrigin::User,
            },
            Arc::new(FakeInput),
        ))
    }
    #[test]
    fn recovered_invocation_restores_parked_state_and_pending_items() {
        let invocation = invocation();
        let pending = PendingItem {
            id: "job-1".to_string(),
            kind: "shell".to_string(),
            status: "running".to_string(),
            description: Some("sleep".to_string()),
            ..Default::default()
        };
        invocation.restore_after_restart(true, vec![pending.clone()]);

        assert_eq!(invocation.state(), InvocationState::Parked);
        assert_eq!(invocation.pending_items(), vec![pending]);
    }

    #[tokio::test]
    async fn idle_parks_only_while_work_remains_and_registry_drain_closes() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: Some("watch files".to_string()),
                ..Default::default()
            }],
            vec![],
        );
        let outcome = invocation
            .idle(IdleSignal {
                terminal_state: "run_completed".to_string(),
                exit_code: Some(0),
                stderr: None,
                terminal_reason: None,
            })
            .unwrap();
        assert_eq!(outcome.invocation_state, InvocationState::Parked);
        assert_eq!(outcome.pending_count, 1);
        let (changed, close) = invocation.replace_pending(vec![], vec![]);
        assert!(changed);
        assert!(close);
        assert_eq!(invocation.state(), InvocationState::Closed);
    }

    fn running_task() -> PendingItem {
        PendingItem {
            id: "task-1".to_string(),
            kind: "subagent".to_string(),
            status: "running".to_string(),
            description: Some("audit".to_string()),
            ..Default::default()
        }
    }

    async fn sleep_past_fence() {
        tokio::time::sleep(drain_fence() + Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn a_self_starting_invocation_drains_instead_of_closing_at_idle() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        let outcome = invocation.idle(completed()).unwrap();
        assert_eq!(outcome.invocation_state, InvocationState::Parked);
        assert!(!invocation.try_drain_close(), "closed before the fence");
        // The provider starts a follow-up run by itself inside the fence: it is
        // a wake on the same process, not a killed run.
        let wake = invocation.response_started(serde_json::json!({"kind": "subagent_result"}));
        assert!(wake.is_some());
        sleep_past_fence().await;
        assert!(
            !invocation.try_drain_close(),
            "closed during a provider run"
        );
        assert!(invocation.idle(completed()).is_some());
        assert_eq!(invocation.state(), InvocationState::Parked);
        sleep_past_fence().await;
        assert!(invocation.try_drain_close());
        assert_eq!(invocation.state(), InvocationState::Closed);
        assert!(!invocation.try_drain_close(), "a close is decided once");
    }

    #[tokio::test]
    async fn work_finishing_while_parked_restarts_the_fence_instead_of_closing() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.replace_pending(vec![running_task()], vec![]);
        invocation.idle(completed()).unwrap();
        sleep_past_fence().await;
        assert!(!invocation.try_drain_close(), "closed with work pending");
        let (changed, close) = invocation.replace_pending(vec![], vec![]);
        assert!(changed);
        assert!(
            !close,
            "draining work never closes a self-starting provider"
        );
        assert_eq!(invocation.state(), InvocationState::Parked);
        assert!(
            !invocation.try_drain_close(),
            "the fence restarts at the drain"
        );
        sleep_past_fence().await;
        assert!(invocation.try_drain_close());
    }

    #[tokio::test]
    async fn a_provider_that_reports_busy_holds_its_process_until_it_reports_idle() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.idle(completed()).unwrap();
        invocation.provider_reported_busy(true);
        sleep_past_fence().await;
        assert!(
            !invocation.try_drain_close(),
            "closed while the provider said busy"
        );
        invocation.provider_reported_busy(false);
        assert!(
            !invocation.try_drain_close(),
            "the fence restarts at the idle report"
        );
        sleep_past_fence().await;
        assert!(invocation.try_drain_close());
    }

    #[tokio::test]
    async fn any_provider_event_while_drained_restarts_the_fence() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.idle(completed()).unwrap();
        tokio::time::sleep(drain_fence() / 2).await;
        invocation.route_stream_event(1, serde_json::json!({"type": "system"}));
        tokio::time::sleep(drain_fence() / 2 + Duration::from_millis(50)).await;
        assert!(!invocation.try_drain_close());
        sleep_past_fence().await;
        assert!(invocation.try_drain_close());
    }

    #[tokio::test]
    async fn a_drained_invocation_still_takes_a_user_send_and_a_stop() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.idle(completed()).unwrap();
        let user = TurnBinding {
            run_id: "run-2".to_string(),
            turn_id: None,
            client_request_id: None,
            origin: TurnOrigin::User,
        };
        invocation.send_user_input(user, "next", &[]).await.unwrap();
        assert_eq!(invocation.state(), InvocationState::Responding);
        invocation.idle(completed()).unwrap();
        assert_eq!(invocation.state(), InvocationState::Parked);
        assert!(
            invocation.begin_user_close(),
            "Stop must work with nothing pending"
        );
    }

    #[tokio::test]
    async fn a_provider_whose_idle_waits_for_results_closes_at_idle_but_drains_finished_work() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::ForPendingWork);
        invocation.replace_pending(vec![running_task()], vec![]);
        assert_eq!(
            invocation.idle(completed()).unwrap().invocation_state,
            InvocationState::Parked
        );
        // The job finishes while parked: the provider is about to answer it.
        let (_, close) = invocation.replace_pending(vec![], vec![]);
        assert!(!close);
        assert!(invocation.response_started(serde_json::json!({})).is_some());
        // Its idle signal already waited for every result, so it closes now.
        assert_eq!(
            invocation.idle(completed()).unwrap().invocation_state,
            InvocationState::Closed
        );
    }

    #[tokio::test]
    async fn a_reserved_user_turn_holds_off_a_drain_close() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.idle(completed()).unwrap();
        assert!(invocation.reserve_for_user_input());
        sleep_past_fence().await;
        assert!(
            !invocation.try_drain_close(),
            "closed under a reserved user turn"
        );
        invocation.release_input_reservation();
        assert!(
            !invocation.try_drain_close(),
            "the fence restarts on release"
        );
        sleep_past_fence().await;
        assert!(invocation.try_drain_close());
        assert!(
            !invocation.reserve_for_user_input(),
            "a closed invocation is not reserved"
        );
    }

    #[tokio::test]
    async fn a_busy_provider_that_falls_silent_is_closed_after_the_silence_limit() {
        let invocation = invocation();
        invocation.set_self_starting(SelfStart::AfterIdle);
        invocation.idle(completed()).unwrap();
        invocation.provider_reported_busy(true);
        sleep_past_fence().await;
        assert!(!invocation.try_drain_close());
        tokio::time::sleep(busy_silence_limit()).await;
        assert!(invocation.try_drain_close());
    }

    #[tokio::test]
    async fn a_provider_that_never_starts_runs_still_closes_at_idle() {
        let invocation = invocation();
        let outcome = invocation.idle(completed()).unwrap();
        assert_eq!(outcome.invocation_state, InvocationState::Closed);
        invocation.replace_pending(vec![running_task()], vec![]);
        assert!(!invocation.try_drain_close());
    }

    struct EchoingInput;

    impl ConsoleInput for EchoingInput {
        fn send_input<'a>(&'a self, _text: &'a str, _images: &'a [PathBuf]) -> InputFuture<'a> {
            Box::pin(async { Ok(()) })
        }

        fn close_input(&self) -> InputFuture<'_> {
            Box::pin(async { Ok(()) })
        }

        fn echoes_consumed_input(&self) -> bool {
            true
        }
    }

    fn completed() -> IdleSignal {
        IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        }
    }

    #[tokio::test]
    async fn a_user_turn_ignores_idle_signals_until_the_provider_consumes_its_input() {
        let invocation = invocation();
        invocation.expect_input_ack();
        // Claude ran its own resume-time notice before reading our input.
        assert!(invocation.idle(completed()).is_none());
        assert_eq!(invocation.state(), InvocationState::Responding);
        invocation.input_acknowledged();
        let outcome = invocation.idle(completed()).unwrap();
        assert!(outcome.has_active_turn);
        assert_eq!(outcome.binding.run_id, "run-1");
        assert_eq!(outcome.invocation_state, InvocationState::Closed);
    }

    #[tokio::test]
    async fn a_user_input_written_into_a_parked_echoing_provider_waits_for_its_echo() {
        let invocation = invocation();
        invocation.replace_input(Arc::new(EchoingInput));
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        assert_eq!(
            invocation.idle(completed()).unwrap().invocation_state,
            InvocationState::Parked
        );
        invocation
            .send_user_input(
                TurnBinding {
                    run_id: "run-2".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::User,
                },
                "next",
                &[],
            )
            .await
            .unwrap();
        invocation.replace_pending(vec![], vec![]);
        assert!(invocation.idle(completed()).is_none());
        invocation.input_acknowledged();
        let outcome = invocation.idle(completed()).unwrap();
        assert_eq!(outcome.binding.run_id, "run-2");
        assert_eq!(outcome.invocation_state, InvocationState::Closed);
    }

    #[tokio::test]
    async fn wake_buffers_events_until_the_matching_turn_binds() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "subagent".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        assert_eq!(wake.wake_id, format!("{}:1", invocation.launch_id));
        assert!(invocation
            .route_stream_event(1, serde_json::json!({"type": "assistant"}))
            .is_none());
        let binding = invocation
            .bind_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "wake-run".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(binding.buffered_events.len(), 1);
        assert!(binding.deferred_idle.is_none());
        assert_eq!(invocation.latest_turn().run_id, "wake-run");
    }
    #[test]
    fn expiring_unbound_wake_returns_to_normal_pending_state() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![
                PendingItem {
                    id: "task-1".to_string(),
                    kind: "monitor".to_string(),
                    status: "running".to_string(),
                    description: None,
                    ..Default::default()
                },
                PendingItem {
                    id: "task-2".to_string(),
                    kind: "monitor".to_string(),
                    status: "running".to_string(),
                    description: None,
                    ..Default::default()
                },
            ],
            vec![],
        );
        invocation
            .idle(IdleSignal {
                terminal_state: "run_completed".to_string(),
                exit_code: Some(0),
                stderr: None,
                terminal_reason: None,
            })
            .unwrap();
        let first = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        invocation.update_pending_item(
            PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "completed".to_string(),
                description: None,
                ..Default::default()
            },
            false,
        );
        let parked = invocation
            .expire_pending_wake(
                &first.wake_id,
                IdleSignal {
                    terminal_state: "run_completed".to_string(),
                    exit_code: Some(0),
                    stderr: None,
                    terminal_reason: None,
                },
            )
            .unwrap();
        assert_eq!(parked.invocation_state, InvocationState::Parked);
        assert_eq!(parked.pending_count, 1);
        assert!(!parked.has_active_turn);
        assert_eq!(invocation.pending_wake_id(), None);

        let second = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        invocation.update_pending_item(
            PendingItem {
                id: "task-2".to_string(),
                kind: "monitor".to_string(),
                status: "completed".to_string(),
                description: None,
                ..Default::default()
            },
            false,
        );
        let closed = invocation
            .expire_pending_wake(
                &second.wake_id,
                IdleSignal {
                    terminal_state: "run_completed".to_string(),
                    exit_code: Some(0),
                    stderr: None,
                    terminal_reason: None,
                },
            )
            .unwrap();
        assert_eq!(closed.invocation_state, InvocationState::Closed);
        assert_eq!(closed.pending_count, 0);
    }

    #[tokio::test]
    async fn unbound_wake_idle_retains_events_and_terminal_after_close() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        assert!(invocation
            .route_stream_event(1, serde_json::json!({"type": "assistant"}))
            .is_none());
        invocation.replace_pending(vec![], vec![]);

        let outcome = invocation
            .idle(IdleSignal {
                terminal_state: "run_completed".to_string(),
                exit_code: Some(0),
                stderr: None,
                terminal_reason: None,
            })
            .unwrap();
        assert!(!outcome.has_active_turn);
        assert_eq!(outcome.invocation_state, InvocationState::Closed);
        assert_eq!(invocation.state(), InvocationState::Closed);
        assert_eq!(invocation.pending_wake_id(), None);
        assert!(invocation
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .buffered_events
            .is_empty());
        assert!(lookup_retained_wake(&wake.invocation_id, &wake.wake_id).is_some());

        let binding = invocation
            .bind_retained_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "late-wake".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(binding.buffered_events.len(), 1);
        assert_eq!(
            binding.buffered_events[0].value,
            serde_json::json!({"type": "assistant"})
        );
        let terminal = binding.deferred_idle.unwrap();
        assert_eq!(terminal.binding.run_id, "late-wake");
        assert_eq!(terminal.signal.terminal_state, "run_completed");
        assert_eq!(terminal.invocation_state, InvocationState::Closed);
        assert!(terminal.has_active_turn);
        assert!(lookup_retained_wake(&wake.invocation_id, &wake.wake_id).is_none());
        assert_eq!(invocation.latest_turn().run_id, "late-wake");
        let error = invocation
            .bind_retained_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "duplicate-wake".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(error.is::<WakeTargetGone>());
    }

    #[tokio::test]
    async fn a_late_wake_bind_never_revives_an_exited_invocation() {
        let invocation = invocation();
        let pending = vec![PendingItem {
            id: "task-1".to_string(),
            kind: "monitor".to_string(),
            status: "running".to_string(),
            description: None,
            ..Default::default()
        }];
        invocation.replace_pending(pending, vec![]);
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "monitor_event"}))
            .unwrap();
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        // The provider exits while its registry still lists the monitor.
        invocation.mark_stopped();
        let binding = invocation
            .bind_retained_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "late-wake-after-exit".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(
            binding.deferred_idle.unwrap().invocation_state,
            InvocationState::Closed
        );
        assert_eq!(invocation.state(), InvocationState::Closed);
    }

    #[tokio::test]
    async fn wake_persistence_failure_leaves_unbound_state_unchanged() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        assert!(invocation
            .route_stream_event(1, serde_json::json!({"type": "assistant"}))
            .is_none());

        assert!(invocation
            .bind_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "failed-wake".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                || Err(anyhow::anyhow!("claim persistence failed")),
            )
            .is_err());
        assert_eq!(invocation.latest_turn().run_id, "run-1");
        assert_eq!(invocation.pending_wake_id(), Some(wake.wake_id));
        assert_eq!(invocation.state(), InvocationState::Responding);
        assert_eq!(invocation.state.lock().unwrap().buffered_events.len(), 1);
    }

    #[tokio::test]
    async fn parked_user_turn_reuses_invocation() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "shell".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        invocation
            .send_user_input(
                TurnBinding {
                    run_id: "run-2".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::User,
                },
                "continue",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(invocation.process_identity().0, 1);
        assert_eq!(invocation.latest_turn().run_id, "run-2");
        assert_eq!(invocation.state(), InvocationState::Responding);
    }
    #[tokio::test]
    async fn a_later_user_turn_discards_a_retained_wake_response() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        invocation.route_stream_event(1, serde_json::json!({"type": "assistant"}));
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        assert!(lookup_retained_wake(&wake.invocation_id, &wake.wake_id).is_some());

        invocation
            .send_user_input(
                TurnBinding {
                    run_id: "user-after-wake".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::User,
                },
                "continue",
                &[],
            )
            .await
            .unwrap();
        assert!(lookup_retained_wake(&wake.invocation_id, &wake.wake_id).is_none());
    }

    #[tokio::test]
    async fn a_newer_retained_wake_replaces_the_older_response() {
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let first = invocation
            .response_started(serde_json::json!({"kind": "first"}))
            .unwrap();
        invocation.route_stream_event(1, serde_json::json!({"type": "assistant"}));
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let second = invocation
            .response_started(serde_json::json!({"kind": "second"}))
            .unwrap();
        invocation.route_stream_event(2, serde_json::json!({"type": "assistant"}));
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });

        assert!(lookup_retained_wake(&first.invocation_id, &first.wake_id).is_none());
        assert!(lookup_retained_wake(&second.invocation_id, &second.wake_id).is_some());
    }

    /// A sleeper leading its own process group, with a second member so the
    /// group outlives nothing but a group-wide signal.
    fn spawn_owned_group() -> tokio::process::Child {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 300 & sleep 300")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().expect("spawn test process group")
    }

    /// The claim a parking provider writes at spawn, for a leader `pid`.
    fn spawned_claim(pid: u32, start: Option<String>) -> crate::turn_claims::TurnClaim {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(dir.path().to_path_buf());
        let run_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                pid as i32,
                start,
                "claude-print",
                "launch-1",
                Some("provider-thread"),
                "",
                "",
                serde_json::json!({}),
            )
            .unwrap()
    }

    #[test]
    fn a_close_is_retained_for_replay_even_without_an_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(dir.path().join("claims"));
        let run_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let claim = registry.read(&run_id).unwrap();
        let stopped = [PendingItem {
            id: "task-1".to_string(),
            kind: "monitor".to_string(),
            status: "running".to_string(),
            description: Some("watch files".to_string()),
            ..Default::default()
        }];

        let error = publish_invocation_closed(
            &registry,
            Err(anyhow::anyhow!("no runtime outbox")),
            &claim,
            "box",
            "claude_console",
            InvocationCloseReason::UserStop,
            InvocationCleanup::Unverified,
            &stopped,
        )
        .unwrap_err();
        assert!(error.to_string().contains("no runtime outbox"));
        let retained = registry.read(&run_id).unwrap();
        let close = retained.invocation_close_event.expect("close retained");
        assert_eq!(close["payload"]["stopped"][0]["id"], "task-1");
        assert_eq!(close["payload"]["cleanup"], "unverified");
        assert!(!retained.invocation_close_event_handed_off);

        // The daemon's replay hands off the close with its cleared delegation.
        let outbox = dir.path().join("outbox");
        assert!(
            crate::outbox::retry_retained_invocation_close_event(&registry, &outbox, &run_id)
                .unwrap()
        );
        let events = std::fs::read_dir(&outbox)
            .unwrap()
            .flatten()
            .map(|entry| serde_json::from_slice::<Value>(&std::fs::read(entry.path()).unwrap()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(events.iter().any(|event| event == &close));
        let cleared = events
            .iter()
            .find(|event| event["kind"] == "delegation_signal")
            .expect("cleared delegation replays with the close");
        assert_eq!(cleared["payload"]["delegation"]["count"], 0);
        assert_eq!(cleared["run_id"], run_id);
        assert_eq!(cleared["dedupe_key"], format!("close:{run_id}:delegation"));
        let closed = registry.read(&run_id).unwrap();
        assert!(closed.invocation_close_event_handed_off);
        assert_eq!(closed.invocation_state.as_deref(), Some("closed"));
    }

    #[tokio::test]
    async fn close_never_signals_a_live_group_it_cannot_prove_is_ours() {
        // The recorded leader's birth time does not match the live process
        // holding that pid: exactly what a reused pgid looks like.
        let mut child = spawn_owned_group();
        let pid = child.id().unwrap();
        let claim = spawned_claim(pid, Some("Thu Jan  1 00:00:00 1970".to_string()));
        assert!(claim.process_group_is_from_this_boot());

        let (cleanup, note) = stop_invocation_group(&claim, pid as i32).await;
        assert_eq!(cleanup, InvocationCleanup::Unverified);
        let note = note.expect("an unverified live group is named in the close note");

        assert!(note.contains("could not be verified"), "{note}");
        assert!(note.contains("not signalled"), "{note}");
        assert!(
            matches!(child.try_wait(), Ok(None)),
            "an unverified group was signalled"
        );
        assert!(crate::process_group::group_is_alive(pid as i32));
        crate::process_group::shutdown_owned_child(
            &mut child,
            Some(pid as i32),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
    }

    #[tokio::test]
    async fn recovery_cleanup_is_complete_only_for_a_recorded_group_that_is_gone() {
        let mut child = spawn_owned_group();
        let pid = child.id().unwrap();
        let mut claim = spawned_claim(
            pid,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
        );
        assert_eq!(
            recovered_invocation_cleanup(&claim),
            InvocationCleanup::Unverified,
            "a live group is not proof its processes are gone"
        );
        crate::process_group::shutdown_owned_child(
            &mut child,
            Some(pid as i32),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        assert_eq!(
            recovered_invocation_cleanup(&claim),
            InvocationCleanup::Complete
        );
        claim.process_group_id = Some(0);
        assert_eq!(
            recovered_invocation_cleanup(&claim),
            InvocationCleanup::Unverified,
            "a pgid that was never probed proves nothing"
        );
        claim.process_group_id = None;
        assert_eq!(
            recovered_invocation_cleanup(&claim),
            InvocationCleanup::Unverified,
            "no recorded group proves nothing"
        );
    }

    #[tokio::test]
    async fn close_stops_a_group_whose_recorded_leader_is_still_ours() {
        let mut child = spawn_owned_group();
        let pid = child.id().unwrap();
        let start = crate::turn_claims::process_start_time_for_pid(Some(pid));
        assert!(start.is_some(), "spawn-time identity probe failed");
        let claim = spawned_claim(pid, start);
        // The provider monitor owns the Child and reaps it.
        let monitor = tokio::spawn(async move { child.wait().await });

        assert_eq!(
            stop_invocation_group(&claim, pid as i32).await,
            (InvocationCleanup::Complete, None)
        );

        // Complete can be reported while the leader is an unreaped zombie; the
        // group is gone once its owner (the monitor) has reaped it.
        assert!(!monitor.await.unwrap().unwrap().success());
        crate::process_group::assert_group_gone(pid as i32, "stopped").await;
    }

    #[tokio::test]
    async fn a_zombie_leader_the_monitor_has_not_reaped_is_not_a_survivor() {
        // A monitor that reaps less often than the kill-confirm budget leaves
        // the dead leader a zombie past `shutdown_group`'s own check, and
        // `killpg(pgid, 0)` still counts it (macOS; the Linux test container
        // does not). A group of zombies has stopped, so close reports it
        // complete without waiting, and the monitor reaps it afterwards.
        const MONITOR_POLL: Duration = Duration::from_millis(700);
        assert!(MONITOR_POLL > crate::process_group::KILL_CONFIRM_BUDGET);
        assert!(MONITOR_POLL * 2 < crate::process_group::KILL_CONFIRM_BUDGET + OWNER_REAP_SETTLE);
        let mut child = spawn_owned_group();
        let pid = child.id().unwrap();
        let claim = spawned_claim(
            pid,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
        );
        let monitor = tokio::spawn(async move {
            loop {
                if let Ok(Some(status)) = child.try_wait() {
                    return status;
                }
                tokio::time::sleep(MONITOR_POLL).await;
            }
        });

        assert_eq!(
            stop_invocation_group(&claim, pid as i32).await,
            (InvocationCleanup::Complete, None)
        );

        assert!(!monitor.await.unwrap().success());
        crate::process_group::assert_group_gone(pid as i32, "stopped").await;
    }

    #[tokio::test]
    async fn retained_wake_responses_expire_after_ten_minutes() {
        assert_eq!(RETAINED_WAKE_TTL, Duration::from_secs(600));
        let invocation = invocation();
        invocation.replace_pending(
            vec![PendingItem {
                id: "task-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        let wake = invocation
            .response_started(serde_json::json!({"kind": "task_completed"}))
            .unwrap();
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        retained_wakes()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(&wake.wake_id)
            .unwrap()
            .expires_at = Instant::now() - Duration::from_secs(1);

        assert!(lookup_retained_wake(&wake.invocation_id, &wake.wake_id).is_none());
        let error = invocation
            .bind_retained_wake(
                &wake.invocation_id,
                &wake.wake_id,
                TurnBinding {
                    run_id: "expired-wake".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::Wake,
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(error.is::<WakeTargetGone>());
    }

    #[tokio::test]
    async fn send_user_input_with_fence_skips_when_not_parked_and_aborts_on_fence_error() {
        let invocation = invocation();
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_ref = called.clone();
        // Responding invocation rejects with InvocationNotParked without calling before_write.
        let err = invocation
            .send_user_input_with_fence(
                TurnBinding {
                    run_id: "run-2".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::User,
                },
                "hello",
                &[],
                move || {
                    called_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap_err();
        assert!(err.is::<InvocationNotParked>());
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));

        // Park the invocation (with a pending item so idle parks rather than closes).
        invocation.replace_pending(
            vec![PendingItem {
                id: "bg-1".to_string(),
                kind: "monitor".to_string(),
                status: "running".to_string(),
                description: None,
                ..Default::default()
            }],
            vec![],
        );
        invocation.idle(IdleSignal {
            terminal_state: "run_completed".to_string(),
            exit_code: Some(0),
            stderr: None,
            terminal_reason: None,
        });
        assert_eq!(invocation.state(), InvocationState::Parked);

        // If the pre-write fence fails, no bytes are written and state stays Parked.
        let err = invocation
            .send_user_input_with_fence(
                TurnBinding {
                    run_id: "run-3".to_string(),
                    turn_id: None,
                    client_request_id: None,
                    origin: TurnOrigin::User,
                },
                "should not be written",
                &[],
                || anyhow::bail!("fence write failed"),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fence write failed"));
        assert_eq!(invocation.state(), InvocationState::Parked);
        assert_eq!(invocation.latest_turn().run_id, "run-1");
    }
}
#[cfg(test)]
pub(crate) mod conformance {
    use std::future::Future;
    use std::pin::Pin;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum LifecycleScenario {
        Plain,
        Background,
        WakePending,
        UserSend,
        WakeDrained,
        StopWhileParked,
        Restart,
        WakeUserSend,
        WakeUnboundDrained,
        WakeImmediateUnbound,
        /// Background work finishes while a reply is still streaming; the
        /// provider reads the result in a follow-up run it starts by itself
        /// right after the reply's idle signal. The follow-up must survive and
        /// be bound as a wake turn before the process may close (2026-12-05:
        /// two finished subagent reports were killed in flight).
        CompletionDuringReply,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum ScenarioOutcome {
        Passed,
        Unsupported(&'static str),
    }

    pub(crate) type ScenarioFuture = Pin<Box<dyn Future<Output = ScenarioOutcome> + 'static>>;
    pub(crate) type ScenarioRunner = fn(LifecycleScenario) -> ScenarioFuture;

    const PHASE_ONE_SCENARIOS: [(u8, LifecycleScenario); 8] = [
        (1, LifecycleScenario::Plain),
        (2, LifecycleScenario::Background),
        (3, LifecycleScenario::WakePending),
        (4, LifecycleScenario::UserSend),
        (5, LifecycleScenario::WakeDrained),
        (6, LifecycleScenario::StopWhileParked),
        (8, LifecycleScenario::Restart),
        (9, LifecycleScenario::CompletionDuringReply),
    ];

    pub(crate) async fn run_phase_one(adapters: &[(&'static str, ScenarioRunner)]) {
        for (provider, run) in adapters {
            for (scenario_id, scenario) in PHASE_ONE_SCENARIOS {
                let case = format!("{provider} console lifecycle scenario {scenario_id}");
                match run(scenario).await {
                    ScenarioOutcome::Passed => {}
                    ScenarioOutcome::Unsupported(disposition) => {
                        assert!(
                            !disposition.trim().is_empty(),
                            "{case} has no unsupported disposition"
                        );
                        eprintln!("{case}: disposition={disposition}");
                    }
                }
            }
        }
    }
}
