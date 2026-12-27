//! Machine-wide exclusive lock per managed conversation, shared by Helm and Console.
//!
//! Both Helm (interactive TUI wrappers) and Console (turn-scoped headless adapters,
//! including parked invocations with pending background work) execute against the
//! same native provider conversation on disk. Server-side catalog transactions
//! serialize normal requests, but a waking laptop or a parked Console invocation
//! can race a terminal launch on the same machine.
//!
//! A session has one owner across all providers. Native ids are scoped to a
//! provider. The session flock lasts for the run. A native flock protects the
//! initial claim until a live owner is published, then serializes changes to it.
//! A launcher without a published owner keeps both locks until it exits.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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
    ending: Arc<Ending>,
}

/// Whether the owner of a lock has begun to end: its turn has published its
/// end and it is only stopping its provider before it lets go. A start that
/// finds the lock busy waits only for such an owner. A parked or still
/// running owner keeps the lock for as long as it lives, so a start that
/// meets one fails at once rather than after [`OWN_RELEASE_WAIT`].
#[derive(Default)]
struct Ending {
    probe: Mutex<Option<Box<dyn Fn() -> bool + Send + Sync>>>,
}

impl Ending {
    fn is_ending(&self) -> bool {
        self.probe
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|probe| probe())
    }
}

impl std::fmt::Debug for Ending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ending").finish_non_exhaustive()
    }
}

/// How long a Console start waits for this process's previous owner of the
/// same conversation to let go (see [`ConversationLock::acquire_after_own_release`]).
/// Longer than a monitor's provider shutdown grace and reap, shorter than the
/// server's command wait.
pub const OWN_RELEASE_WAIT: Duration = Duration::from_secs(10);

/// How long after its own ending owner let go a start keeps retrying a lock
/// that is still busy but held by no guard here: a provider this process was
/// spawning at that moment shares every open descriptor between fork and exec.
const FORK_SHARED_LOCK_GRACE: Duration = Duration::from_secs(1);

/// The lock was busy.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ConversationLockBusy {
    message: String,
    /// This process holds it, through a guard that has not been dropped yet.
    pub held_in_process: bool,
    /// ... and that guard's owner has begun to end (see [`Ending`]).
    pub holder_ending: bool,
    /// No guard here holds it, but one in this process let go of it within
    /// [`FORK_SHARED_LOCK_GRACE`]: a child spawned at that moment may still
    /// share the descriptor.
    pub released_by_this_process: bool,
}

/// When a guard of this process last let go of each lock file, kept for
/// [`FORK_SHARED_LOCK_GRACE`].
fn recently_released() -> &'static Mutex<HashMap<PathBuf, std::time::Instant>> {
    static RELEASED_AT: OnceLock<Mutex<HashMap<PathBuf, std::time::Instant>>> = OnceLock::new();
    RELEASED_AT.get_or_init(Default::default)
}

/// Lock files this process holds, so a busy lock can be told apart: one held
/// by a turn of this Machine Agent that is finishing, or one held by another
/// process (a Helm launch in a terminal).
fn held_in_process() -> &'static Mutex<HashMap<PathBuf, Arc<Ending>>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, Arc<Ending>>>> = OnceLock::new();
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
    published: Option<Publication>,
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        // Close (and so unlock) before saying it is free. Record the release
        // before forgetting the holder, so a start that looks in between sees
        // one or the other, never neither.
        drop(self.published.take());
        drop(self.file.take());
        {
            let mut recent = recently_released()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            recent.retain(|_, at| at.elapsed() < FORK_SHARED_LOCK_GRACE);
            recent.insert(self.path.clone(), std::time::Instant::now());
        }
        held_in_process()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.path);
        released().notify_waiters();
    }
}

#[derive(Debug)]
struct PublishedOwnerEntry {
    provider: String,
    pid: u32,
    preserve_on_drop: Arc<AtomicBool>,
}

static NEXT_PUBLICATION_ID: AtomicU64 = AtomicU64::new(1);
static DAEMON_RESTART_HANDOFF_ACTIVE: AtomicBool = AtomicBool::new(false);

fn published_owners() -> &'static Mutex<HashMap<u64, PublishedOwnerEntry>> {
    static OWNERS: OnceLock<Mutex<HashMap<u64, PublishedOwnerEntry>>> = OnceLock::new();
    OWNERS.get_or_init(Default::default)
}

/// Process IDs currently published via a live [`ConversationLock`] in this
/// process, across all Console adapters (persistent and one-shot alike).
pub fn published_live_process_ids() -> HashSet<u32> {
    published_owners()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .map(|entry| entry.pid)
        .collect()
}

/// Whether `pid` is currently published via a live [`ConversationLock`] in this
/// process for `provider`.
pub fn published_owns_pid(provider: &str, pid: u32) -> bool {
    published_owners()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .any(|entry| entry.provider == provider && entry.pid == pid)
}

/// Mark every currently published [`ConversationLock`] in this process so its
/// owner record on disk is preserved when dropped during a daemon restart.
pub fn handoff_all_published_for_daemon_restart() {
    let entries = published_owners()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for entry in entries.values() {
        entry.preserve_on_drop.store(true, Ordering::Release);
    }
}

/// Enter graceful daemon shutdown mode: preserve every currently published
/// owner record AND any owner published concurrently before the process exits.
pub fn begin_daemon_restart_handoff() {
    DAEMON_RESTART_HANDOFF_ACTIVE.store(true, Ordering::Release);
    handoff_all_published_for_daemon_restart();
}

#[cfg(test)]
pub fn reset_daemon_restart_handoff_for_test() {
    DAEMON_RESTART_HANDOFF_ACTIVE.store(false, Ordering::Release);
}

#[derive(Debug)]
struct Publication {
    registry_id: u64,
    path: PathBuf,
    generation: String,
    preserve_on_drop: Arc<AtomicBool>,
}

impl Drop for Publication {
    fn drop(&mut self) {
        published_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.registry_id);
        if self.generation.is_empty()
            || self.preserve_on_drop.load(Ordering::Acquire)
            || DAEMON_RESTART_HANDOFF_ACTIVE.load(Ordering::Acquire)
        {
            return;
        }
        // A delayed drop must never unlink the record of a recycled PID.
        if let Ok(_update) = lock_owner_update(&self.path) {
            if ExecutionOwner::read(&self.path)
                .is_some_and(|current| current.generation == self.generation)
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Published by the holder of the session lock, indexed by provider PID.
/// A clear can replace the native UUID without replacing the process.
/// Hooks run in separate processes. An environment variable would reach
/// every other provider invocation started by the agent's shell as well.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExecutionOwner {
    pub generation: String,
    pub group: Option<i32>,
    #[serde(default)]
    pub detached: bool,
    pub session_id: String,
    pub run_id: String,
    pub native_id: String,
    pub pid: u32,
    pub start: String,
    pub boot: String,
    pub supervisor: u32,
    pub supervisor_start: String,
    /// Private channel parameters. Never log or forward the whole record.
    pub channel: serde_json::Value,
}

fn process_start(pid: u32) -> Option<String> {
    crate::process_identity::try_collect_process_start_keys(&[pid])?.remove(&pid)
}

impl ExecutionOwner {
    fn publish(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        let result = file
            .write_all(&serde_json::to_vec(self)?)
            .and_then(|_| std::fs::rename(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result.map_err(Into::into)
    }

    pub(crate) fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Remove expired server leases and crashed launch records only when
    /// process death, PID reuse, or a different boot is positively known.
    pub(crate) fn prune_if_dead(&self, path: &Path) {
        if self.is_alive() {
            return;
        }
        if let Ok(_guard) = lock_owner_update(path) {
            if !Self::read(path).is_some_and(|owner| owner.generation == self.generation) {
                return;
            }
            let gone = i32::try_from(self.pid).is_ok_and(|pid| {
                pid > 1
                    && unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            });
            if gone
                || process_start(self.pid).is_some_and(|start| start != self.start)
                || crate::process_identity::machine_boot_id().is_some_and(|boot| boot != self.boot)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        crate::process_identity::machine_boot_id().as_ref() == Some(&self.boot)
            && process_start(self.pid).as_ref() == Some(&self.start)
    }

    /// The OS selects the invoking process. There is no session, launch id
    /// or PID argument which a tool or a nested provider can copy.
    pub fn for_process(home: &Path, provider: &str) -> Option<Self> {
        let (_, owner) = Self::caller(&home.join("managed-local/conversation-locks"), provider)?;
        Some(owner)
    }

    /// Read-only launch context can use process identity alone. Never return
    /// an owner or authorize a callback without the published channel.
    pub fn is_managed_process(home: &Path, provider: &str) -> bool {
        Self::process_owner(&home.join("managed-local/conversation-locks"), provider).is_some()
    }

    fn caller(root: &Path, provider: &str) -> Option<(PathBuf, Self)> {
        Self::process_owner(root, provider).filter(|(_, owner)| !owner.channel.is_null())
    }

    fn process_owner(root: &Path, provider: &str) -> Option<(PathBuf, Self)> {
        // A hook may be invoked through a shell. Never walk through a
        // second provider to find a matching ancestor. In particular, a
        // nested --resume of the same UUID still has a different owner.
        let mut pid = unsafe { libc::getppid() } as u32;
        for _ in 0..8 {
            let path = owner_path(root, provider, pid);
            if let Some(owner) = Self::read(&path) {
                // A crash can leave a file. A recycled PID has no claim.
                return (pid == owner.pid && owner.is_alive()).then_some((path, owner));
            }
            let (command, parent) = crate::process_identity::process_comm_and_parent(pid)?;
            match Path::new(&command)
                .file_name()?
                .to_str()?
                .trim_start_matches('-')
            {
                "sh" | "bash" | "dash" | "zsh" | "fish" => pid = parent,
                _ => return None,
            }
        }
        None
    }

    /// The authenticated OpenCode event stream is read by the attached
    /// monitor, not by the provider. Match its persisted server generation.
    pub fn rotate_server(
        home: &Path,
        pid: u32,
        session: &str,
        run: &str,
        native: &str,
    ) -> Result<()> {
        let root = home.join("managed-local/conversation-locks");
        let path = owner_path(&root, "opencode", pid);
        let _update = lock_owner_update(&path)?;
        let mut owner = Self::read(&path).context("missing OpenCode server owner")?;
        anyhow::ensure!(
            owner.session_id == session
                && owner.run_id == run
                && owner.pid == pid
                && owner.is_alive(),
            "OpenCode server changed during attachment"
        );
        if owner.native_id != native {
            let _guard = lock_native(
                &root,
                "opencode",
                native,
                &Arc::new(Ending::default()),
                None,
            )?;
            owner.native_id = native.to_owned();
            owner.publish(&path)?;
        }
        Ok(())
    }

    pub fn for_callback(home: &Path, provider: &str, native: &str) -> Option<Self> {
        let owner = Self::for_process(home, provider)?;
        (!native.is_empty() && owner.native_id == native).then_some(owner)
    }

    /// Only the launched process can announce a replacement conversation.
    /// Serialize against a simultaneous resume of the new UUID. The original
    /// guard continues to hold the session lock throughout.
    pub fn after_clear(home: &Path, provider: &str, native: &str) -> Option<Self> {
        Self::bind_callback(home, provider, native, true)
    }

    pub fn bind_callback(
        home: &Path,
        provider: &str,
        native: &str,
        allow_rotation: bool,
    ) -> Option<Self> {
        let root = home.join("managed-local/conversation-locks");
        if native.trim().is_empty() {
            return None;
        }
        let (path, mut owner) = Self::caller(&root, provider)?;
        let _rotation = lock_owner_update(&path).ok()?;
        let current = Self::read(&path)?;
        if current.generation != owner.generation {
            return None;
        }
        owner = current;
        if owner.native_id != native {
            if !allow_rotation && !owner.native_id.is_empty() {
                return None;
            }
            let _guard =
                lock_native(&root, provider, native, &Arc::new(Ending::default()), None).ok()?;
            owner.native_id = native.to_owned();
            owner.publish(&path).ok()?;
        }
        Some(owner)
    }
}

fn lock_owner_update(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(lock)
}

fn owner_path(root: &Path, provider: &str, pid: u32) -> PathBuf {
    root.join("owners")
        .join(sanitize_key(provider))
        .join(format!("{pid}.json"))
}

fn lock_native(
    root: &Path,
    provider: &str,
    native: &str,
    ending: &Arc<Ending>,
    allowed_owner_pid: Option<u32>,
) -> Result<HeldFile> {
    let key = sanitize_key(provider);
    let path = root
        .join("native")
        .join(format!("{key}-{}.lock", sanitize_key(native)));
    let busy = || {
        format!("{provider} conversation {native} already has an active Longhouse owner on this machine")
    };
    let file = try_flock(&path, ending, busy)?;
    // A provider can outlive its launcher, or rotate its UUID with /clear.
    // Check live owners under the new UUID's lock before admitting a launch.
    let dir = root.join("owners").join(key);
    if dir.try_exists()? {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                if let Some(owner) = ExecutionOwner::read(&path) {
                    if owner.native_id == native
                        && allowed_owner_pid != Some(owner.pid)
                        && owner.is_alive()
                    {
                        anyhow::bail!(busy());
                    }
                }
            }
        }
    }
    Ok(file)
}

impl ConversationLock {
    /// Publish before the first prompt. Retries and resumes replace the
    /// record only after acquiring both the session and native locks.
    /// A process claim without a hook or coordination channel cannot
    /// authorize callbacks, including callbacks which rotate the native id.
    pub fn publish_owner(&mut self, run_id: &str, pid: u32) -> Result<()> {
        self.publish_channel(run_id, pid, serde_json::Value::Null)
    }

    pub fn publish_channel(
        &mut self,
        run_id: &str,
        pid: u32,
        channel: serde_json::Value,
    ) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            self._session_lock.published.is_none(),
            "this launch already owns a provider process"
        );
        let supervisor = std::process::id();
        let owner = ExecutionOwner {
            generation: uuid::Uuid::new_v4().to_string(),
            detached: false,
            group: i32::try_from(pid)
                .ok()
                .filter(|p| *p > 1 && unsafe { libc::getpgid(*p) } == *p),
            session_id: self.session_id.clone(),
            run_id: run_id.to_owned(),
            native_id: self
                .native_lock
                .as_ref()
                .map(|(id, _)| id.clone())
                .unwrap_or_default(),
            pid,
            start: process_start(pid).context("cannot verify the provider process start time")?,
            boot: crate::process_identity::machine_boot_id()
                .context("cannot verify machine boot")?,
            supervisor,
            supervisor_start: process_start(supervisor)
                .context("cannot verify launcher process start time")?,
            channel,
        };
        let held = &mut self._session_lock;
        let path = owner_path(&self.root, &self.provider, pid);
        let dir = path
            .parent()
            .context("missing conversation owner directory")?;
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let update = lock_owner_update(&path)?;
        if let Some(active) = ExecutionOwner::read(&path) {
            anyhow::ensure!(
                !active.is_alive() || active.session_id == self.session_id,
                "provider process is already owned by another session"
            );
        }
        owner.publish(&path)?;
        drop(update);
        let preserve_on_drop = Arc::new(AtomicBool::new(
            DAEMON_RESTART_HANDOFF_ACTIVE.load(Ordering::Acquire),
        ));
        let registry_id = NEXT_PUBLICATION_ID.fetch_add(1, Ordering::Relaxed);
        published_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                registry_id,
                PublishedOwnerEntry {
                    provider: self.provider.clone(),
                    pid,
                    preserve_on_drop: Arc::clone(&preserve_on_drop),
                },
            );
        held.published = Some(Publication {
            registry_id,
            path,
            generation: owner.generation,
            preserve_on_drop,
        });
        // The published PID now excludes competing acquisitions. A hook runs
        // in another process and must be able to lock this id again if the
        // user switches away and then back to the original conversation.
        self.native_lock = None;
        Ok(())
    }

    /// The OpenCode server intentionally outlives the short start command.
    /// Transfer its claim under the same locks. Only a live PID with this
    /// birth and boot can keep it or use the coordination channel.
    pub fn hand_off(mut self) -> Result<()> {
        let mut publication = self
            ._session_lock
            .published
            .take()
            .context("missing published owner")?;
        let _update = lock_owner_update(&publication.path)?;
        let mut owner = ExecutionOwner::read(&publication.path).context("owner disappeared")?;
        anyhow::ensure!(
            owner.generation == publication.generation,
            "owner changed during handoff"
        );
        owner.detached = true;
        owner.publish(&publication.path)?;
        drop(_update);
        publication.generation.clear();
        Ok(())
    }

    /// Preserve the published owner record on disk when this lock drops during
    /// a graceful Machine Agent restart that leaves the live provider process
    /// running for the next daemon to adopt.
    ///
    /// Unlike [`Self::hand_off`], this keeps `detached = false`; once the
    /// restarted daemon runs recovery, `adopt_recovered` plus
    /// `publish_owner`/`publish_channel` refreshes `supervisor` to the new
    /// daemon PID. Once the invocation's newest claim is closed (or no matching
    /// parked claim exists), the orphan janitor can still reap a survivor.
    pub fn handoff_for_restart(&mut self) {
        if let Some(publication) = self._session_lock.published.as_mut() {
            publication.preserve_on_drop.store(true, Ordering::Release);
            publication.generation.clear();
        }
        if let Some((_, held)) = self.native_lock.as_mut() {
            if let Some(publication) = held.published.as_mut() {
                publication.preserve_on_drop.store(true, Ordering::Release);
                publication.generation.clear();
            }
        }
    }

    /// Re-acquire the shared conversation lock when a restarted Machine Agent
    /// adopts an already-live Console provider process (`pid`).
    ///
    /// Tolerates an existing live [`ExecutionOwner`] record for the same
    /// `(provider, pid)` while still refusing any other live owner on the same
    /// session or native conversation.
    pub fn adopt_recovered(
        longhouse_home: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
        pid: u32,
    ) -> Result<Self> {
        let root = longhouse_home
            .join("managed-local")
            .join("conversation-locks");
        Self::adopt_recovered_in(&root, provider, session_id, provider_session_id, pid)
    }

    /// Re-acquire the shared conversation lock under an explicit root for a
    /// recovered provider process (`pid`).
    pub fn adopt_recovered_in(
        root: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
        pid: u32,
    ) -> Result<Self> {
        Self::acquire_inner(root, provider, session_id, provider_session_id, Some(pid))
    }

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

    /// Say how to tell that this lock's owner has begun to end, for a start
    /// that finds the lock busy (see [`Self::acquire_after_own_release`]).
    /// Without one, the owner never counts as ending.
    pub fn ending_when(&self, probe: impl Fn() -> bool + Send + Sync + 'static) {
        *self
            .ending
            .probe
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(probe));
    }

    /// [`Self::acquire`], waiting up to `wait` when the lock is held by an
    /// owner in this same process that has begun to end ([`Self::ending_when`]):
    /// a turn of this Machine Agent that announced its end (its terminal, or
    /// its invocation's stop) and is still shutting its provider down. A turn
    /// started right after it must wait the moment out, not fail with "already
    /// has an active Longhouse owner". Releasing the lock any earlier would let
    /// two provider processes write the conversation at once. An owner that is
    /// not ending (a parked or running invocation) or another process (a Helm
    /// launch in a terminal) fails the start at once.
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
            let Some(busy) = error.downcast_ref::<ConversationLockBusy>() else {
                return Err(error);
            };
            if busy.held_in_process && busy.holder_ending {
                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    return Err(error);
                }
                continue;
            }
            // The owner here let go, yet the file is still locked and no guard
            // here holds it: a child this process was forking at that moment
            // shares the descriptor until it execs. That passes in well under
            // a second; anything longer is another owner.
            if !busy.released_by_this_process || tokio::time::Instant::now() >= deadline {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Acquire the shared conversation lock under an explicit root directory.
    pub fn acquire_in(
        root: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
    ) -> Result<Self> {
        Self::acquire_inner(root, provider, session_id, provider_session_id, None)
    }

    fn acquire_inner(
        root: &Path,
        provider: &str,
        session_id: &str,
        provider_session_id: Option<&str>,
        allowed_owner_pid: Option<u32>,
    ) -> Result<Self> {
        let provider_key = sanitize_key(provider);
        let session_norm = sanitize_key(session_id);
        let session_dir = root.join("session");
        let ending = Arc::new(Ending::default());
        let session_lock = try_flock(
            &session_dir.join(format!("{session_norm}.lock")),
            &ending,
            || {
                format!(
                    "{provider} conversation {session_id} already has an active Longhouse owner on this machine"
                )
            },
        )?;

        // A supervisor can crash while the provider still owns the session.
        // The flock alone would then allow a second, concurrent launch.
        let owners = root.join("owners");
        if owners.try_exists()? {
            for directory in std::fs::read_dir(owners)? {
                let directory = directory?;
                if !directory.file_type()?.is_dir() {
                    continue;
                }
                let same_provider = directory.file_name().to_str() == Some(provider_key.as_str());
                for entry in std::fs::read_dir(directory.path())? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "json") {
                        if let Some(owner) = ExecutionOwner::read(&path) {
                            let same_recovered =
                                same_provider && allowed_owner_pid == Some(owner.pid);
                            anyhow::ensure!(
                                owner.session_id != session_id
                                    || same_recovered
                                    || !owner.is_alive(),
                                "{provider} conversation {session_id} still has a live provider process"
                            );
                        }
                    }
                }
            }
        }
        let mut guard = Self {
            root: root.to_path_buf(),
            provider: provider.to_string(),
            session_id: session_id.to_string(),
            _session_lock: session_lock,
            native_lock: None,
            ending,
        };
        if let Some(native_id) = provider_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let file = lock_native(
                &guard.root,
                &guard.provider,
                native_id,
                &guard.ending,
                allowed_owner_pid,
            )?;
            guard.native_lock = Some((native_id.to_string(), file));
        }
        Ok(guard)
    }

    /// Embed only the executable path. Both extension assets are single
    /// files. All launch data is resolved in the provider at load time.
    pub fn extension_script(source: &str) -> Result<String> {
        Ok(source.replace(
            r#""__LONGHOUSE_ENGINE__""#,
            &serde_json::to_string(&std::env::current_exe()?)?,
        ))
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
        if let Some(publication) = self._session_lock.published.as_ref() {
            let _update = lock_owner_update(&publication.path)?;
            let mut owner = ExecutionOwner::read(&publication.path).context("owner disappeared")?;
            anyhow::ensure!(
                owner.generation == publication.generation,
                "owner changed during native binding"
            );
            if owner.native_id != trimmed {
                let _guard = lock_native(&self.root, &self.provider, trimmed, &self.ending, None)?;
                owner.native_id = trimmed.to_string();
                owner.publish(&publication.path)?;
            }
        } else {
            let file = lock_native(&self.root, &self.provider, trimmed, &self.ending, None)?;
            self.native_lock = Some((trimmed.to_string(), file));
        }
        Ok(())
    }
}

/// The lock file name for one id. Two distinct ids must never share a file,
/// or two conversations would block each other and, worse, one owner could be
/// taken for another's. An id made only of lowercase ASCII letters, digits,
/// `-` and `_` (every Longhouse session id, and most provider ids) is used as
/// is, so the file says what it locks. Anything else (uppercase, which a
/// case-insensitive disk folds; other characters, which used to become `_`
/// and so collide; an empty or very long id) is named by its SHA-256 instead,
/// marked with a `.` that a used-as-is name can never contain.
fn sanitize_key(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let trimmed = raw.trim();
    let plain = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        });
    if plain {
        trimmed.to_string()
    } else {
        format!("h.{:x}", Sha256::digest(trimmed.as_bytes()))
    }
}

fn try_flock(
    path: &Path,
    ending: &Arc<Ending>,
    busy_message: impl FnOnce() -> String,
) -> Result<HeldFile> {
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
            // Ask the owner outside the registry lock: its probe may read
            // state of its own.
            let owner = held_in_process()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(path)
                .cloned();
            // A guard in this process unlocks the file before it leaves the
            // held set, so a busy lock that is no longer in the set may be one
            // this process let go of between the flock and the lookup. Try once
            // more before calling the holder another process.
            if owner.is_none() && !retried {
                retried = true;
                continue;
            }
            let released_by_this_process = owner.is_none()
                && recently_released()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(path)
                    .is_some_and(|at| at.elapsed() < FORK_SHARED_LOCK_GRACE);
            return Err(ConversationLockBusy {
                message: busy_message(),
                held_in_process: owner.is_some(),
                holder_ending: owner.is_some_and(|owner| owner.is_ending()),
                released_by_this_process,
            }
            .into());
        }
    }
    held_in_process()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(path.to_path_buf(), ending.clone());
    Ok(HeldFile {
        path: path.to_path_buf(),
        file: Some(file),
        published: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_requires_the_exact_native_conversation_and_process_birth() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut lock = ConversationLock::acquire(home, "claude", "parent", Some("native")).unwrap();
        let lookup = |native| ExecutionOwner::for_callback(home, "claude", native);
        let pid = unsafe { libc::getppid() } as u32;
        lock.publish_channel("first", pid, serde_json::json!({}))
            .unwrap();
        assert_eq!(lookup("native").unwrap().session_id, "parent");
        assert!(lookup("nested").is_none());
        assert!(ExecutionOwner::for_callback(home, "codex", "native").is_none());
        assert!(lock.publish_owner("other", std::process::id()).is_err());
        drop(lock);
        assert!(lookup("native").is_none());
        let mut lock = ConversationLock::acquire(home, "claude", "parent", Some("native")).unwrap();
        lock.publish_channel("second", pid, serde_json::json!({}))
            .unwrap();
        let mut stale = lookup("native").unwrap();
        stale.start = "a previous occupant of this pid".into();
        std::fs::write(
            owner_path(&lock.root, "claude", pid),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        assert!(lookup("native").is_none());
        drop(lock);
        let mut lock = ConversationLock::acquire(home, "claude", "parent", Some("native")).unwrap();
        lock.publish_channel("third", pid, serde_json::json!({}))
            .unwrap();
        assert_eq!(lookup("native").unwrap().run_id, "third");
        let other = ConversationLock::acquire(home, "claude", "other", Some("busy")).unwrap();
        assert!(ExecutionOwner::after_clear(home, "claude", "busy").is_none());
        drop(other);
        let cleared = ExecutionOwner::after_clear(home, "claude", "replacement").unwrap();
        assert_eq!(cleared.session_id, "parent");
        assert!(lookup("native").is_none());
        assert_eq!(lookup("replacement").unwrap().run_id, "third");
        assert!(ConversationLock::acquire(home, "claude", "other", Some("replacement")).is_err());
        let competing = ConversationLock::acquire(home, "claude", "other", Some("native")).unwrap();
        assert!(ExecutionOwner::after_clear(home, "claude", "native").is_none());
        drop(competing);
        assert_eq!(
            ExecutionOwner::after_clear(home, "claude", "native")
                .unwrap()
                .run_id,
            "third"
        );
        assert!(ConversationLock::acquire(home, "claude", "other", Some("native")).is_err());
        assert!(lookup("replacement").is_none());
        assert!(lookup("native").is_some());
        drop(lock);
        assert!(lookup("native").is_none());
        ConversationLock::acquire(home, "claude", "parent", Some("replacement")).unwrap();
    }

    #[test]
    fn a_process_only_claim_excludes_restarts_but_cannot_authorize_a_hook() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for provider in [
            "claude",
            "cursor",
            "codex",
            "pi",
            "omp",
            "opencode",
            "antigravity",
        ] {
            let mut lock = ConversationLock::acquire(home, provider, "parent", None).unwrap();
            let pid = unsafe { libc::getppid() } as u32;
            lock.publish_owner("run", pid).unwrap();
            lock.bind_native("native").unwrap();
            lock.bind_native("native").unwrap();
            assert!(ExecutionOwner::is_managed_process(home, provider));
            assert!(ExecutionOwner::for_callback(home, provider, "native").is_none());
            assert!(ExecutionOwner::after_clear(home, provider, "new").is_none());
            assert!(ExecutionOwner::for_process(home, provider).is_none());
            // Simulate a dead supervisor. Its kernel locks have gone, the
            // provider is alive and the record still names its exact birth.
            let publication = lock._session_lock.published.take().unwrap();
            drop(lock);
            assert!(ConversationLock::acquire(home, provider, "other", Some("native")).is_err());
            assert!(ConversationLock::acquire(home, "codex", "parent", None).is_err());
            drop(publication);
            assert!(!ExecutionOwner::is_managed_process(home, provider));
            ConversationLock::acquire(home, provider, "parent", Some("native")).unwrap();
        }
    }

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

        // Provider selection cannot bypass a Longhouse session's owner.
        assert!(ConversationLock::acquire(home, "codex", "sess-1", None).is_err());
        // The same native id can mean different things to different providers.
        let _other = ConversationLock::acquire(home, "codex", "sess-2", Some("thread-1"))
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
            let native = format!("thread-{round}");
            let finishing =
                ConversationLock::acquire(&home, "codex", &session, Some(native.as_str())).unwrap();
            finishing.ending_when(|| true);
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
                Some(native.as_str()),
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
            .join("sess-1.lock");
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
    async fn an_ending_holder_that_never_lets_go_fails_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let held = ConversationLock::acquire(home, "pi", "sess-1", None).unwrap();
        held.ending_when(|| true);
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

    /// A parked (or still running) Console invocation holds its lock for as
    /// long as it lives. A start that meets it must fail at once, not wait out
    /// [`OWN_RELEASE_WAIT`] for a release that is not coming. The same owner,
    /// once it begins to end, is waited for, and the start then succeeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parked_owner_fails_a_start_at_once_and_an_ending_one_is_waited_for() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let owner = ConversationLock::acquire(&home, "claude", "sess-1", Some("thread-1")).unwrap();
        let ending = Arc::new(AtomicBool::new(false));
        let probe = ending.clone();
        owner.ending_when(move || probe.load(Ordering::SeqCst));

        for native in [Some("thread-1"), None] {
            let started = std::time::Instant::now();
            let error = ConversationLock::acquire_after_own_release(
                &home,
                "claude",
                "sess-1",
                native,
                OWN_RELEASE_WAIT,
            )
            .await
            .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "a parked owner made the start wait {:?}",
                started.elapsed()
            );
            let busy = error.downcast_ref::<ConversationLockBusy>().unwrap();
            assert!(busy.held_in_process && !busy.holder_ending);
        }
        // Another session's start never waits on this owner either.
        let started = std::time::Instant::now();
        assert!(ConversationLock::acquire_after_own_release(
            &home,
            "claude",
            "sess-2",
            Some("thread-1"),
            OWN_RELEASE_WAIT,
        )
        .await
        .is_err());
        assert!(started.elapsed() < Duration::from_millis(500));

        // The owner begins to end (its turn published the end) and lets go a
        // moment later; the start that came in between gets the lock.
        ending.store(true, Ordering::SeqCst);
        let monitor = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(owner);
        });
        let started = std::time::Instant::now();
        let next = ConversationLock::acquire_after_own_release(
            &home,
            "claude",
            "sess-1",
            Some("thread-1"),
            OWN_RELEASE_WAIT,
        )
        .await;
        assert!(next.is_ok(), "{:?}", next.err());
        assert!(started.elapsed() >= Duration::from_millis(50));
        monitor.await.unwrap();
    }

    #[test]
    fn distinct_ids_never_share_a_lock_file() {
        let ids = [
            "a.b",
            "a_b",
            "a/b",
            "a b",
            "ABC",
            "abc",
            "Abc",
            "",
            "empty",
            "../x",
            "ses_7a1B2c",
            "ses_7a1b2c",
        ];
        let keys: Vec<String> = ids.iter().map(|id| sanitize_key(id)).collect();
        for (i, left) in keys.iter().enumerate() {
            for (j, right) in keys.iter().enumerate().skip(i + 1) {
                assert_ne!(
                    left, right,
                    "{:?} and {:?} share a lock file",
                    ids[i], ids[j]
                );
            }
            // A case-insensitive disk folds case, so names must not differ by it alone.
            assert!(
                !left.bytes().any(|byte| byte.is_ascii_uppercase()),
                "{left}"
            );
            assert!(!left.contains('/'), "{left}");
            assert!(left.len() <= 128, "{left}");
        }
        // Session ids and plain provider ids stay readable.
        let uuid = "019c638d-0000-0000-0000-0000000000a1";
        assert_eq!(sanitize_key(uuid), uuid);
        assert_eq!(sanitize_key("claude"), "claude");
        assert_eq!(sanitize_key(&"x".repeat(500)).len(), 2 + 64);

        // And two such ids can be locked at once.
        let dir = tempfile::tempdir().unwrap();
        let _dotted =
            ConversationLock::acquire(dir.path(), "opencode", "a.b", Some("N.1")).unwrap();
        let _underscored =
            ConversationLock::acquire(dir.path(), "opencode", "a_b", Some("n_1")).unwrap();
    }

    /// A child forked while the ending owner held the lock shares its
    /// descriptor until it execs, so the file stays locked a moment after the
    /// owner drops its guard. The start waiting on that owner still gets the
    /// lock. Modelled here with a duplicated descriptor closed shortly after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_still_shared_with_a_spawning_child_is_retried_after_the_owner_lets_go() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let owner = ConversationLock::acquire(&home, "codex", "sess-1", None).unwrap();
        owner.ending_when(|| true);
        // SAFETY: duplicates a descriptor this test owns; closed below.
        // Close-on-exec, so a child another test spawns meanwhile does not
        // keep a copy for good.
        let shared = unsafe {
            libc::fcntl(
                owner._session_lock.file.as_ref().unwrap().as_raw_fd(),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        assert!(shared >= 0);
        let monitor = tokio::spawn(async move {
            tokio::task::yield_now().await;
            drop(owner);
            tokio::time::sleep(Duration::from_millis(150)).await;
            // SAFETY: the duplicate made above, closed once.
            unsafe { libc::close(shared) };
        });
        let next = ConversationLock::acquire_after_own_release(
            &home,
            "codex",
            "sess-1",
            None,
            OWN_RELEASE_WAIT,
        )
        .await;
        assert!(next.is_ok(), "{:?}", next.err());
        monitor.await.unwrap();
    }

    #[test]
    fn ending_debug_includes_struct_name() {
        let ending = Ending::default();
        assert!(format!("{ending:?}").contains("Ending"));
    }

    /// Dropping an unrelated lock within [`FORK_SHARED_LOCK_GRACE`] must retain
    /// another session's recent-release record so its fork-shared-descriptor
    /// retry still succeeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_another_lock_preserves_recent_release_grace_for_first_session() {
        use std::os::unix::io::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let first = ConversationLock::acquire(&home, "codex", "sess-a", None).unwrap();
        // SAFETY: duplicate descriptor owned by this test; closed below.
        let shared = unsafe {
            libc::fcntl(
                first._session_lock.file.as_ref().unwrap().as_raw_fd(),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        assert!(shared >= 0);
        // Drop first session (recording its release), then immediately acquire and drop
        // a second unrelated session (triggering `recently_released().retain(...)`).
        drop(first);
        let second = ConversationLock::acquire(&home, "codex", "sess-b", None).unwrap();
        drop(second);

        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            // SAFETY: closes the duplicate made above once.
            unsafe { libc::close(shared) };
        });
        let reacquired = ConversationLock::acquire_after_own_release(
            &home,
            "codex",
            "sess-a",
            None,
            OWN_RELEASE_WAIT,
        )
        .await;
        assert!(reacquired.is_ok(), "{:?}", reacquired.err());
        closer.await.unwrap();
    }

    #[test]
    fn handoff_for_restart_preserves_owner_and_adopt_recovered_reclaims_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let pid = unsafe { libc::getppid() } as u32;
        let lookup = |native| ExecutionOwner::for_callback(home, "claude", native);

        let mut lock =
            ConversationLock::acquire(home, "claude", "sess-1", Some("native-1")).unwrap();
        lock.publish_channel("run-1", pid, serde_json::json!({}))
            .unwrap();
        assert_eq!(lookup("native-1").unwrap().run_id, "run-1");

        // Graceful daemon restart: drop the flock without removing the owner file.
        lock.handoff_for_restart();
        drop(lock);
        let preserved = lookup("native-1").expect("restart handoff must preserve owner file");
        assert_eq!(preserved.run_id, "run-1");
        assert!(!preserved.detached);

        // Another launcher (or a recovery claiming a different PID or provider) is still blocked.
        assert!(ConversationLock::acquire(home, "claude", "sess-2", Some("native-1")).is_err());
        assert!(ConversationLock::acquire(home, "claude", "sess-1", None).is_err());
        assert!(ConversationLock::adopt_recovered(
            home,
            "claude",
            "sess-1",
            Some("native-1"),
            std::process::id(),
        )
        .is_err());
        assert!(ConversationLock::adopt_recovered(home, "codex", "sess-1", None, pid).is_err());

        // The restarted daemon adopts the exact live PID and refreshes ownership.
        let mut adopted =
            ConversationLock::adopt_recovered(home, "claude", "sess-1", Some("native-1"), pid)
                .unwrap();
        adopted
            .publish_channel("run-1", pid, serde_json::json!({}))
            .unwrap();
        let refreshed = lookup("native-1").unwrap();
        assert_eq!(refreshed.run_id, "run-1");
        assert_ne!(refreshed.generation, preserved.generation);

        // Once the recovered invocation closes normally, drop cleans up the owner file.
        drop(adopted);
        assert!(lookup("native-1").is_none());
        ConversationLock::acquire(home, "claude", "sess-1", Some("native-1")).unwrap();
    }

    #[test]
    fn published_owner_registry_tracks_live_pids_and_preserves_concurrent_shutdown_publications() {
        static HANDOFF_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = HANDOFF_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        struct ResetHandoff;
        impl Drop for ResetHandoff {
            fn drop(&mut self) {
                reset_daemon_restart_handoff_for_test();
            }
        }
        let _reset = ResetHandoff;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let pid = std::process::id();
        let owner_file = home
            .join("managed-local/conversation-locks/owners/cursor")
            .join(format!("{pid}.json"));

        let mut first =
            ConversationLock::acquire(home, "cursor", "sess-a", Some("native-a")).unwrap();
        first.publish_owner("run-a", pid).unwrap();
        assert!(published_owns_pid("cursor", pid));
        assert!(published_live_process_ids().contains(&pid));
        assert!(owner_file.is_file());

        // Enter daemon shutdown mode: both the existing publication AND a
        // concurrent publication created during shutdown must survive Drop.
        begin_daemon_restart_handoff();
        drop(first);
        assert!(!published_owns_pid("cursor", pid));
        assert!(
            owner_file.is_file(),
            "existing publication must survive daemon shutdown drop"
        );

        let mut second =
            ConversationLock::acquire(home, "opencode", "sess-b", Some("native-b")).unwrap();
        second.publish_owner("run-b", pid).unwrap();
        let second_file = home
            .join("managed-local/conversation-locks/owners/opencode")
            .join(format!("{pid}.json"));
        assert!(second_file.is_file());
        drop(second);
        assert!(
            second_file.is_file(),
            "publication made after shutdown handoff started must also survive Drop"
        );
    }
}
