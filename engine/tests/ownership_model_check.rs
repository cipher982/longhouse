//! Exhaustive BFS state-space model checker for Longhouse Helm/Console ownership
//! and `SEND` (`auto`) / `STEER` / `FOLLOW_UP` input delivery.
//!
//! Models a single managed conversation across four interacting components:
//! - Interactive Helm terminal actor (`longhouse <provider>`)
//! - Headless Console turn actor (`launch_origin = console_turn`, bypass posture)
//! - Machine-wide exclusive `flock` (`engine/src/conversation_lock.rs`)
//! - Runtime Host admission (`catalogd`) with ownership-horizon freshness
//!   (`Fresh` / `Stale` / `Unknown`) and durable input/follow-up queues.
//!
//! References:
//! - `ARCHITECTURE.md` (Session modes & Glossary)
//! - `engine/src/conversation_lock.rs`
//! - `engine/src/console_lifecycle.rs`
//! - `control-plane/docs/specs/peer-input-delivery-contract.md`
//! - `control-plane/docs/specs/managed-run-ownership-horizon.md`

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

/// Two distinct client idempotency keys are sufficient to exercise ordering,
/// queueing, steering, and duplicate replay while keeping the state space compact.
const KEY_COUNT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InputKey {
    K0 = 0,
    K1 = 1,
}

impl InputKey {
    const ALL: [InputKey; KEY_COUNT] = [InputKey::K0, InputKey::K1];

    const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }

    const fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TurnActivity {
    Idle,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HelmActor {
    Stopped,
    Running { turn: TurnActivity },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ConsoleActor {
    Stopped,
    Running {
        turn: TurnActivity,
    },
    /// Parked Console invocation holding pending background work (still holds
    /// `conversation_lock` and blocks Helm resume until stopped/closed).
    Parked,
    /// Turn ended and provider process is shutting down; still holds
    /// `conversation_lock` until `ConsoleTurnComplete` drops it (`acquire_after_own_release`).
    Ending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MachineLock {
    Free,
    HeldByHelm,
    HeldByConsole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ObservedOwner {
    None,
    Helm,
    Console,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HeartbeatFreshness {
    None,
    Fresh,
    Stale,
    Unknown,
}

/// Session-level Helm permission record stored in the catalog. Console runs in
/// its own bypass posture (`engine/src/console_permission.rs`) and must never
/// mutate this record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HelmPermRecord {
    UserConfigured,
    OverwrittenByConsoleBypass,
}

/// Protocol configuration used to inject deliberate bugs in negative-control tests.
#[derive(Clone, Copy, Debug, Default)]
struct FaultInjection {
    /// Bug 1: allow Console takeover when `catalogd` sees `Unknown` heartbeat
    /// without checking the machine-wide `conversation_lock`.
    allow_console_takeover_on_unknown_without_lock: bool,
    /// Bug 2: allow `SendFollowUp` to enter the mid-turn steer slot instead of
    /// waiting for `TurnEnded`.
    allow_follow_up_mid_turn_steer: bool,
    /// Bug 3: overwrite the session's Helm permission record when Console starts.
    overwrite_helm_perm_on_console_start: bool,
    /// Bug 4: ignore idempotency key deduplication on `DuplicateDelivery`.
    ignore_idempotency_on_duplicate: bool,
    /// Bug 5: silently clear `observed_owner` when heartbeat reaches `Unknown`
    /// even if the owner may still be alive on a sleeping/partitioned machine.
    expire_heartbeat_clears_owner: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ProtocolState {
    helm: HelmActor,
    console: ConsoleActor,
    /// Explicit live-Console turn counter so injected dual-owner bugs are directly
    /// observable even if a second Console turn launches concurrently.
    console_live_count: u8,
    machine_lock: MachineLock,
    observed_owner: ObservedOwner,
    heartbeat: HeartbeatFreshness,
    session_helm_perm: HelmPermRecord,
    /// Bitmask of idempotency keys already accepted by `catalogd`.
    accepted_keys: u8,
    /// Bitmask of idempotency keys submitted as explicit `SendFollowUp`.
    follow_up_keys: u8,
    /// Pending steer targeting the currently running turn (consumed at `SteerPointReached`).
    pending_steer: Option<InputKey>,
    /// Durable follow-up queue slot (drained only at a turn boundary after `TurnEnded`).
    queued_follow_up: Option<InputKey>,
    /// Bitmask of keys injected mid-turn at a steer point.
    delivered_mid_turn: u8,
    /// How many turns have been started per idempotency key (must never exceed 1).
    turns_started_for_key: [u8; KEY_COUNT],
}

impl ProtocolState {
    fn initial() -> Self {
        Self {
            helm: HelmActor::Stopped,
            console: ConsoleActor::Stopped,
            console_live_count: 0,
            machine_lock: MachineLock::Free,
            observed_owner: ObservedOwner::None,
            heartbeat: HeartbeatFreshness::None,
            session_helm_perm: HelmPermRecord::UserConfigured,
            accepted_keys: 0,
            follow_up_keys: 0,
            pending_steer: None,
            queued_follow_up: None,
            delivered_mid_turn: 0,
            turns_started_for_key: [0; KEY_COUNT],
        }
    }

    fn helm_alive(&self) -> bool {
        matches!(self.helm, HelmActor::Running { .. })
    }

    fn console_alive(&self) -> bool {
        self.console_live_count > 0 || !matches!(self.console, ConsoleActor::Stopped)
    }

    fn live_owner_count(&self) -> u8 {
        u8::from(self.helm_alive()) + self.console_live_count
    }

    fn active_turn_running(&self) -> bool {
        matches!(
            self.helm,
            HelmActor::Running {
                turn: TurnActivity::Active
            }
        ) || matches!(
            self.console,
            ConsoleActor::Running {
                turn: TurnActivity::Active
            }
        )
    }

    fn is_clean_idle_ownership(&self) -> bool {
        self.helm == HelmActor::Stopped
            && self.console == ConsoleActor::Stopped
            && self.console_live_count == 0
            && self.machine_lock == MachineLock::Free
            && self.observed_owner == ObservedOwner::None
            && self.heartbeat == HeartbeatFreshness::None
    }

    fn is_crashed_or_stale_exited(&self) -> bool {
        !self.helm_alive()
            && !self.console_alive()
            && self.machine_lock == MachineLock::Free
            && (self.observed_owner != ObservedOwner::None
                || matches!(
                    self.heartbeat,
                    HeartbeatFreshness::Stale | HeartbeatFreshness::Unknown
                ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Action {
    HelmStart,
    HelmExit,
    HelmTurnDrain(InputKey),
    ConsoleTurnStart(InputKey),
    ConsolePark,
    ConsoleBeginEnding,
    ConsoleTurnComplete,
    OwnerCrash,
    HeartbeatExpire,
    LockProbeResolve,
    SendAuto(InputKey),
    SendFollowUp(InputKey),
    SteerPointReached,
    TurnEnded,
    DuplicateDelivery(InputKey),
    Reconnect,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Clone, Debug)]
struct Violation {
    invariant: &'static str,
    detail: String,
    state: ProtocolState,
    trace: Vec<Action>,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Invariant violated: {}", self.invariant)?;
        writeln!(f, "Detail: {}", self.detail)?;
        writeln!(f, "Counterexample trace ({} steps):", self.trace.len())?;
        for (i, action) in self.trace.iter().enumerate() {
            writeln!(f, "  {:>2}. {}", i + 1, action)?;
        }
        writeln!(f, "Failing state: {:?}", self.state)
    }
}

#[derive(Clone, Debug, Default)]
struct CoverageWitnesses {
    saw_helm_active: bool,
    saw_console_active: bool,
    saw_console_parked: bool,
    saw_console_ending: bool,
    saw_unknown_with_live_owner: bool,
    saw_owner_crash_orphan: bool,
    saw_auto_steered_mid_turn: bool,
    saw_auto_started_console_turn: bool,
    saw_follow_up_drained_after_turn_end: bool,
    saw_unconsumed_steer_fallback_on_turn_end: bool,
    saw_duplicate_absorbed: bool,
    saw_reconnect_recovery: bool,
}

#[derive(Clone, Debug)]
struct CheckReport {
    states_explored: usize,
    transitions_explored: usize,
    crashed_or_stale_states_verified_recoverable: usize,
    witnesses: CoverageWitnesses,
}

fn check_invariants(state: &ProtocolState) -> Option<(&'static str, String)> {
    // 1. Single execution owner: never Helm + Console, never two Console turns,
    //    and lock state must match the live owner.
    if state.live_owner_count() > 1 {
        return Some((
            "single_execution_owner",
            format!(
                "multiple live owners simultaneously: helm={:?}, console={:?}, console_live_count={}",
                state.helm, state.console, state.console_live_count
            ),
        ));
    }
    if state.helm_alive() && state.machine_lock != MachineLock::HeldByHelm {
        return Some((
            "single_execution_owner",
            format!(
                "Helm is alive without HeldByHelm lock: lock={:?}",
                state.machine_lock
            ),
        ));
    }
    if state.console_alive() && state.machine_lock != MachineLock::HeldByConsole {
        return Some((
            "single_execution_owner",
            format!(
                "Console is alive without HeldByConsole lock: lock={:?}",
                state.machine_lock
            ),
        ));
    }
    if !state.helm_alive() && !state.console_alive() && state.machine_lock != MachineLock::Free {
        return Some((
            "single_execution_owner",
            format!(
                "machine lock leaked after owner exit: {:?}",
                state.machine_lock
            ),
        ));
    }

    // 2. Permission isolation: Console bypass posture never mutates session Helm permission record.
    if state.session_helm_perm != HelmPermRecord::UserConfigured {
        return Some((
            "permission_isolation",
            format!(
                "session Helm permission record mutated to {:?}",
                state.session_helm_perm
            ),
        ));
    }

    // 3. Ownership-horizon soundness:
    //    - A live owner is never silently forgotten by heartbeat expiry (`observed_owner == None`
    //      while a real owner still holds the machine lock).
    //    - Unknown heartbeat never silently authorizes a second live owner (also reinforced by #1).
    if state.machine_lock != MachineLock::Free && state.observed_owner == ObservedOwner::None {
        return Some((
            "ownership_horizon_soundness",
            format!(
                "observed_owner became None while machine lock is still {:?}",
                state.machine_lock
            ),
        ));
    }
    if state.heartbeat == HeartbeatFreshness::Unknown && state.observed_owner == ObservedOwner::None
    {
        return Some((
            "ownership_horizon_soundness",
            "Unknown heartbeat without an observed owner".to_string(),
        ));
    }

    // 4. Input delivery contract:
    //    - SendFollowUp NEVER enters pending_steer or delivered_mid_turn.
    if let Some(key) = state.pending_steer {
        if (state.follow_up_keys & key.bit()) != 0 {
            return Some((
                "input_delivery_contract",
                format!("follow_up key {key:?} entered pending_steer"),
            ));
        }
    }
    if (state.delivered_mid_turn & state.follow_up_keys) != 0 {
        return Some((
            "input_delivery_contract",
            format!(
                "follow_up key delivered mid-turn at steer point (delivered={:#b}, follow_up={:#b})",
                state.delivered_mid_turn, state.follow_up_keys
            ),
        ));
    }
    //    - Replaying an already-accepted idempotency key never starts a duplicate turn.
    for key in InputKey::ALL {
        if state.turns_started_for_key[key.idx()] > 1 {
            return Some((
                "input_delivery_contract",
                format!(
                    "idempotency key {key:?} started {} turns (expected <= 1)",
                    state.turns_started_for_key[key.idx()]
                ),
            ));
        }
    }

    None
}

fn next_states(
    state: &ProtocolState,
    fault: FaultInjection,
    witnesses: &mut CoverageWitnesses,
) -> Vec<(Action, ProtocolState)> {
    let mut out = Vec::new();

    // --- HelmStart ---
    // Interactive terminal launch acquires the machine-wide conversation_lock first
    // (or is blocked by catalogd if a fresh owner / parked Console invocation is active).
    // When catalogd shows Unknown/Stale, resume_local_launch only proceeds if the machine
    // lock is actually Free (a still-live owner holds the flock and blocks HelmStart).
    let catalog_allows_helm = match (state.observed_owner, state.heartbeat) {
        (ObservedOwner::None, _) => true,
        (_, HeartbeatFreshness::Unknown) => state.machine_lock == MachineLock::Free,
        _ => false,
    };
    if !state.helm_alive() && state.machine_lock == MachineLock::Free && catalog_allows_helm {
        let mut next = *state;
        next.helm = HelmActor::Running {
            turn: TurnActivity::Idle,
        };
        next.machine_lock = MachineLock::HeldByHelm;
        next.observed_owner = ObservedOwner::Helm;
        next.heartbeat = HeartbeatFreshness::Fresh;
        out.push((Action::HelmStart, next));
    }

    // --- HelmExit ---
    // Clean terminal exit releases the OS flock and reports terminal run end to catalogd.
    if let HelmActor::Running { .. } = state.helm {
        let mut next = *state;
        next.helm = HelmActor::Stopped;
        next.machine_lock = MachineLock::Free;
        next.observed_owner = ObservedOwner::None;
        next.heartbeat = HeartbeatFreshness::None;
        next.pending_steer = None;
        out.push((Action::HelmExit, next));
    }

    // --- ConsoleTurnStart(key) ---
    // Starts a Console headless turn draining `queued_follow_up == Some(key)` when
    // idle and admitted. Under the verified protocol:
    // - Never collides with a live or Unknown-liveness Helm run (`launch.py:1443`).
    // - Never starts concurrently with another live Console turn or parked invocation
    //   without holding the machine-wide lock.
    // - Never mutates `session_helm_perm`.
    if let Some(key) = state.queued_follow_up {
        let normal_admitted = state.observed_owner == ObservedOwner::None
            && state.machine_lock == MachineLock::Free
            && !state.active_turn_running();

        // Also allow a parked Console invocation (same process) to accept a queued turn
        // when its previous turn has already ended and heartbeat is Fresh.
        let parked_reuse_admitted = state.console == ConsoleActor::Parked
            && state.observed_owner == ObservedOwner::Console
            && state.heartbeat == HeartbeatFreshness::Fresh
            && state.machine_lock == MachineLock::HeldByConsole
            && !state.active_turn_running();

        // Fault 1: buggy catalogd authorizes Console takeover on Unknown heartbeat
        // without checking machine_lock!
        let buggy_unknown_takeover = fault.allow_console_takeover_on_unknown_without_lock
            && state.heartbeat == HeartbeatFreshness::Unknown
            && state.observed_owner == ObservedOwner::Helm;

        if normal_admitted || parked_reuse_admitted || buggy_unknown_takeover {
            let mut next = *state;
            next.queued_follow_up = None;
            next.console = ConsoleActor::Running {
                turn: TurnActivity::Active,
            };
            if !parked_reuse_admitted {
                next.console_live_count = next.console_live_count.saturating_add(1);
            }
            if !buggy_unknown_takeover {
                next.machine_lock = MachineLock::HeldByConsole;
            }
            next.observed_owner = ObservedOwner::Console;
            next.heartbeat = HeartbeatFreshness::Fresh;
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            if fault.overwrite_helm_perm_on_console_start {
                next.session_helm_perm = HelmPermRecord::OverwrittenByConsoleBypass;
            }
            if (state.follow_up_keys & key.bit()) != 0 {
                witnesses.saw_follow_up_drained_after_turn_end = true;
            }
            out.push((Action::ConsoleTurnStart(key), next));
        }
    }

    // --- ConsolePark ---
    // A Console invocation whose turn ended (`TurnActivity::Idle`) may park while
    // holding pending background work (keeping `conversation_lock` held).
    if matches!(
        state.console,
        ConsoleActor::Running {
            turn: TurnActivity::Idle
        }
    ) {
        let mut next = *state;
        next.console = ConsoleActor::Parked;
        out.push((Action::ConsolePark, next));
    }

    // --- ConsoleBeginEnding ---
    // Turn ended (`Idle`) or parked invocation began closing; still holds
    // `conversation_lock` while shutting down its provider process.
    if matches!(
        state.console,
        ConsoleActor::Running {
            turn: TurnActivity::Idle
        } | ConsoleActor::Parked
    ) {
        let mut next = *state;
        next.console = ConsoleActor::Ending;
        out.push((Action::ConsoleBeginEnding, next));
    }

    // --- ConsoleTurnComplete ---
    // A Console invocation whose turn has ended, parked invocation closing, or
    // ending invocation finishing provider teardown releases `conversation_lock`
    // and settles idle in catalogd.
    if matches!(
        state.console,
        ConsoleActor::Running {
            turn: TurnActivity::Idle
        } | ConsoleActor::Parked
            | ConsoleActor::Ending
    ) {
        let mut next = *state;
        next.console = ConsoleActor::Stopped;
        next.console_live_count = next.console_live_count.saturating_sub(1);
        if !next.helm_alive() && next.console_live_count == 0 {
            next.machine_lock = MachineLock::Free;
            next.observed_owner = ObservedOwner::None;
            next.heartbeat = HeartbeatFreshness::None;
        }
        next.pending_steer = None;
        out.push((Action::ConsoleTurnComplete, next));
    }

    // --- OwnerCrash ---
    // Process dies abruptly (SIGKILL / crash). OS kernel immediately releases
    // `conversation_lock`, while catalogd retains the open run until absence or
    // lock probe certifies exit.
    if state.helm_alive() || state.console_alive() {
        let mut next = *state;
        if state.helm_alive() {
            next.helm = HelmActor::Stopped;
        }
        if state.console_alive() {
            next.console = ConsoleActor::Stopped;
            next.console_live_count = 0;
        }
        next.machine_lock = MachineLock::Free;
        next.pending_steer = None;
        out.push((Action::OwnerCrash, next));
    }

    // --- HeartbeatExpire ---
    // Fresh -> Stale -> Unknown. Models sleeping laptop or network partition.
    // Crucially, under the ownership-horizon contract, expiry moves observed
    // liveness to Unknown without deleting `observed_owner` or claiming exit.
    if state.observed_owner != ObservedOwner::None {
        let next_hb = match state.heartbeat {
            HeartbeatFreshness::Fresh => Some(HeartbeatFreshness::Stale),
            HeartbeatFreshness::Stale => Some(HeartbeatFreshness::Unknown),
            HeartbeatFreshness::Unknown | HeartbeatFreshness::None => None,
        };
        if let Some(hb) = next_hb {
            let mut next = *state;
            next.heartbeat = hb;
            if fault.expire_heartbeat_clears_owner && hb == HeartbeatFreshness::Unknown {
                next.observed_owner = ObservedOwner::None;
                next.heartbeat = HeartbeatFreshness::None;
            }
            out.push((Action::HeartbeatExpire, next));
        }
    }

    // --- LockProbeResolve ---
    // Machine Agent probes machine-wide conversation_lock + process inventory and
    // reconciles catalogd when heartbeat is Stale/Unknown or an orphan exists.
    if state.observed_owner != ObservedOwner::None
        && (matches!(
            state.heartbeat,
            HeartbeatFreshness::Stale | HeartbeatFreshness::Unknown
        ) || state.machine_lock == MachineLock::Free)
    {
        let mut next = *state;
        match state.machine_lock {
            MachineLock::Free => {
                // Certified absence: owner truly exited/crashed.
                next.observed_owner = ObservedOwner::None;
                next.heartbeat = HeartbeatFreshness::None;
                next.pending_steer = None;
            }
            MachineLock::HeldByHelm => {
                next.observed_owner = ObservedOwner::Helm;
                next.heartbeat = HeartbeatFreshness::Fresh;
            }
            MachineLock::HeldByConsole => {
                next.observed_owner = ObservedOwner::Console;
                next.heartbeat = HeartbeatFreshness::Fresh;
            }
        }
        out.push((Action::LockProbeResolve, next));
    }

    // --- Reconnect ---
    // Machine Agent reconnects after sleep/partition (Stale or Unknown heartbeat).
    if matches!(
        state.heartbeat,
        HeartbeatFreshness::Stale | HeartbeatFreshness::Unknown
    ) {
        let mut next = *state;
        match state.machine_lock {
            MachineLock::Free => {
                next.observed_owner = ObservedOwner::None;
                next.heartbeat = HeartbeatFreshness::None;
                next.pending_steer = None;
            }
            MachineLock::HeldByHelm => {
                next.observed_owner = ObservedOwner::Helm;
                next.heartbeat = HeartbeatFreshness::Fresh;
            }
            MachineLock::HeldByConsole => {
                next.observed_owner = ObservedOwner::Console;
                next.heartbeat = HeartbeatFreshness::Fresh;
            }
        }
        witnesses.saw_reconnect_recovery = true;
        out.push((Action::Reconnect, next));
    }

    // --- SendAuto(key) ---
    // User Send (`intent = auto`):
    // - If a turn is actively running and observed Fresh/Stale (steerable): steers at next steer point.
    // - If Helm is live and Idle with Fresh heartbeat: starts a new turn on Helm.
    // - If idle and unlocked (ObservedOwner::None && MachineLock::Free): starts a new Console turn.
    // - If parked Console with Fresh heartbeat: starts a new turn on the parked Console invocation.
    // - If observed owner has Unknown heartbeat: refuses takeover (may park durably in queue without starting a second owner).
    for key in InputKey::ALL {
        if (state.accepted_keys & key.bit()) != 0 {
            continue;
        }
        if state.active_turn_running()
            && matches!(
                state.heartbeat,
                HeartbeatFreshness::Fresh | HeartbeatFreshness::Stale
            )
            && state.pending_steer.is_none()
        {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.pending_steer = Some(key);
            out.push((Action::SendAuto(key), next));
        } else if state.helm
            == (HelmActor::Running {
                turn: TurnActivity::Idle,
            })
            && state.heartbeat == HeartbeatFreshness::Fresh
            && state.queued_follow_up.is_none()
        {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.helm = HelmActor::Running {
                turn: TurnActivity::Active,
            };
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            out.push((Action::SendAuto(key), next));
        } else if state.observed_owner == ObservedOwner::None
            && state.machine_lock == MachineLock::Free
            && state.queued_follow_up.is_none()
        {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.console = ConsoleActor::Running {
                turn: TurnActivity::Active,
            };
            next.console_live_count = next.console_live_count.saturating_add(1);
            next.machine_lock = MachineLock::HeldByConsole;
            next.observed_owner = ObservedOwner::Console;
            next.heartbeat = HeartbeatFreshness::Fresh;
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            if fault.overwrite_helm_perm_on_console_start {
                next.session_helm_perm = HelmPermRecord::OverwrittenByConsoleBypass;
            }
            witnesses.saw_auto_started_console_turn = true;
            out.push((Action::SendAuto(key), next));
        } else if state.console == ConsoleActor::Parked
            && state.heartbeat == HeartbeatFreshness::Fresh
            && state.queued_follow_up.is_none()
        {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.console = ConsoleActor::Running {
                turn: TurnActivity::Active,
            };
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            out.push((Action::SendAuto(key), next));
        } else if state.heartbeat == HeartbeatFreshness::Unknown && state.queued_follow_up.is_none()
        {
            // Under Unknown heartbeat, SendAuto never starts a second live owner;
            // it either rejects or durably queues until LockProbeResolve/Reconnect.
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.queued_follow_up = Some(key);
            out.push((Action::SendAuto(key), next));
        }
    }

    // --- SendFollowUp(key) ---
    // Explicit `intent = follow_up`: NEVER enters `pending_steer`! Always queues
    // durably to drain only after `TurnEnded` (unless Fault 2 is injected).
    for key in InputKey::ALL {
        if (state.accepted_keys & key.bit()) != 0 {
            continue;
        }
        if fault.allow_follow_up_mid_turn_steer
            && state.active_turn_running()
            && state.pending_steer.is_none()
        {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.follow_up_keys |= key.bit();
            next.pending_steer = Some(key);
            out.push((Action::SendFollowUp(key), next));
        } else if state.queued_follow_up.is_none() {
            let mut next = *state;
            next.accepted_keys |= key.bit();
            next.follow_up_keys |= key.bit();
            next.queued_follow_up = Some(key);
            out.push((Action::SendFollowUp(key), next));
        }
    }

    // Also allow an idle Helm actor (with Fresh heartbeat) to drain a queued follow-up
    // at a turn boundary (`TurnActivity::Idle`).
    if let Some(key) = state.queued_follow_up {
        if state.helm
            == (HelmActor::Running {
                turn: TurnActivity::Idle,
            })
            && state.heartbeat == HeartbeatFreshness::Fresh
            && state.machine_lock == MachineLock::HeldByHelm
        {
            let mut next = *state;
            next.queued_follow_up = None;
            next.helm = HelmActor::Running {
                turn: TurnActivity::Active,
            };
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            if (state.follow_up_keys & key.bit()) != 0 {
                witnesses.saw_follow_up_drained_after_turn_end = true;
            }
            out.push((Action::HelmTurnDrain(key), next));
        }
    }

    // --- SteerPointReached ---
    // Only consumes `pending_steer` during an active turn; `queued_follow_up` is
    // untouched until `TurnEnded`.
    if state.active_turn_running() {
        if let Some(key) = state.pending_steer {
            let mut next = *state;
            next.pending_steer = None;
            next.delivered_mid_turn |= key.bit();
            if (state.follow_up_keys & key.bit()) == 0 {
                witnesses.saw_auto_steered_mid_turn = true;
            }
            out.push((Action::SteerPointReached, next));
        }
    }

    // --- TurnEnded ---
    // Active turn finishes. Any unconsumed steer (`turn_ended`) falls back to
    // durable `queued_follow_up` if that slot is free (matching the delivery contract).
    if state.active_turn_running() {
        let mut next = *state;
        if let HelmActor::Running {
            turn: TurnActivity::Active,
        } = next.helm
        {
            next.helm = HelmActor::Running {
                turn: TurnActivity::Idle,
            };
        }
        if let ConsoleActor::Running {
            turn: TurnActivity::Active,
        } = next.console
        {
            next.console = ConsoleActor::Running {
                turn: TurnActivity::Idle,
            };
        }
        if let Some(unconsumed_steer) = next.pending_steer.take() {
            if next.queued_follow_up.is_none() {
                next.queued_follow_up = Some(unconsumed_steer);
                witnesses.saw_unconsumed_steer_fallback_on_turn_end = true;
            }
        }
        out.push((Action::TurnEnded, next));
    }

    // --- DuplicateDelivery(key) ---
    // Network retry / duplicate replay of an already-accepted idempotency key.
    // Under the verified protocol, `catalogd` deduplicates on `client_request_id`
    // and returns the existing receipt/turn as a no-op.
    for key in InputKey::ALL {
        if (state.accepted_keys & key.bit()) == 0 {
            continue;
        }
        if fault.ignore_idempotency_on_duplicate
            && state.observed_owner == ObservedOwner::None
            && state.machine_lock == MachineLock::Free
        {
            let mut next = *state;
            next.console = ConsoleActor::Running {
                turn: TurnActivity::Active,
            };
            next.console_live_count = next.console_live_count.saturating_add(1);
            next.machine_lock = MachineLock::HeldByConsole;
            next.observed_owner = ObservedOwner::Console;
            next.heartbeat = HeartbeatFreshness::Fresh;
            next.turns_started_for_key[key.idx()] =
                next.turns_started_for_key[key.idx()].saturating_add(1);
            out.push((Action::DuplicateDelivery(key), next));
        } else {
            witnesses.saw_duplicate_absorbed = true;
            out.push((Action::DuplicateDelivery(key), *state));
        }
    }

    out
}

fn reconstruct_trace(
    parents: &HashMap<ProtocolState, (ProtocolState, Action)>,
    mut current: ProtocolState,
) -> Vec<Action> {
    let mut trace = Vec::new();
    while let Some((prev, action)) = parents.get(&current) {
        trace.push(*action);
        current = *prev;
    }
    trace.reverse();
    trace
}

/// Exhaustive BFS model check across every reachable protocol state.
/// Returns `Ok(CheckReport)` if all safety + liveness invariants hold, or
/// `Err(Violation)` containing the shortest BFS counterexample trace.
fn run_model_check(fault: FaultInjection) -> Result<CheckReport, Violation> {
    let initial = ProtocolState::initial();
    let mut visited: HashSet<ProtocolState> = HashSet::new();
    let mut parents: HashMap<ProtocolState, (ProtocolState, Action)> = HashMap::new();
    let mut reverse_edges: HashMap<ProtocolState, Vec<ProtocolState>> = HashMap::new();
    let mut queue: VecDeque<ProtocolState> = VecDeque::new();
    let mut witnesses = CoverageWitnesses::default();
    let mut transitions_explored = 0usize;

    visited.insert(initial);
    queue.push_back(initial);

    while let Some(state) = queue.pop_front() {
        if let Some((invariant, detail)) = check_invariants(&state) {
            let trace = reconstruct_trace(&parents, state);
            return Err(Violation {
                invariant,
                detail,
                state,
                trace,
            });
        }

        // Record non-vacuity coverage witnesses.
        if matches!(
            state.helm,
            HelmActor::Running {
                turn: TurnActivity::Active
            }
        ) {
            witnesses.saw_helm_active = true;
        }
        if matches!(
            state.console,
            ConsoleActor::Running {
                turn: TurnActivity::Active
            }
        ) {
            witnesses.saw_console_active = true;
        }
        if state.console == ConsoleActor::Parked {
            witnesses.saw_console_parked = true;
        }
        if state.console == ConsoleActor::Ending {
            witnesses.saw_console_ending = true;
        }
        if state.heartbeat == HeartbeatFreshness::Unknown && state.live_owner_count() == 1 {
            witnesses.saw_unknown_with_live_owner = true;
        }
        if state.is_crashed_or_stale_exited() {
            witnesses.saw_owner_crash_orphan = true;
        }

        for (action, next) in next_states(&state, fault, &mut witnesses) {
            transitions_explored += 1;
            reverse_edges.entry(next).or_default().push(state);
            if visited.insert(next) {
                parents.insert(next, (state, action));
                queue.push_back(next);
            }
        }
    }

    // 5. Deadlock / livelock freedom & clean recovery:
    //    Compute backward reachability from all clean-idle-ownership states and
    //    verify EVERY reachable state (in particular every crashed/stale state)
    //    has a finite path back to clean idle ownership.
    let mut can_recover: HashSet<ProtocolState> = HashSet::new();
    let mut rev_queue: VecDeque<ProtocolState> = VecDeque::new();
    for &state in &visited {
        if state.is_clean_idle_ownership() {
            can_recover.insert(state);
            rev_queue.push_back(state);
        }
    }
    while let Some(target) = rev_queue.pop_front() {
        if let Some(preds) = reverse_edges.get(&target) {
            for &pred in preds {
                if can_recover.insert(pred) {
                    rev_queue.push_back(pred);
                }
            }
        }
    }

    let mut crashed_or_stale_verified = 0usize;
    for &state in &visited {
        if !can_recover.contains(&state) {
            let trace = reconstruct_trace(&parents, state);
            return Err(Violation {
                invariant: "deadlock_and_recovery_freedom",
                detail: "no finite path from this reachable state back to clean idle ownership"
                    .to_string(),
                state,
                trace,
            });
        }
        if state.is_crashed_or_stale_exited() {
            crashed_or_stale_verified += 1;
        }
    }

    Ok(CheckReport {
        states_explored: visited.len(),
        transitions_explored,
        crashed_or_stale_states_verified_recoverable: crashed_or_stale_verified,
        witnesses,
    })
}

#[test]
fn ownership_model_exhaustive_verification_holds_for_all_reachable_states() {
    let report = run_model_check(FaultInjection::default())
        .unwrap_or_else(|violation| panic!("{violation}"));

    println!(
        "ownership_model_check: explored {} states, {} transitions, {} crashed/stale states verified recoverable",
        report.states_explored,
        report.transitions_explored,
        report.crashed_or_stale_states_verified_recoverable
    );

    assert!(
        report.states_explored >= 100,
        "state space unexpectedly tiny: {}",
        report.states_explored
    );
    assert!(
        report.crashed_or_stale_states_verified_recoverable > 0,
        "must explore crashed/stale recovery states"
    );

    // Non-vacuity assertions: prove every modeled protocol path was actually exercised.
    let w = &report.witnesses;
    assert!(w.saw_helm_active, "never reached active Helm turn");
    assert!(w.saw_console_active, "never reached active Console turn");
    assert!(
        w.saw_console_parked,
        "never reached parked Console invocation"
    );
    assert!(
        w.saw_console_ending,
        "never reached ending Console invocation"
    );
    assert!(
        w.saw_unconsumed_steer_fallback_on_turn_end,
        "never reached unconsumed steer fallback on TurnEnded"
    );
    assert!(
        w.saw_unknown_with_live_owner,
        "never reached Unknown heartbeat while real owner is still live"
    );
    assert!(
        w.saw_owner_crash_orphan,
        "never reached crashed owner with stale/open catalog observation"
    );
    assert!(
        w.saw_auto_steered_mid_turn,
        "SendAuto never steered an active turn at a steer point"
    );
    assert!(
        w.saw_auto_started_console_turn,
        "SendAuto never started a new Console turn when idle and unlocked"
    );
    assert!(
        w.saw_follow_up_drained_after_turn_end,
        "SendFollowUp never drained after TurnEnded"
    );
    assert!(
        w.saw_duplicate_absorbed,
        "DuplicateDelivery was never exercised"
    );
    assert!(
        w.saw_reconnect_recovery,
        "Reconnect recovery was never exercised"
    );
}

#[test]
fn ownership_model_negative_control_catches_unknown_heartbeat_takeover_bug() {
    let violation = run_model_check(FaultInjection {
        allow_console_takeover_on_unknown_without_lock: true,
        ..FaultInjection::default()
    })
    .expect_err("buggy Unknown-heartbeat takeover must violate safety invariants");

    assert_eq!(violation.invariant, "single_execution_owner");
    assert!(
        violation.trace.contains(&Action::HelmStart)
            && violation.trace.contains(&Action::HeartbeatExpire)
            && violation
                .trace
                .iter()
                .any(|action| matches!(action, Action::ConsoleTurnStart(_))),
        "unexpected counterexample trace:\n{violation}"
    );
}

#[test]
fn ownership_model_negative_control_catches_follow_up_mid_turn_injection_bug() {
    let violation = run_model_check(FaultInjection {
        allow_follow_up_mid_turn_steer: true,
        ..FaultInjection::default()
    })
    .expect_err("buggy follow_up steer injection must violate input delivery contract");

    assert_eq!(violation.invariant, "input_delivery_contract");
    assert!(
        violation
            .trace
            .iter()
            .any(|action| matches!(action, Action::SendFollowUp(_))),
        "unexpected counterexample trace:\n{violation}"
    );
}

#[test]
fn ownership_model_negative_control_catches_console_helm_permission_bleed_bug() {
    let violation = run_model_check(FaultInjection {
        overwrite_helm_perm_on_console_start: true,
        ..FaultInjection::default()
    })
    .expect_err("buggy Console permission overwrite must violate permission isolation");

    assert_eq!(violation.invariant, "permission_isolation");
}

#[test]
fn ownership_model_negative_control_catches_duplicate_delivery_bug() {
    let violation = run_model_check(FaultInjection {
        ignore_idempotency_on_duplicate: true,
        ..FaultInjection::default()
    })
    .expect_err("buggy duplicate replay must violate idempotency contract");

    assert_eq!(violation.invariant, "input_delivery_contract");
    assert!(
        violation
            .trace
            .iter()
            .any(|action| matches!(action, Action::DuplicateDelivery(_))),
        "unexpected counterexample trace:\n{violation}"
    );
}

#[test]
fn ownership_model_negative_control_catches_heartbeat_expiry_clearing_owner_bug() {
    let violation = run_model_check(FaultInjection {
        expire_heartbeat_clears_owner: true,
        ..FaultInjection::default()
    })
    .expect_err("buggy heartbeat expiry clearing observed owner must violate ownership horizon");

    assert_eq!(violation.invariant, "ownership_horizon_soundness");
    assert!(
        violation.trace.contains(&Action::HeartbeatExpire),
        "unexpected counterexample trace:\n{violation}"
    );
}
