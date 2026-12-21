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
    let Ok(claims) =
        crate::turn_claims::default_registry().and_then(|registry| registry.list_nonterminal())
    else {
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
                || claims
                    .iter()
                    .any(|claim| claim.session_id == owner.session_id)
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
        let Ok(claims) =
            crate::turn_claims::default_registry().and_then(|registry| registry.list_nonterminal())
        else {
            continue;
        };
        if claims
            .iter()
            .any(|claim| claim.session_id == item.session_id)
        {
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
}
