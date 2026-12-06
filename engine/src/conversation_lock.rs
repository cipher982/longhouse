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

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Shared exclusive lock guard held for the entire lifetime of a Helm process
/// or Console invocation (including while parked for background work).
#[derive(Debug)]
pub struct ConversationLock {
    root: PathBuf,
    provider: String,
    session_id: String,
    _session_lock: File,
    native_lock: Option<(String, File)>,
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

fn try_flock(path: &Path, busy_message: impl FnOnce() -> String) -> Result<File> {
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
        // SAFETY: `file` is an open descriptor owned by this process; non-blocking exclusive flock.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            ) {
                anyhow::bail!("{}", busy_message());
            }
            return Err(err)
                .with_context(|| format!("locking conversation file {}", path.display()));
        }
    }
    Ok(file)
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
}
