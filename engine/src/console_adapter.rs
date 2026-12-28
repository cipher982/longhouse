//! Helpers shared by the Console (headless, UI-driven) provider adapters.
//!
//! `claude_print`, `cursor_print`, `pi_print`, `antigravity_acp` and
//! `opencode_run` all drive a provider CLI that writes JSONL to a file, watch
//! that file grow, and settle a turn claim when the process goes away. Each
//! carried its own copy of the pieces below: five of the liveness check, five
//! of the process-group teardown differing only in a log prefix, five stderr
//! tails, and three file readers.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;

use crate::process_identity::ProcessFact;
use crate::turn_claims::TurnClaim;

/// How much of a provider's stderr rides along on a terminal event.
const STDERR_TAIL_LINES: usize = 40;

/// How a Console steer landed, reported on the `session.turn.steer` result.
///
/// Providers whose steer is refused when the turn already ended (Codex
/// `expectedTurnId`, the Pi/OMP RPC, Claude's hook) can only ever report
/// `Steered`. OpenCode's one prompt endpoint cannot refuse: posted after the
/// turn ended it starts a turn of its own, so that adapter says which happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleSteerOutcome {
    /// The text entered the running turn; the session never went idle.
    Steered,
    /// The turn had ended: the text started a new turn instead.
    StartedNewTurn,
}

impl ConsoleSteerOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steered => "steered",
            Self::StartedNewTurn => "started_new_turn",
        }
    }
}

/// What the process inventory says about the worker behind a turn claim.
///
/// `Unknown` is the reason this is not a `bool`. A terminal is an actuator: it
/// settles the console FIFO and dispatches the next queued turn, and the
/// monitor loops SIGTERM/SIGKILL the process group on the way there. A `ps`
/// that failed to run, timed out, or returned an incoherent scan is missing
/// evidence, not proof of death, and must not drive either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimLiveness {
    /// The recorded pid is running and its start time still matches the claim.
    Live,
    /// The recorded pid is gone, or now belongs to a different process.
    Gone,
    /// The inventory could not be read. Retain whatever was last observed.
    Unknown,
}

/// Classify a claim against an already-collected inventory. `None` is what
/// `process_identity::try_collect_process_facts_by_pid` returns for a failed
/// scan, and it maps to `Unknown`.
pub fn claim_liveness(
    claim: &TurnClaim,
    inventory: Option<&HashMap<u32, ProcessFact>>,
) -> ClaimLiveness {
    if let Some(liveness) = claim_boot_liveness(claim) {
        return liveness;
    }
    let Some(inventory) = inventory else {
        return ClaimLiveness::Unknown;
    };
    claim_liveness_by_start(claim, |pid| {
        inventory.get(&pid).map(|fact| fact.lstart.as_str())
    })
}

fn claim_boot_liveness(claim: &TurnClaim) -> Option<ClaimLiveness> {
    let Some(recorded) = claim.boot_id.as_deref() else {
        return Some(ClaimLiveness::Unknown);
    };
    match crate::heartbeat::machine_boot_id().as_deref() {
        Some(current) if current == recorded => None,
        Some(_) => Some(ClaimLiveness::Gone),
        None => Some(ClaimLiveness::Unknown),
    }
}

/// `claim_liveness` over a lookup of each live pid's `ps lstart` text,
/// `None` for a pid that is not running. Liveness reads nothing else.
fn claim_liveness_by_start<'a>(
    claim: &TurnClaim,
    start_of: impl Fn(u32) -> Option<&'a str>,
) -> ClaimLiveness {
    let Some(pid) = claim.pid else {
        // A spawned claim without a pid has no provider process to recover.
        return ClaimLiveness::Gone;
    };
    if claim.owned_processes.iter().any(|owned| {
        start_of(owned.pid)
            .zip(owned.process_start_time.as_deref())
            .is_some_and(|(live, recorded)| live == recorded)
    }) {
        return ClaimLiveness::Live;
    }
    let Some(live_start) = start_of(pid) else {
        // A readable full inventory proves that the recorded PID is gone even
        // when the spawn-time birth probe was unavailable.
        return ClaimLiveness::Gone;
    };
    let Some(expected) = claim.process_start_time.as_deref() else {
        // The PID is present, but without its birth identity we cannot prove
        // that it still belongs to this turn.
        return ClaimLiveness::Unknown;
    };
    if live_start == expected {
        ClaimLiveness::Live
    } else {
        ClaimLiveness::Gone
    }
}

/// How long a steer that reaches a Console turn before the turn can take one
/// waits for it. The host serves a turn as running from the moment its launch
/// is acknowledged, while the provider is still starting and before its first
/// model call; a steer sent then is for this turn, so the adapter waits for the
/// turn to open instead of refusing it. On a loaded machine OpenCode took over
/// 8 s to boot its server and record the prompt. The host waits 45 s for a
/// steer reply (CONSOLE_STEER_REPLY_TIMEOUT_SECONDS in
/// server/zerg/services/console_turns.py), and an adapter may still spend a
/// few seconds delivering after this wait.
pub const STEER_START_GRACE: std::time::Duration = std::time::Duration::from_secs(25);

/// How long a steer waits for a run this machine has no claim for at all. The
/// host sends the turn start before the steer and the engine claims a run
/// within milliseconds of receiving it, so a run still unknown after this is
/// not coming.
const STEER_CLAIM_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// [`STEER_CLAIM_GRACE`], unless a test shortened its waits.
pub fn steer_claim_grace() -> std::time::Duration {
    crate::control_wait::control_wait(STEER_CLAIM_GRACE)
}

/// Run a Console adapter's steer, retrying its `turn_not_steerable` refusal
/// while this machine has not yet claimed or spawned `run_id` (the turn start
/// and the steer are separate commands, and the host acts on the turn as soon
/// as it is sent). Adapters refuse an unspawned run before any side effect, so
/// a retry never delivers twice. Once the run is spawned or settled, the
/// adapter's answer stands.
pub async fn steer_once_started<T, F, Fut>(
    run_id: &str,
    mut attempt: F,
) -> std::result::Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, String>>,
{
    let started = std::time::Instant::now();
    loop {
        match attempt().await {
            Err(reason)
                if reason == "turn_not_steerable" && run_not_started(run_id, started.elapsed()) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            other => return other,
        }
    }
}

/// Whether a steer `waited` into its wait should keep waiting for `run_id`:
/// not claimed here yet (within `STEER_CLAIM_GRACE`), or claimed and not yet
/// spawned (within `STEER_START_GRACE`).
fn run_not_started(run_id: &str, waited: std::time::Duration) -> bool {
    match crate::turn_claims::default_registry().and_then(|registry| registry.peek(run_id)) {
        Ok(None) => waited < steer_claim_grace(),
        Ok(Some(claim)) => {
            claim.state == "claimed" && claim.terminal_event.is_none() && waited < STEER_START_GRACE
        }
        Err(_) => false,
    }
}

/// Classify a single claim against the start times of its own processes.
///
/// Console monitors call this every 100 ms, and a claim records every child
/// its turn ever spawned (256 on a long OMP turn). Start times for all of
/// them come from one process-table read; a per-pid argv probe of each, or a
/// whole-machine argv scan, was the engine's largest cost.
pub fn claim_process_liveness(claim: &TurnClaim) -> ClaimLiveness {
    if let Some(liveness) = claim_boot_liveness(claim) {
        return liveness;
    }
    let pids: Vec<u32> = claim
        .owned_processes
        .iter()
        .map(|owned| owned.pid)
        .chain(claim.pid)
        .collect();
    let Some(starts) = crate::process_identity::try_collect_process_start_keys(&pids) else {
        return ClaimLiveness::Unknown;
    };
    claim_liveness_by_start(claim, |pid| starts.get(&pid).map(String::as_str))
}

/// Whether a live member's boot, PID, and start time prove this process group
/// still belongs to the recorded Console invocation.
pub fn claim_owns_live_process_group(claim: &TurnClaim) -> bool {
    if !claim.process_group_is_from_this_boot() {
        return false;
    }
    crate::process_identity::try_collect_process_facts_by_pid()
        .is_some_and(|inventory| claim.has_live_group_identity(&inventory))
}

/// Read whatever a provider appended to its JSONL file since `offset`, and
/// return the complete lines that are now available. Partial trailing bytes
/// stay in `pending` for the next call.
pub fn read_growth(path: &Path, offset: &mut u64, pending: &mut Vec<u8>) -> Result<Vec<Vec<u8>>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    *offset += bytes.len() as u64;
    // `pending` never holds a newline, so only the new bytes are searched, and
    // the buffer moves once per read rather than once per line.
    let Some(last) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        pending.extend(bytes);
        return Ok(Vec::new());
    };
    let rest = bytes.split_off(last + 1);
    bytes.truncate(last);
    let mut complete = std::mem::replace(pending, rest);
    complete.append(&mut bytes);
    Ok(complete
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// The last few lines of a provider's stderr, for attaching to a terminal.
pub fn stderr_tail(path: &Path) -> Option<String> {
    // Persistent workers can accumulate a large log across many turns.
    const LIMIT: u64 = 64 * 1024;
    let mut file = File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(LIMIT);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text
        .lines()
        .rev()
        .take(STDERR_TAIL_LINES)
        .collect::<VecDeque<_>>();
    lines.make_contiguous().reverse();
    let value = lines.into_iter().collect::<Vec<_>>().join("\n");
    (!value.is_empty()).then_some(value)
}

/// Re-check whether a claim is still eligible to be settled as `Gone` after
/// an initial liveness scan. Prevents a periodic recovery pass from falsely
/// failing a turn that was just claimed/started or already settled in this
/// process.
pub fn recovery_claim_still_unowned_for_settlement(
    registry: &crate::turn_claims::TurnClaimRegistry,
    claim: &TurnClaim,
) -> bool {
    if crate::turn_claims::monitor_is_active(&claim.run_id) {
        return false;
    }
    if claim
        .launch_id
        .as_deref()
        .is_some_and(|id| crate::console_lifecycle::lookup_launch(id).is_some())
    {
        return false;
    }
    match registry.peek(&claim.run_id) {
        Ok(Some(fresh)) => {
            if fresh.state == "terminal" && fresh.invocation_state.as_deref() != Some("parked") {
                return false;
            }
            fresh.state == claim.state && fresh.pid == claim.pid
        }
        Ok(None) | Err(_) => false,
    }
}

/// Shut down a Console turn's process group, reporting whether the group is
/// proven gone (`true`) or a running member outlived SIGKILL (`false`).
/// `shutdown_group` polls for group exit rather than assuming a fixed grace
/// window, which is how orphans used to get left behind: a child in
/// uninterruptible I/O outlives an ad-hoc SIGTERM/sleep/SIGKILL and nobody
/// finds out. `tag` is the adapter's log prefix, e.g. `claude-print`.
#[must_use = "preserve the ConversationLock owner record if cleanup leaves survivors"]
pub async fn cleanup_process_group(tag: &str, process_group_id: Option<i32>) -> bool {
    let Some(pgid) = process_group_id else {
        return true;
    };
    let outcome =
        crate::process_group::shutdown_group(pgid, crate::process_group::DEFAULT_GRACE).await;
    // Survived can also mean `ps` was unavailable; only a group with a running
    // member was really left running.
    if !outcome.is_gone() && crate::process_group::running_member_off_runtime(pgid).await {
        eprintln!("[{tag}] process group {pgid} survived SIGKILL and was left running");
        return false;
    }
    true
}

/// Serializes tests that point the process-global `LONGHOUSE_HOME` at their
/// own temp dir.
///
/// The Console adapters resolve the turn-claim registry, the agent dir, and
/// the transcript-wake socket from that variable at use time, so two tests
/// setting it concurrently make each other read the wrong tree. Each adapter
/// used to guard (or not guard) that on its own, which meant `pi_print`'s
/// daemon tests raced `cursor_print`'s process-group test. One lock for all of
/// them; no test holds a second lock while holding this one.
#[cfg(test)]
pub fn longhouse_home_test_guard() -> std::sync::MutexGuard<'static, ()> {
    agent_state_guard()
}

#[cfg(test)]
pub use crate::agent_state_guard::agent_state_guard;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_is_bounded_even_for_a_single_long_line() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), format!("{}\nlast", "x".repeat(100_000))).unwrap();
        let tail = stderr_tail(file.path()).unwrap();
        assert!(tail.ends_with("last"));
        assert!(tail.len() <= 64 * 1024);
    }

    /// A steer for a run this machine has not spawned yet is retried until it
    /// is taken; once the run is settled (or spawned), the adapter's refusal
    /// stands at once.
    #[test]
    fn a_steer_is_retried_only_while_its_run_has_not_started_here() {
        let _guard = longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let refused = || "turn_not_steerable".to_string();
            let unknown = uuid::Uuid::new_v4().to_string();
            let mut attempts = 0;
            let outcome = runtime.block_on(steer_once_started(&unknown, || {
                attempts += 1;
                let result = if attempts < 3 { Err(refused()) } else { Ok(()) };
                async move { result }
            }));
            assert_eq!((outcome, attempts), (Ok(()), 3));

            let registry = crate::turn_claims::default_registry().unwrap();
            let settled = uuid::Uuid::new_v4().to_string();
            let (session_id, thread_id) = (
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            );
            registry
                .claim(&settled, &session_id, &thread_id, None, None, "pi")
                .unwrap();
            registry
                .mark_terminal(&settled, "run_completed", None)
                .unwrap();
            let mut attempts = 0;
            let outcome = runtime.block_on(steer_once_started(&settled, || {
                attempts += 1;
                async { Err::<(), _>(refused()) }
            }));
            assert_eq!((outcome, attempts), (Err(refused()), 1));
        });
    }

    fn spawned_claim(pid: Option<u32>, start: Option<&str>) -> TurnClaim {
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let run_id = "99999999-9999-4999-8999-999999999999";
        registry
            .claim(
                run_id,
                "11111111-1111-4111-8111-111111111111",
                "44444444-4444-4444-8444-444444444444",
                Some("55555555-5555-4555-8555-555555555555"),
                None,
                "claude",
            )
            .unwrap();
        registry
            .mark_spawned(
                run_id,
                pid,
                Some(4242),
                start.map(str::to_string),
                "claude_print",
                serde_json::json!({}),
            )
            .unwrap();
        registry.read(run_id).unwrap()
    }

    fn fact(lstart: &str) -> ProcessFact {
        ProcessFact {
            pid: 4242,
            tty: "??".to_string(),
            stat: "S".to_string(),
            lstart: lstart.to_string(),
            command: "claude".to_string(),
            start_time: None,
        }
    }

    /// The regression this enum exists for: an unreadable `ps` used to come
    /// back as `false` from a boolean helper, which the monitor loops read as
    /// "the provider died" and answered with SIGKILL plus a terminal event.
    #[test]
    fn an_unreadable_inventory_is_unknown_not_gone() {
        let claim = spawned_claim(Some(4242), Some("Mon Jan  1 00:00:00 2024"));
        assert_eq!(claim_liveness(&claim, None), ClaimLiveness::Unknown);
    }

    #[test]
    fn matching_start_time_is_live_and_a_changed_one_is_gone() {
        let claim = spawned_claim(Some(4242), Some("Mon Jan  1 00:00:00 2024"));
        let mut inventory = HashMap::new();
        inventory.insert(4242, fact("Mon Jan  1 00:00:00 2024"));
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Live
        );

        inventory.insert(4242, fact("Tue Jan  2 00:00:00 2024"));
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Gone
        );

        inventory.remove(&4242);
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Gone
        );
    }
    #[test]
    fn a_reused_pid_from_another_boot_is_not_adopted() {
        let mut claim = spawned_claim(Some(4242), Some("Mon Jan  1 00:00:00 2024"));
        claim.boot_id = Some("previous-boot".to_string());
        let mut inventory = HashMap::new();
        inventory.insert(4242, fact("Mon Jan  1 00:00:00 2024"));

        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Gone
        );
    }

    #[test]
    fn a_pid_without_birth_identity_is_gone_when_absent_and_unknown_when_present() {
        let claim = spawned_claim(Some(4242), None);
        let inventory = HashMap::new();
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Gone
        );

        let mut inventory = HashMap::new();
        inventory.insert(4242, fact("Mon Jan  1 00:00:00 2024"));
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Unknown
        );
    }

    #[test]
    fn a_claim_without_process_identity_is_gone_against_a_readable_inventory() {
        let claim = spawned_claim(None, None);
        let inventory = HashMap::new();
        assert_eq!(
            claim_liveness(&claim, Some(&inventory)),
            ClaimLiveness::Gone
        );
        // ...but still unknown when there is no inventory to check it against.
        assert_eq!(claim_liveness(&claim, None), ClaimLiveness::Unknown);
    }
}
