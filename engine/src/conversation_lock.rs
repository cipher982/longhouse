//! Machine-wide exclusive lock per managed conversation, shared by Helm and Console.
//!
//! Both Helm (interactive TUI wrappers) and Console (turn-scoped headless adapters,
//! including parked invocations with pending background work) execute against the
//! same native provider conversation on disk. Server-side catalog transactions
//! serialize normal requests, but a waking laptop or a parked Console invocation
//! can race a terminal launch on the same machine.
//!
//! Taking one non-blocking `flock` keyed on `(provider, session_id)` and, when
//! known, `(provider, provider_session_id)` under one shared directory prevents
//! two Longhouse-owned processes from ever writing the same native conversation
//! at once. The OS kernel releases the lock automatically on normal exit, crash,
//! or SIGKILL.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};

/// Shared exclusive lock guard held for the entire lifetime of a Helm process
/// or Console invocation (including while parked for background work).
#[derive(Debug)]
pub struct ConversationLock {
    root: PathBuf,
    provider: String,
    session_id: String,
    _session_lock: HeldFile,
    native_lock: Option<(String, HeldFile)>,
}

/// How long a Console start waits for this process's previous owner of the
/// same conversation to let go (see [`ConversationLock::acquire_after_own_release`]).
/// Longer than a monitor's provider shutdown grace and reap, shorter than the
/// server's command wait.
pub const OWN_RELEASE_WAIT: Duration = Duration::from_secs(10);

/// The lock was busy.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ConversationLockBusy {
    message: String,
    /// This process holds it, through a guard that has not been dropped yet.
    pub held_in_process: bool,
}

/// Lock files this process holds, so a busy lock can be told apart: one held
/// by a turn of this Machine Agent that is finishing, or one held by another
/// process (a Helm launch in a terminal).
fn held_in_process() -> &'static Mutex<HashSet<PathBuf>> {
    static HELD: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

fn released() -> &'static tokio::sync::Notify {
    static RELEASED: OnceLock<tokio::sync::Notify> = OnceLock::new();
    RELEASED.get_or_init(tokio::sync::Notify::new)
}

/// One locked file, recorded as held in this process until it is closed.
#[derive(Debug)]
struct HeldFile {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        // Close (and so unlock) before saying it is free.
        drop(self.file.take());
        held_in_process()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.path);
        released().notify_waiters();
    }
}

impl ConversationLock {
    /// Acquire the shared conversation lock under `<longhouse_home>/managed-local/conversation-locks`.
    pub fn acquire(
        longhouse_home: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
    ) -> Result<Self> {
        let root = longhouse_home
            .join("managed-local")
            .join("conversation-locks");
        Self::acquire_in(&root, provider, session_id, provider_session_id)
    }

    /// [`Self::acquire`], waiting up to `wait` when the lock is held by this
    /// same process. That holder is a turn of this Machine Agent that has
    /// announced its end (its terminal, or its invocation's stop) and is still
    /// shutting its provider down: a turn started right after it must wait the
    /// moment out, not fail with "already has an active Longhouse owner".
    /// Releasing the lock any earlier would let two provider processes write
    /// the conversation at once. A lock held by another process fails at once.
    pub async fn acquire_after_own_release(
        longhouse_home: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
        wait: Duration,
    ) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Listen before trying, so a release between the try and the wait
            // still wakes this loop.
            let notified = released().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let error =
                match Self::acquire(longhouse_home, provider, session_id, provider_session_id) {
                    Ok(lock) => return Ok(lock),
                    Err(error) => error,
                };
            let own = error
                .downcast_ref::<ConversationLockBusy>()
                .is_some_and(|busy| busy.held_in_process);
            if !own || tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(error);
            }
        }
    }

    /// Acquire the shared conversation lock under an explicit root directory.
    pub fn acquire_in(
        root: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
    ) -> Result<Self> {
        let provider_norm = sanitize_key(provider);
        let session_norm = sanitize_key(session_id);
        let session_dir = root.join("session");
        let session_lock = try_flock(
            &session_dir.join(format!("{provider_norm}-{session_norm}.lock")),
            || {
                format!(
                    "{provider} conversation {session_id} already has an active Longhouse owner on this machine"
                )
            },
        )?;

        let mut guard = Self {
            root: root.to_path_buf(),
            provider: provider.to_string(),
            session_id: session_id.to_string(),
            _session_lock: session_lock,
            native_lock: None,
        };
        if let Some(native_id) = provider_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard.bind_native(native_id)?;
        }
        Ok(guard)
    }

    /// Also lock the native `(provider, provider_session_id)` once discovered.
    /// Idempotent when already bound to the same id.
    pub fn bind_native(&mut self, provider_session_id: &str) -> Result<()> {
        let trimmed = provider_session_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if let Some((existing, _)) = &self.native_lock {
            if existing == trimmed {
                return Ok(());
            }
        }
        let provider_norm = sanitize_key(&self.provider);
        let native_norm = sanitize_key(trimmed);
        let native_dir = self.root.join("native");
        let file = try_flock(
            &native_dir.join(format!("{provider_norm}-{native_norm}.lock")),
            || {
                format!(
                    "{} conversation {trimmed} (session {}) already has an active Longhouse owner on this machine",
                    self.provider, self.session_id
                )
            },
        )?;
        self.native_lock = Some((trimmed.to_string(), file));
        Ok(())
    }
}

fn sanitize_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "empty".to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn try_flock(path: &Path, busy_message: impl FnOnce() -> String) -> Result<HeldFile> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("creating conversation lock directory {}", parent.display())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("opening conversation lock {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut retried = false;
        loop {
            // SAFETY: `file` is an open descriptor owned by this process; non-blocking exclusive flock.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if !matches!(
                err.raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            ) {
                return Err(err)
                    .with_context(|| format!("locking conversation file {}", path.display()));
            }
            let own = held_in_process()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(path);
            // A guard in this process unlocks the file before it leaves the
            // held set, so a busy lock that is no longer in the set may be one
            // this process let go of between the flock and the lookup. Try once
            // more before calling the holder another process.
            if !own && !retried {
                retried = true;
                continue;
            }
            return Err(ConversationLockBusy {
                message: busy_message(),
                held_in_process: own,
            }
            .into());
        }
    }
    held_in_process()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(path.to_path_buf());
    Ok(HeldFile {
        path: path.to_path_buf(),
        file: Some(file),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_concurrent_owner_on_same_session_or_native_id() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let guard = ConversationLock::acquire(home, "claude", "sess-1", Some("thread-1"))
            .expect("first lock succeeds");

        // Same session id fails even without native id (e.g. fresh Helm vs Console).
        let err = ConversationLock::acquire(home, "claude", "sess-1", None).unwrap_err();
        assert!(err
            .to_string()
            .contains("already has an active Longhouse owner"));

        // Different session id with same native thread id also fails.
        let err =
            ConversationLock::acquire(home, "claude", "sess-2", Some("thread-1")).unwrap_err();
        assert!(err
            .to_string()
            .contains("already has an active Longhouse owner"));

        // Different provider does not collide.
        let _other = ConversationLock::acquire(home, "codex", "sess-1", Some("thread-1"))
            .expect("different provider succeeds");

        drop(guard);

        // Once released, both session and native id can be acquired again.
        let _reacquired = ConversationLock::acquire(home, "claude", "sess-1", Some("thread-1"))
            .expect("reacquire after drop succeeds");
    }

    #[test]
    fn bind_native_upgrades_fresh_lock_and_blocks_native_resume() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let mut guard = ConversationLock::acquire(home, "antigravity", "sess-1", None).unwrap();
        guard.bind_native("conv-uuid-1").unwrap();
        // Re-binding same id is a no-op.
        guard.bind_native("conv-uuid-1").unwrap();

        let err = ConversationLock::acquire(home, "antigravity", "sess-other", Some("conv-uuid-1"))
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("already has an active Longhouse owner"));
    }

    /// A turn of this process that announced its end but is still shutting
    /// its provider down holds the lock a little longer. A turn started in that
    /// moment waits for it instead of failing, every time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_start_right_after_this_process_lets_go_waits_for_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        for round in 0..200 {
            let session = format!("sess-{round}");
            let finishing =
                ConversationLock::acquire(&home, "codex", &session, Some("thread")).unwrap();
            // The previous turn's monitor: it lets go a moment after the
            // caller already heard the turn end.
            let monitor = tokio::spawn(async move {
                tokio::task::yield_now().await;
                drop(finishing);
            });
            let next = ConversationLock::acquire_after_own_release(
                &home,
                "codex",
                &session,
                Some("thread"),
                OWN_RELEASE_WAIT,
            )
            .await;
            assert!(next.is_ok(), "round {round}: {:?}", next.err());
            monitor.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_lock_held_by_another_process_fails_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // A flock this process's guards did not take: another process's.
        let path = home
            .join("managed-local/conversation-locks/session")
            .join("claude-sess-1.lock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let foreign = File::create(&path).unwrap();
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: an open descriptor owned by this test.
            assert_eq!(
                unsafe { libc::flock(foreign.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
        }
        let started = std::time::Instant::now();
        let error = ConversationLock::acquire_after_own_release(
            home,
            "claude",
            "sess-1",
            None,
            OWN_RELEASE_WAIT,
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(error
            .to_string()
            .contains("already has an active Longhouse owner"));
        drop(foreign);
    }

    #[tokio::test]
    async fn an_own_holder_that_never_lets_go_fails_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let _held = ConversationLock::acquire(home, "pi", "sess-1", None).unwrap();
        let error = ConversationLock::acquire_after_own_release(
            home,
            "pi",
            "sess-1",
            None,
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("already has an active Longhouse owner"));
    }
}
