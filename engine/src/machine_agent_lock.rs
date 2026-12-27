//! One Machine Agent per Longhouse home.
//!
//! Two `longhouse-engine connect` processes on one home share one device id.
//! The Runtime Host keeps one control channel per device, so the two would
//! take it from each other and a steer could reach one engine while its
//! follow-up reaches the other; both would also ship and clean the same state.
//!
//! The daemon takes a non-blocking `flock` on `<home>/agent/machine-agent.lock`
//! before it touches anything. The kernel drops the lock with its holder, so a
//! file left by a crashed or killed agent never blocks a start: the next one
//! takes it over. The file records the holder's pid only to name it.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

#[cfg(unix)]
use crate::managed_bridge_scan::pid_alive;

pub const LOCK_FILE_NAME: &str = "machine-agent.lock";

/// An agent killed while it was starting a child leaves its lock with that child until the child execs, so the next
/// agent waits this long for a dead holder's lock instead of refusing to start in its name.
#[cfg(unix)]
const DEAD_HOLDER_GRACE: Duration = Duration::from_secs(2);

/// Held for the life of the daemon; dropping it lets another agent start.
#[derive(Debug)]
pub struct MachineAgentLock {
    _file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

/// What the lock found when it was taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Acquired {
    /// No agent had run from this home, or the last one exited cleanly.
    Fresh,
    /// The recorded agent is gone without letting go of its record.
    TookOverFrom(u32),
}

impl MachineAgentLock {
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take the lock for `agent_dir`, or fail naming the agent that holds it.
#[cfg(unix)]
pub fn acquire(agent_dir: &Path) -> Result<(MachineAgentLock, Acquired)> {
    use std::os::fd::AsRawFd;

    std::fs::create_dir_all(agent_dir)
        .with_context(|| format!("creating {}", agent_dir.display()))?;
    let path = agent_dir.join(LOCK_FILE_NAME);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let deadline = Instant::now() + DEAD_HOLDER_GRACE;
    // SAFETY: `file` is an open descriptor owned by this function.
    while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(error).with_context(|| format!("locking {}", path.display()));
        }
        let holder = recorded_pid(&mut file);
        let died = holder.is_some_and(|pid| !pid_alive(pid as i32));
        if died && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let holder = match holder {
            Some(pid) => format!("pid {pid}"),
            None => "a process that is still starting".to_string(),
        };
        anyhow::bail!(
            "another Machine Agent is already running for {} ({holder}). Only one may run \
             at a time, or the Runtime Host would split commands between them; stop that one \
             first.",
            agent_dir.parent().unwrap_or(agent_dir).display()
        );
    }
    let previous = recorded_pid(&mut file).filter(|pid| *pid != std::process::id());
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{}", std::process::id())?;
    file.flush()?;
    let acquired = match previous {
        Some(pid) => Acquired::TookOverFrom(pid),
        None => Acquired::Fresh,
    };
    Ok((MachineAgentLock { _file: file, path }, acquired))
}

#[cfg(not(unix))]
pub fn acquire(agent_dir: &Path) -> Result<(MachineAgentLock, Acquired)> {
    std::fs::create_dir_all(agent_dir)?;
    let path = agent_dir.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    Ok((MachineAgentLock { _file: file, path }, Acquired::Fresh))
}

fn recorded_pid(file: &mut File) -> Option<u32> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    text.lines().next()?.trim().parse().ok()
}

/// Clear the record on a clean exit, so the next start does not report a
/// takeover. The lock itself goes with the file descriptor.
impl Drop for MachineAgentLock {
    fn drop(&mut self) {
        let _ = self._file.set_len(0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_second_agent_on_the_same_home_is_refused_with_the_holders_pid() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join("agent");
        let (held, acquired) = acquire(&agent_dir).unwrap();
        assert_eq!(acquired, Acquired::Fresh);

        let refused = acquire(&agent_dir).unwrap_err().to_string();
        assert!(
            refused.contains(&format!("pid {}", std::process::id())),
            "{refused}"
        );
        assert!(refused.contains("already running"), "{refused}");

        drop(held);
        let (_again, acquired) = acquire(&agent_dir).unwrap();
        assert_eq!(acquired, Acquired::Fresh, "a clean exit is not a takeover");
    }

    #[test]
    fn a_record_left_by_a_dead_agent_is_taken_over() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        // What a SIGKILLed agent leaves: its pid, and no lock (the kernel
        // released it with the process).
        std::fs::write(agent_dir.join(LOCK_FILE_NAME), "999999\n").unwrap();

        let (lock, acquired) = acquire(&agent_dir).unwrap();
        assert_eq!(acquired, Acquired::TookOverFrom(999_999));
        assert_eq!(
            std::fs::read_to_string(lock.path()).unwrap().trim(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn a_dead_agents_lock_still_held_by_the_child_it_was_starting_is_waited_for() {
        use std::os::fd::AsRawFd;

        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let path = agent_dir.join(LOCK_FILE_NAME);
        std::fs::write(&path, "999999\n").unwrap();
        let inherited = File::open(&path).unwrap();
        // SAFETY: an open descriptor owned by this test.
        let locked = unsafe { libc::flock(inherited.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(locked, 0);
        let execs = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(inherited);
        });

        let (_lock, acquired) = acquire(&agent_dir).unwrap();
        assert_eq!(acquired, Acquired::TookOverFrom(999_999));
        execs.join().unwrap();
    }

    #[test]
    fn homes_do_not_share_a_lock() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let _a = acquire(&first.path().join("agent")).unwrap();
        let _b = acquire(&second.path().join("agent")).unwrap();
    }
}
