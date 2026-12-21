//! Filesystem watcher for session files using the `notify` crate.
//!
//! Wraps `notify::recommended_watcher` (FSEvents on macOS, inotify on Linux)
//! with a tokio mpsc channel. Events are coalesced using a HashMap + flush
//! interval (throttle pattern, not debounce) to handle rapid JSONL appends
//! without starving.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::event::{CreateKind, DataChange, EventKind, ModifyKind, RenameMode};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::discovery::ProviderConfig;

/// Bounded channel capacity for file events.
const WATCHER_CHANNEL_CAPACITY: usize = 2048;

/// Valid session file extensions and SQLite sidecar suffixes emitted by providers.
const SESSION_EXTENSIONS: &[&str] = &["jsonl", "json", "db", "db-wal", "db-shm"];

fn has_session_extension(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SESSION_EXTENSIONS.contains(&e))
}

/// Temporary/swap file patterns and self-written status pulse files to ignore.
fn is_temp_file(path: &std::path::Path) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return true,
    };
    name.starts_with('.')
        || name.starts_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".tmp")
        || name.ends_with('~')
        || name.contains(".#")
        || name == "engine-status.json"
}

/// How long after a directory appears under a recursively watched root its
/// contents are listed. inotify reports nothing for files already inside a
/// new directory, and notify adds the new directory's watch only after this
/// callback has handled the batch that reported it, so a transcript created
/// and written in one burst in a new project directory raised no event at all
/// (the v0.1.98 upgrade check, 2026-12-08). A directory moved into place has
/// the same gap on every backend. Listing it once the watch is in place
/// covers both: what was already there is found here, anything written after
/// raises its own event.
const NEW_DIRECTORY_LIST_DELAY: Duration = Duration::from_millis(200);
/// Deepest a new directory is listed: Claude's nested subagent transcripts
/// (`discovery::provider_root_depth`).
const NEW_DIRECTORY_LIST_DEPTH: usize = 8;

/// The filtered, bounded hand-off from the OS watcher thread to the daemon.
#[derive(Clone)]
struct EventSink {
    tx: mpsc::Sender<WatcherEvent>,
    losses: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}

impl EventSink {
    fn deliver(&self, path: PathBuf) {
        // Bump watched dir_cache generation immediately on the OS
        // watcher thread (before extension/temp filtering, channel
        // coalescing, or bounded-channel drops) so cached managed
        // state snapshots never serve stale parses across a write.
        crate::dir_cache::notify_watched_dir_changed(&path);

        // Filter by extension
        if !has_session_extension(&path) {
            tracing::debug!(path = %path.display(), "Skipping watcher event path without session extension");
            return;
        }

        // Skip temp files
        if is_temp_file(&path) {
            tracing::debug!(path = %path.display(), "Skipping temporary watcher event path");
            return;
        }

        // Bounded send. If the OS watcher floods, reconciliation
        // scan repairs missed files.
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let display_path = path.display().to_string();
        let watcher_event = WatcherEvent {
            path,
            observed_at_ms,
            latest_observed_at_ms: observed_at_ms,
        };
        if self.tx.try_send(watcher_event).is_err() {
            self.losses.fetch_add(1, Ordering::Relaxed);
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            // Warn once per 1000 drops. This used to be an
            // ``eprintln!``, which put the only evidence of a
            // starved live lane on stderr in a rotating stdout log
            // where an operator reading the engine log could not see
            // it. A dropped event for a managed transcript is not
            // repaired reliably: the reconciliation scan that is
            // supposed to cover for it does not run while Live work
            // is pending, which is exactly the backlog state that
            // causes the flood.
            if n.is_multiple_of(1000) {
                tracing::warn!(
                    dropped_total = n,
                    path = %display_path,
                    "Watcher channel full; transcript events dropped (reconciliation scan repairs only when no Live work is pending)"
                );
            }
        }
    }
}

/// Directories an event says appeared: created, or renamed into place. The
/// source side of a rename no longer exists, so it is not one.
fn appeared_directories(event: &notify::Event) -> impl Iterator<Item = &PathBuf> {
    let appeared = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any
            ))
    );
    event
        .paths
        .iter()
        .filter(move |path| appeared && path.is_dir())
}

fn note_recursive_root(roots: &Mutex<Vec<PathBuf>>, root: &Path, mode: RecursiveMode) {
    if mode == RecursiveMode::Recursive {
        if let Ok(mut roots) = roots.lock() {
            roots.push(root.to_path_buf());
        }
    }
}

/// One thread that lists each new directory `NEW_DIRECTORY_LIST_DELAY` after
/// it appeared and delivers the session files already in it. It ends when the
/// watcher (the only sender) is dropped. `None` if the thread cannot start: the
/// watcher still runs, and the reconciliation walk is the backstop.
fn spawn_new_directory_lister(
    sink: EventSink,
    recursive_roots: Arc<Mutex<Vec<PathBuf>>>,
) -> Option<std::sync::mpsc::Sender<(Instant, PathBuf)>> {
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, PathBuf)>();
    let spawned = std::thread::Builder::new()
        .name("longhouse-new-dir-lister".to_string())
        .spawn(move || {
            while let Ok((appeared_at, dir)) = rx.recv() {
                let due = appeared_at + NEW_DIRECTORY_LIST_DELAY;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let watched = recursive_roots
                    .lock()
                    .is_ok_and(|roots| roots.iter().any(|root| dir.starts_with(root)));
                if !watched {
                    continue;
                }
                for entry in walkdir::WalkDir::new(&dir)
                    .min_depth(1)
                    .max_depth(NEW_DIRECTORY_LIST_DEPTH)
                    .into_iter()
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_type().is_file())
                {
                    sink.deliver(entry.into_path());
                }
            }
        });
    match spawned {
        Ok(_) => Some(tx),
        Err(error) => {
            tracing::warn!(%error, "Could not start the new-directory lister; files in new directories wait for the reconciliation walk");
            None
        }
    }
}

/// File watcher that delivers batches of changed session file paths.
pub struct SessionWatcher {
    pub(crate) omp_index: crate::discovery::OmpWatcherIndex,
    // Must stay alive — dropping stops the watcher.
    _watcher: RecommendedWatcher,
    rx: mpsc::Receiver<WatcherEvent>,
    /// Times the OS watcher said it may have missed a change: a backend error,
    /// a rescan flag (FSEvents `MustScanSubDirs`/dropped, inotify queue
    /// overflow) or an event dropped on a full channel. While it stands still,
    /// every change under a watched root has been delivered.
    losses: Arc<AtomicU64>,
    /// Roots watched recursively: a directory that appears under one of
    /// them has its contents listed (`spawn_new_directory_lister`).
    recursive_roots: Arc<Mutex<Vec<PathBuf>>>,
}

/// A filesystem change after provider/session filtering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatcherEvent {
    pub path: PathBuf,
    pub observed_at_ms: i64,
    pub latest_observed_at_ms: i64,
}

impl SessionWatcher {
    /// Start watching all provider directories.
    pub fn new(providers: &[ProviderConfig], managed_state_dirs: &[PathBuf]) -> Result<Self> {
        let (tx, rx) = mpsc::channel(WATCHER_CHANNEL_CAPACITY);
        let losses = Arc::new(AtomicU64::new(0));
        let sink = EventSink {
            tx,
            losses: losses.clone(),
            dropped: Arc::new(AtomicU64::new(0)),
        };
        let recursive_roots: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let lister = spawn_new_directory_lister(sink.clone(), recursive_roots.clone());

        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let event = match res {
                    Ok(e) => e,
                    Err(_) => {
                        sink.losses.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                };
                if event.need_rescan() {
                    sink.losses.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(lister) = &lister {
                    for dir in appeared_directories(&event) {
                        // A closed lister only means the watcher is shutting down.
                        let _ = lister.send((Instant::now(), dir.clone()));
                    }
                }

                // Filter to content-change events only
                match event.kind {
                    EventKind::Modify(ModifyKind::Data(
                        DataChange::Content | DataChange::Size | DataChange::Any,
                    ))
                    | EventKind::Modify(ModifyKind::Data(_))
                    | EventKind::Create(CreateKind::File | CreateKind::Any)
                    | EventKind::Modify(ModifyKind::Name(_)) => {}
                    // Accept Any (some backends don't differentiate)
                    EventKind::Modify(ModifyKind::Any) => {}
                    _ => return,
                }

                for path in event.paths {
                    sink.deliver(path);
                }
            })?;

        // Watch all provider root directories recursively
        for provider in providers {
            if provider.root.exists() {
                let mode = root_watch_mode(provider.name);
                watcher.watch(&provider.root, mode)?;
                note_recursive_root(&recursive_roots, &provider.root, mode);
                tracing::info!(
                    "Watching {} for {} sessions",
                    provider.root.display(),
                    provider.name
                );
            }
        }
        for state_dir in managed_state_dirs {
            if state_dir.exists() && !provider_owns_root(providers, state_dir) {
                watcher.watch(state_dir, RecursiveMode::Recursive)?;
                note_recursive_root(&recursive_roots, state_dir, RecursiveMode::Recursive);
                tracing::info!(
                    path = %state_dir.display(),
                    "Watching managed provider state"
                );
            }
        }

        Ok(Self {
            omp_index: Default::default(),
            _watcher: watcher,
            rx,
            losses,
            recursive_roots,
        })
    }

    /// How many possible misses the OS watcher has reported so far
    /// (see [`SessionWatcher::losses`]).
    pub fn loss_count(&self) -> u64 {
        self.losses.load(Ordering::Relaxed)
    }

    /// Watch an auxiliary directory non-recursively (e.g. outbox, status slots,
    /// or the agent root for WAL/scope changes) so the daemon can wake on
    /// FSEvents instead of polling at 100 ms intervals.
    pub fn watch_nonrecursive(&mut self, dir: &Path) -> Result<()> {
        if dir.exists() {
            self._watcher.watch(dir, RecursiveMode::NonRecursive)?;
            tracing::debug!(path = %dir.display(), "Watching auxiliary daemon directory");
        }
        Ok(())
    }

    /// Enroll provider stores created after the Machine Agent started.
    /// Keep failed registrations absent so the next refresh can retry them.
    pub fn refresh_provider_roots(
        &mut self,
        providers: &mut Vec<ProviderConfig>,
        candidates: &mut Vec<ProviderConfig>,
    ) -> bool {
        let mut added = false;
        let mut index = 0;
        while index < candidates.len() {
            let Ok(root) = candidates[index].root.canonicalize() else {
                index += 1;
                continue;
            };
            if providers
                .iter()
                .any(|known| known.root == root && known.name == candidates[index].name)
            {
                candidates.swap_remove(index);
                continue;
            }
            let mode = root_watch_mode(candidates[index].name);
            match self._watcher.watch(&root, mode) {
                Ok(()) => {
                    note_recursive_root(&self.recursive_roots, &root, mode);
                    let mut provider = candidates.swap_remove(index);
                    provider.root = root;
                    tracing::info!(provider = provider.name, path = %provider.root.display(), "Enrolled new provider transcript root");
                    self.omp_index = Default::default();
                    providers.push(provider);
                    added = true;
                }
                Err(error) => {
                    tracing::warn!(path = %root.display(), %error, "Could not watch new provider transcript root");
                    index += 1;
                }
            }
        }
        added
    }

    /// Stop watching the roots `keep` refuses and forget them. Returns them.
    pub fn drop_provider_roots(
        &mut self,
        providers: &mut Vec<ProviderConfig>,
        keep: impl Fn(&ProviderConfig) -> bool,
    ) -> Vec<PathBuf> {
        let mut dropped = Vec::new();
        providers.retain(|provider| {
            let kept = keep(provider);
            if !kept {
                tracing::info!(provider = provider.name, path = %provider.root.display(), "Stopped reading a provider transcript root");
                dropped.push(provider.root.clone());
            }
            kept
        });
        for root in &dropped {
            // Events that still arrive are for no known provider and are skipped.
            if let Err(error) = self._watcher.unwatch(root) {
                tracing::debug!(path = %root.display(), %error, "Could not unwatch a dropped root");
            }
        }
        if let Ok(mut roots) = self.recursive_roots.lock() {
            roots.retain(|root| !dropped.contains(root));
        }
        dropped
    }

    /// Await the next filesystem event from the OS watcher thread.
    ///
    /// Returns `None` only if the channel has been closed (watcher dropped),
    /// which signals daemon shutdown.
    pub async fn next_event(&mut self) -> Option<WatcherEvent> {
        self.rx.recv().await
    }

    /// Drain the currently buffered watcher events and coalesce them with
    /// `first`. The caller owns any wait/coalescing policy before this point.
    pub fn collect_ready_batch(&mut self, first: WatcherEvent) -> Vec<WatcherEvent> {
        let mut batch: HashMap<PathBuf, (i64, i64)> = HashMap::new();
        batch.insert(
            first.path,
            (first.observed_at_ms, first.latest_observed_at_ms),
        );

        while let Ok(event) = self.rx.try_recv() {
            batch
                .entry(event.path)
                .and_modify(|(first_observed, latest_observed)| {
                    *first_observed = (*first_observed).min(event.observed_at_ms);
                    *latest_observed = (*latest_observed).max(event.latest_observed_at_ms);
                })
                .or_insert((event.observed_at_ms, event.latest_observed_at_ms));
        }

        coalesced_batch_to_events(batch)
    }
}

fn provider_owns_root(providers: &[ProviderConfig], path: &Path) -> bool {
    // A root watched without recursion does not see inside a state directory.
    providers.iter().any(|provider| {
        path.starts_with(&provider.root)
            && root_watch_mode(provider.name) == RecursiveMode::Recursive
    })
}

/// A provider root whose sources sit directly in it is watched without recursion
/// (`discovery::provider_root_depth`).
fn root_watch_mode(provider: &str) -> RecursiveMode {
    if crate::discovery::provider_root_depth(provider) <= 1 {
        RecursiveMode::NonRecursive
    } else {
        RecursiveMode::Recursive
    }
}

fn coalesced_batch_to_events(batch: HashMap<PathBuf, (i64, i64)>) -> Vec<WatcherEvent> {
    let mut events: Vec<_> = batch
        .into_iter()
        .map(
            |(path, (observed_at_ms, latest_observed_at_ms))| WatcherEvent {
                path,
                observed_at_ms,
                latest_observed_at_ms,
            },
        )
        .collect();
    events.sort_by(|a, b| a.path.cmp(&b.path));
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_bounded_channel_drops_not_panics() {
        // Create a bounded channel directly — fill it, then verify try_send fails gracefully
        let (tx, mut rx) = mpsc::channel::<WatcherEvent>(2);

        // Fill the channel
        tx.try_send(WatcherEvent {
            path: PathBuf::from("/a"),
            observed_at_ms: 1,
            latest_observed_at_ms: 1,
        })
        .unwrap();
        tx.try_send(WatcherEvent {
            path: PathBuf::from("/b"),
            observed_at_ms: 2,
            latest_observed_at_ms: 2,
        })
        .unwrap();

        // Third send should fail (channel full), not panic
        let result = tx.try_send(WatcherEvent {
            path: PathBuf::from("/c"),
            observed_at_ms: 3,
            latest_observed_at_ms: 3,
        });
        assert!(result.is_err(), "Full channel should reject send");

        // Drain to verify first two got through
        assert_eq!(
            rx.try_recv().unwrap(),
            WatcherEvent {
                path: PathBuf::from("/a"),
                observed_at_ms: 1,
                latest_observed_at_ms: 1
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            WatcherEvent {
                path: PathBuf::from("/b"),
                observed_at_ms: 2,
                latest_observed_at_ms: 2
            }
        );
        assert!(
            rx.try_recv().is_err(),
            "Channel should be empty after drain"
        );
    }

    #[test]
    fn test_coalesced_batch_preserves_first_and_latest_observed_times() {
        let mut batch = HashMap::new();
        batch.insert(PathBuf::from("/b.jsonl"), (2, 5));
        batch.insert(PathBuf::from("/a.jsonl"), (1, 9));

        let events = coalesced_batch_to_events(batch);

        assert_eq!(
            events,
            vec![
                WatcherEvent {
                    path: PathBuf::from("/a.jsonl"),
                    observed_at_ms: 1,
                    latest_observed_at_ms: 9,
                },
                WatcherEvent {
                    path: PathBuf::from("/b.jsonl"),
                    observed_at_ms: 2,
                    latest_observed_at_ms: 5,
                },
            ]
        );
    }

    #[tokio::test]
    async fn provider_created_after_start_delivers_native_file_events() {
        // FSEvents can omit the system temporary tree. Keep this OS-event
        // fixture on the source volume, where provider archives are watched.
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = temp.path().join("new-provider").join("sessions");
        let mut providers = Vec::new();
        let mut watcher = SessionWatcher::new(&providers, &[]).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        assert!(watcher.refresh_provider_roots(
            &mut providers,
            &mut vec![ProviderConfig {
                name: "codex",
                root: root.clone(),
                extension: "jsonl",
            }],
        ));
        // FSEvents registration is asynchronous; give the native watcher a
        // full scheduling interval before exercising the newly enrolled root.
        #[cfg(target_os = "macos")]
        std::thread::sleep(std::time::Duration::from_secs(1));
        let path = root.join("new-session.jsonl");
        // Native backends can coalesce initial creation until a later write.
        // Exercise a live source; the oracle is still a real OS notification.
        let observed = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut writes = tokio::time::interval(std::time::Duration::from_millis(100));
            loop {
                tokio::select! {
                    event = watcher.next_event() => break event.unwrap(),
                    _ = writes.tick() => {
                        let mut source = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)
                            .unwrap();
                        std::io::Write::write_all(&mut source, b"{\"type\":\"session_meta\"}\n")
                            .unwrap();
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            observed.path.canonicalize().unwrap(),
            path.canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn a_dropped_root_is_forgotten_and_can_be_enrolled_again() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = |name: &str| {
            let path = temp.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            ProviderConfig {
                name: "claude",
                root: path.canonicalize().unwrap(),
                extension: "jsonl",
            }
        };
        let (kept, second) = (root("default"), root("second"));
        let mut providers = vec![kept.clone(), second.clone()];
        let mut watcher = SessionWatcher::new(&providers, &[]).unwrap();
        let dropped =
            watcher.drop_provider_roots(&mut providers, |provider| provider.root == kept.root);
        assert_eq!(dropped, vec![second.root.clone()]);
        assert_eq!(providers.len(), 1);
        assert_eq!(*watcher.recursive_roots.lock().unwrap(), vec![kept.root]);
        assert!(watcher.refresh_provider_roots(&mut providers, &mut vec![second]));
        assert_eq!(providers.len(), 2);
    }

    /// Wait for the watcher to deliver `expected`, ignoring other paths.
    async fn delivered(watcher: &mut SessionWatcher, expected: &Path) -> bool {
        let expected = expected.canonicalize().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = watcher.next_event().await.unwrap();
                if event.path.canonicalize().ok().as_deref() == Some(expected.as_path()) {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    fn claude_root(temp: &tempfile::TempDir) -> Vec<ProviderConfig> {
        let root = temp.path().join("projects");
        std::fs::create_dir_all(&root).unwrap();
        vec![ProviderConfig {
            name: "claude",
            root,
            extension: "jsonl",
        }]
    }

    /// A project directory that arrives with its transcript already written
    /// (moved into place) raises one event, for the directory. No backend
    /// reports the file inside it, so before the new-directory lister this
    /// transcript waited for the reconciliation walk (up to 30 minutes).
    #[tokio::test]
    async fn a_transcript_in_a_directory_moved_into_a_root_is_delivered() {
        // FSEvents can omit the system temporary tree; stay on the source volume.
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let providers = claude_root(&temp);
        let mut watcher = SessionWatcher::new(&providers, &[]).unwrap();
        #[cfg(target_os = "macos")]
        std::thread::sleep(Duration::from_secs(1));

        let staged = temp.path().join("staging").join("upgrade-test");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("moved.jsonl"), b"{\"type\":\"user\"}\n").unwrap();
        let project = providers[0].root.join("upgrade-test");
        std::fs::rename(&staged, &project).unwrap();

        assert!(
            delivered(&mut watcher, &project.join("moved.jsonl")).await,
            "a transcript inside a directory moved into the root raised no event"
        );
    }

    /// The v0.1.98 upgrade check: a new project directory and a transcript
    /// written into it in one burst, never appended again. On inotify the
    /// file can land before the directory's watch exists.
    #[tokio::test]
    async fn a_transcript_written_at_once_into_a_new_directory_is_delivered() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let providers = claude_root(&temp);
        let mut watcher = SessionWatcher::new(&providers, &[]).unwrap();
        #[cfg(target_os = "macos")]
        std::thread::sleep(Duration::from_secs(1));

        let project = providers[0].root.join("new-project");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join("burst.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();

        assert!(
            delivered(&mut watcher, &transcript).await,
            "a transcript written at once into a new directory raised no event"
        );
    }

    /// A directory that appears under a root watched without recursion is
    /// not listed: that provider's sources sit directly in its root.
    #[tokio::test]
    async fn a_directory_under_a_non_recursive_root_is_not_listed() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = temp.path().join("opencode");
        std::fs::create_dir_all(&root).unwrap();
        let providers = vec![ProviderConfig {
            name: "opencode",
            root: root.clone(),
            extension: "db",
        }];
        let mut watcher = SessionWatcher::new(&providers, &[]).unwrap();
        #[cfg(target_os = "macos")]
        std::thread::sleep(Duration::from_secs(1));

        let staged = temp.path().join("staging").join("storage");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("part.json"), b"{}").unwrap();
        std::fs::rename(&staged, root.join("storage")).unwrap();

        let inner = root.join("storage").join("part.json");
        let listed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = watcher.next_event().await.unwrap();
                if event.path.ends_with("storage/part.json") {
                    return event.path;
                }
            }
        })
        .await;
        assert!(listed.is_err(), "{} was listed", inner.display());
    }

    #[test]
    fn test_opencode_sqlite_files_pass_extension_filter() {
        assert!(has_session_extension(std::path::Path::new("opencode.db")));
        assert!(has_session_extension(std::path::Path::new(
            "opencode.db-wal"
        )));
        assert!(has_session_extension(std::path::Path::new(
            "opencode.db-shm"
        )));
    }
}
