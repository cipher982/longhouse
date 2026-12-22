//! Reap a provider only when its launch record proves exactly which process
//! was left behind. A missing session, a command line or a failed scan by
//! itself is never evidence of ownership.

use crate::conversation_lock::ExecutionOwner;
use crate::process_identity::ProcessFact;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

// Give the Machine Agent time to recover durable invocations after a restart.
// The next complete scan must independently confirm the same orphan.
pub const ORPHAN_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrphanProcess {
    path: PathBuf,
    generation: String,
    pid: u32,
    session_id: String,
}

fn supervisor_gone(owner: &ExecutionOwner) -> bool {
    let Ok(pid) = i32::try_from(owner.supervisor) else {
        return false;
    };
    if pid <= 1 || owner.detached {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == -1 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    crate::process_identity::try_collect_process_start_keys(&[owner.supervisor])
        .and_then(|mut keys| keys.remove(&owner.supervisor))
        .is_some_and(|start| start != owner.supervisor_start)
}

fn orphan_group(owner: &ExecutionOwner, fact: &ProcessFact) -> Option<i32> {
    let group = owner.group?;
    (owner.pid == fact.pid
        && group > 1
        && !fact.stat.contains('+')
        && !fact.stat.contains('Z')
        && owner.is_alive()
        && supervisor_gone(owner)
        && crate::process_group::leader_group_for(owner.pid) == Some(group))
    .then_some(group)
}

/// Active (non-terminal) session claims and live parked Console invocations
/// tracked by durable turn claims.
///
/// Only the newest claim per `launch_id` counts as parked, and it protects
/// only the exact `(session_id, pid, start, boot)` process it describes so
/// historical parked claims from earlier turns never shield later orphans.
struct ProtectedClaims {
    nonterminal_sessions: HashSet<String>,
    parked_owners: HashSet<(String, u32, String, String)>,
}

impl ProtectedClaims {
    fn load() -> anyhow::Result<Self> {
        let claims = crate::turn_claims::default_registry()?.list_all()?;
        let mut nonterminal_sessions = HashSet::new();
        let mut parked_owners = HashSet::new();
        let mut seen_launches = HashSet::new();
        for claim in claims.into_iter().rev() {
            if !matches!(claim.state.as_str(), "terminal" | "failed") {
                nonterminal_sessions.insert(claim.session_id.clone());
            }
            let launch_key = claim
                .launch_id
                .clone()
                .unwrap_or_else(|| claim.run_id.clone());
            if seen_launches.insert(launch_key)
                && claim.invocation_state.as_deref() == Some("parked")
            {
                if let (Some(pid), Some(start), Some(boot)) = (
                    claim.pid,
                    claim.process_start_time.clone(),
                    claim.boot_id.clone(),
                ) {
                    parked_owners.insert((claim.session_id, pid, start, boot));
                }
            }
        }
        Ok(Self {
            nonterminal_sessions,
            parked_owners,
        })
    }

    fn protects(&self, owner: &ExecutionOwner) -> bool {
        self.nonterminal_sessions.contains(&owner.session_id)
            || self.parked_owners.contains(&(
                owner.session_id.clone(),
                owner.pid,
                owner.start.clone(),
                owner.boot.clone(),
            ))
    }
}

pub fn find_orphan_processes(
    home: &Path,
    facts: &HashMap<u32, ProcessFact>,
    retained: &HashSet<String>,
    now: DateTime<Utc>,
    grace: Duration,
) -> Vec<OrphanProcess> {
    let mut candidates = Vec::new();
    let root = home.join("managed-local/conversation-locks/owners");
    let Ok(providers) = std::fs::read_dir(root) else {
        return candidates;
    };
    let Ok(protected) = ProtectedClaims::load() else {
        return candidates;
    };
    for provider in providers.flatten() {
        let Ok(entries) = std::fs::read_dir(provider.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let Some(owner) = ExecutionOwner::read(&path) else {
                continue;
            };
            owner.prune_if_dead(&path);
            let Some(fact) = facts.get(&owner.pid) else {
                continue;
            };
            if retained.contains(&owner.session_id)
                || protected.protects(&owner)
                || !fact.start_time.is_some_and(|start| {
                    now.signed_duration_since(start)
                        .to_std()
                        .is_ok_and(|age| age >= grace)
                })
                || orphan_group(&owner, fact).is_none()
            {
                continue;
            }
            candidates.push(OrphanProcess {
                path,
                generation: owner.generation,
                pid: owner.pid,
                session_id: owner.session_id,
            });
        }
    }
    candidates
}

pub async fn reconcile(orphans: &[OrphanProcess]) {
    // An incomplete full scan also calls us with an empty set, breaking
    // the sequence. An intervening owner change creates a new generation.
    static PREVIOUS: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    let previous = std::mem::replace(
        &mut *PREVIOUS.lock().unwrap_or_else(|err| err.into_inner()),
        orphans.iter().map(|item| item.generation.clone()).collect(),
    );
    for item in orphans
        .iter()
        .filter(|item| previous.contains(&item.generation))
    {
        let Some(owner) = ExecutionOwner::read(&item.path) else {
            continue;
        };
        if owner.generation != item.generation
            || owner.session_id != item.session_id
            || owner.pid != item.pid
        {
            continue;
        }
        let Ok(protected) = ProtectedClaims::load() else {
            continue;
        };
        if protected.protects(&owner) {
            continue;
        }
        let Some(fact) = crate::process_identity::try_collect_process_fact(item.pid) else {
            continue;
        };
        let Some(group) = orphan_group(&owner, &fact) else {
            continue;
        };
        let result =
            crate::process_group::shutdown_group(group, crate::process_group::DEFAULT_GRACE).await;
        tracing::warn!(pid=item.pid,session_id=%item.session_id,?result,"Reaped orphaned managed provider group");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_exact_orphan_group_can_be_stopped() {
        use std::os::unix::process::CommandExt;
        let _guard = crate::agent_state_guard::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("20")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut lock = crate::conversation_lock::ConversationLock::acquire(
            home.path(),
            "test",
            "session",
            None,
        )
        .unwrap();
        lock.publish_owner("run", pid).unwrap();
        let path = home.path().join(format!(
            "managed-local/conversation-locks/owners/test/{pid}.json"
        ));
        let mut owner = ExecutionOwner::read(&path).unwrap();
        let mut fact = crate::process_identity::try_collect_process_fact(pid).unwrap();
        fact.stat = "S".into();
        assert_eq!(orphan_group(&owner, &fact), None);
        owner.supervisor_start = "a previous process".into();
        assert_eq!(orphan_group(&owner, &fact), Some(pid as i32));
        fact.stat = "S+".into();
        assert_eq!(orphan_group(&owner, &fact), None);
        fact.stat = "S".into();
        owner.detached = true;
        assert_eq!(orphan_group(&owner, &fact), None);
        owner.detached = false;
        owner.boot = "old".into();
        assert_eq!(orphan_group(&owner, &fact), None);
        owner.boot = crate::process_identity::machine_boot_id().unwrap();
        owner.start = "old".into();
        assert_eq!(orphan_group(&owner, &fact), None);
        let _ = child.kill();
        child.wait().unwrap();
    }

    #[test]
    fn parked_console_claim_is_protected_from_janitor() {
        use std::os::unix::process::CommandExt;
        let _guard = crate::agent_state_guard::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("LONGHOUSE_HOME");
        std::env::set_var("LONGHOUSE_HOME", home.path());

        let mut child = std::process::Command::new("sleep")
            .arg("20")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let session_id = uuid::Uuid::new_v4().to_string();
        let run_id = uuid::Uuid::new_v4().to_string();

        let mut lock = crate::conversation_lock::ConversationLock::acquire(
            home.path(),
            "claude",
            &session_id,
            None,
        )
        .unwrap();
        lock.publish_owner(&run_id, pid).unwrap();
        lock.handoff_for_restart();
        drop(lock);

        let path = home.path().join(format!(
            "managed-local/conversation-locks/owners/claude/{pid}.json"
        ));
        let mut owner = ExecutionOwner::read(&path).unwrap();
        owner.supervisor_start = "restarted-daemon".into();
        std::fs::write(&path, serde_json::to_vec(&owner).unwrap()).unwrap();

        let registry = crate::turn_claims::default_registry().unwrap();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let launch_id = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                pid as i32,
                Some(owner.start.clone()),
                "claude_print",
                &launch_id,
                None,
                "/tmp/stdout.jsonl",
                "/tmp/stderr.log",
                serde_json::json!({}),
            )
            .unwrap();
        registry
            .mark_terminal(&run_id, "run_completed", None)
            .unwrap();
        registry
            .record_invocation_state(&run_id, "parked", 1)
            .unwrap();

        let mut fact = crate::process_identity::try_collect_process_fact(pid).unwrap();
        fact.stat = "S".into();
        let mut facts = HashMap::new();
        facts.insert(pid, fact);

        let future = Utc::now() + chrono::Duration::seconds(120);
        let found =
            find_orphan_processes(home.path(), &facts, &HashSet::new(), future, ORPHAN_GRACE);
        assert!(
            found.is_empty(),
            "live parked Console process matching its newest launch claim must be protected"
        );

        // Once a later turn on the same launch closes, the older parked turn
        // claim must no longer shield the process.
        let run2 = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&run2, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run2,
                pid,
                pid as i32,
                Some(owner.start.clone()),
                "claude_print",
                &launch_id,
                None,
                "/tmp/stdout.jsonl",
                "/tmp/stderr.log",
                serde_json::json!({}),
            )
            .unwrap();
        registry
            .mark_terminal(&run2, "run_completed", None)
            .unwrap();
        registry
            .record_invocation_state(&run2, "closed", 0)
            .unwrap();
        let after_later_turn_closed =
            find_orphan_processes(home.path(), &facts, &HashSet::new(), future, ORPHAN_GRACE);
        assert_eq!(
            after_later_turn_closed.len(),
            1,
            "an earlier parked turn on a closed launch must not shield an orphan"
        );

        // Even an unclosed historical parked claim for a DIFFERENT (dead) PID
        // in the same session must not shield a later orphaned process.
        let old_run = uuid::Uuid::new_v4().to_string();
        let old_launch = uuid::Uuid::new_v4().to_string();
        registry
            .claim(&old_run, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &old_run,
                pid.saturating_add(9999),
                pid.saturating_add(9999) as i32,
                Some("Mon Jan  1 00:00:00 2020".into()),
                "claude_print",
                &old_launch,
                None,
                "/tmp/old.jsonl",
                "/tmp/old.log",
                serde_json::json!({}),
            )
            .unwrap();
        registry
            .mark_terminal(&old_run, "run_completed", None)
            .unwrap();
        registry
            .record_invocation_state(&old_run, "parked", 1)
            .unwrap();
        let with_historical_parked =
            find_orphan_processes(home.path(), &facts, &HashSet::new(), future, ORPHAN_GRACE);
        assert_eq!(
            with_historical_parked.len(),
            1,
            "a historical parked claim for another PID must not shield a newer orphan in the same session"
        );

        let _ = child.kill();
        child.wait().unwrap();
        if let Some(value) = previous {
            std::env::set_var("LONGHOUSE_HOME", value);
        } else {
            std::env::remove_var("LONGHOUSE_HOME");
        }
    }
}
