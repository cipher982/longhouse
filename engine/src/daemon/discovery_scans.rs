//! Discovery, inventory and reconciliation scans that find sources to ship.

use super::*;

pub(super) fn enqueue_discovered_files(
    scheduler: &mut PathScheduler,
    all_files: Vec<discovery::DiscoveredFile>,
    priority: WorkPriority,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
) -> usize {
    let source = discovery_observation_source(priority);
    let mut count = 0;
    for file in all_files {
        if retry_admission_open(&file.path, deferred_retries) {
            let observed_at_ms = if priority == WorkPriority::Scan {
                file.modified_at_ms
            } else {
                now_ms()
            };
            scheduler.enqueue_observed(file.path, file.provider, priority, source, observed_at_ms);
            count += 1;
        }
    }
    count
}

pub(super) fn retry_admission_open(
    path: &Path,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
) -> bool {
    let Some(retry) = deferred_retries.get(path) else {
        return true;
    };
    if retry.due_at > Instant::now() {
        return retry.session_only;
    }
    deferred_retries.remove(path);
    true
}

pub(super) fn maybe_seal_history_reconciliation(
    conn: &mut rusqlite::Connection,
    open: &mut Option<OpenHistoryReconciliation>,
    scheduler: &PathScheduler,
    deferred_retries: &HashMap<PathBuf, DeferredRetry>,
    discovery_idle: bool,
) {
    let Some(attempt) = open.as_mut() else {
        return;
    };
    let history_retry_pending = deferred_retries
        .values()
        .any(|retry| retry.priority != WorkPriority::Live);
    if !attempt.remaining_paths.is_empty()
        || !discovery_idle
        || scheduler.has_pending_priority(WorkPriority::Scan)
        || scheduler.has_pending_priority(WorkPriority::Retry)
        || history_retry_pending
    {
        return;
    }
    if attempt
        .last_unsealed_check
        .is_some_and(|at| at.elapsed() < super::HISTORY_SEAL_RECHECK_INTERVAL)
    {
        return;
    }
    let attempt_id = attempt.attempt_id;
    match crate::state::source_inventory::try_seal_reconciliation(conn, attempt_id) {
        Ok(true) => {
            tracing::info!(
                attempt_id,
                "Sealed durable transcript reconciliation coverage"
            );
            *open = None;
        }
        Ok(false) => attempt.last_unsealed_check = Some(Instant::now()),
        Err(error) => tracing::warn!(
            attempt_id,
            error = %error,
            "Failed to seal durable transcript reconciliation coverage"
        ),
    }
}

/// Say how much local history the import scope is keeping out of a scan, so a
/// machine that ships less than its disk holds explains itself in the log. The
/// periodic scan repeats the same fact every few minutes, so only the scans
/// that mean something (startup, a scope change) say it at info.
pub(super) fn log_scope_exclusions(
    reason: &str,
    excluded: &std::collections::BTreeMap<&'static str, u64>,
) {
    let total: u64 = excluded.values().sum();
    if total == 0 {
        return;
    }
    if reason == "reconciliation scan" {
        tracing::debug!(
            excluded_sources = total,
            ?excluded,
            "Import scope excluded local sources"
        );
    } else {
        tracing::info!(
            reason,
            excluded_sources = total,
            ?excluded,
            "Import scope kept local sources out of this scan; widen it with `longhouse machine scope`"
        );
    }
}

pub(super) fn discovery_observation_source(priority: WorkPriority) -> &'static str {
    match priority {
        WorkPriority::Scan => "reconciliation_scan",
        _ => "discovery_scan",
    }
}

pub(super) fn start_discovery_task(
    discovery_tasks: &mut JoinSet<DiscoveryTaskResult>,
    providers: &[ProviderConfig],
    priority: WorkPriority,
    reason: &'static str,
) {
    let providers = providers.to_vec();
    discovery_tasks.spawn_blocking(move || {
        let scan = discovery::discover_all_files_with_inventory(&providers);
        log_scope_exclusions(reason, &scan.excluded_by_scope);
        DiscoveryTaskResult {
            files: scan.files,
            inventory: scan.inventory,
            enqueue_files: true,
            priority,
            reason,
        }
    });
}

pub(super) fn start_inventory_task(
    discovery_tasks: &mut JoinSet<DiscoveryTaskResult>,
    providers: &[ProviderConfig],
) {
    let providers = providers.to_vec();
    discovery_tasks.spawn_blocking(move || {
        let scan = discovery::discover_all_files_with_inventory(&providers);
        log_scope_exclusions("startup inventory", &scan.excluded_by_scope);
        DiscoveryTaskResult {
            files: Vec::new(),
            inventory: scan.inventory,
            enqueue_files: false,
            priority: WorkPriority::Scan,
            reason: "startup inventory",
        }
    });
}

/// A reconciliation scan deferred by Live work runs anyway once this many
/// fallback intervals have passed since the last one started.
pub(super) const SCAN_OVERDUE_INTERVALS: u32 = 3;

#[cfg(test)]
pub(super) fn maybe_start_reconciliation_scan(
    discovery_tasks: &mut JoinSet<DiscoveryTaskResult>,
    providers: &[ProviderConfig],
    scheduler: &PathScheduler,
    deferred_retries: &HashMap<PathBuf, DeferredRetry>,
    archive_repair_mode: ArchiveRepairMode,
    reason: &'static str,
) {
    maybe_start_reconciliation_scan_unless_live(
        discovery_tasks,
        providers,
        scheduler,
        deferred_retries,
        archive_repair_mode,
        reason,
        false,
    );
}

/// Start a reconciliation scan unless one is running or pending, archive
/// repair is paused, or Live work is pending and the scan is not `overdue`.
/// Returns whether one started.
pub(super) fn maybe_start_reconciliation_scan_unless_live(
    discovery_tasks: &mut JoinSet<DiscoveryTaskResult>,
    providers: &[ProviderConfig],
    scheduler: &PathScheduler,
    deferred_retries: &HashMap<PathBuf, DeferredRetry>,
    archive_repair_mode: ArchiveRepairMode,
    reason: &'static str,
    overdue: bool,
) -> bool {
    if archive_repair_is_paused(archive_repair_mode) {
        tracing::debug!(
            reason,
            "Skipping reconciliation scan because archive repair is paused"
        );
        return false;
    }

    if !discovery_tasks.is_empty() {
        tracing::debug!(
            reason,
            "Skipping reconciliation scan because discovery is still running"
        );
        return false;
    }

    if scheduler.has_pending_priority(WorkPriority::Scan) {
        tracing::debug!(
            reason,
            "Skipping reconciliation scan because one is already pending"
        );
        return false;
    }

    let live_retry_pending = deferred_retries
        .values()
        .any(|retry| retry.priority == WorkPriority::Live);
    if (scheduler.has_pending_priority(WorkPriority::Live) || live_retry_pending) && !overdue {
        tracing::debug!(
            reason,
            "Skipping reconciliation scan while live local work is pending"
        );
        return false;
    }
    if overdue && scheduler.has_pending_priority(WorkPriority::Live) {
        tracing::info!(
            reason,
            "Starting an overdue reconciliation scan alongside pending live work"
        );
    }

    tracing::debug!(reason, "Starting reconciliation scan in background");
    start_discovery_task(discovery_tasks, providers, WorkPriority::Scan, reason);
    true
}

/// Try the startup reconciliation scan. Returns whether it is still owed: it
/// is not when it started, when archive repair is paused, or when another
/// reconciliation scan is already queued.
pub(super) fn start_startup_reconciliation(
    discovery_tasks: &mut JoinSet<DiscoveryTaskResult>,
    providers: &[ProviderConfig],
    scheduler: &PathScheduler,
    deferred_retries: &HashMap<PathBuf, DeferredRetry>,
    archive_repair_mode: ArchiveRepairMode,
) -> bool {
    let started = maybe_start_reconciliation_scan_unless_live(
        discovery_tasks,
        providers,
        scheduler,
        deferred_retries,
        archive_repair_mode,
        "startup reconciliation",
        false,
    );
    !started
        && !archive_repair_is_paused(archive_repair_mode)
        && !scheduler.has_pending_priority(WorkPriority::Scan)
}

/// How often the bound working set is reconciled.
/// Live updates arrive via FSEvents/outbox; this fallback catches missed wakes
/// well below `STARVED_LIVE_TRANSCRIPT_STALE_SECONDS` (120 s) without statting
/// 1,500+ historical bindings every second.
pub(super) const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);

/// How many fallback intervals the periodic reconciliation walk waits while the
/// watcher reports no possible miss (30 minutes at the default 5-minute
/// interval; a harness that asks for 2 s scans still gets one every 12 s).
///
/// The walk exists to repair changes the watcher did not deliver. Every
/// provider root is watched recursively, so a settled source that is appended
/// to again raises an event and ships on the live lane; the walk itself opens
/// every directory under every root (33,000 on cinder, 2026-12-06: ~2.7 s of
/// CPU per pass, most of the engine's idle cost at a 5-minute cadence). When
/// the watcher reports an error, a rescan flag or a dropped event, the next
/// fallback tick walks as before; otherwise this long cadence is the backstop
/// for a miss the OS did not admit to.
pub(super) const WATCHED_RECONCILIATION_INTERVALS: u32 = 6;

/// Whether a periodic (fallback-timer) reconciliation walk should run.
pub(super) fn periodic_scan_due(
    watcher_complete: bool,
    since_last_scan: Duration,
    fallback_interval: Duration,
) -> bool {
    !watcher_complete || since_last_scan >= fallback_interval * WATCHED_RECONCILIATION_INTERVALS
}

/// Maximum time a settled source's metadata stamp is trusted during periodic
/// reconciliation scans before forcing a full re-verification pass.
const SETTLED_FULL_VERIFY_INTERVAL: Duration = Duration::from_secs(3600);
/// Window of recently modified sources invalidated when an active provider's
/// observation/heartbeat state changes (e.g. Claude channel heartbeats or
/// Antigravity hook sessions). Historical files older than this window have
/// already been reconciled and any future resume mutates their file stamp.
const RECENT_STATE_INVALIDATION_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SETTLED_SCAN_ENTRIES: usize = 50_000;

/// Snapshot of per-provider generation counters captured before a path job
/// runs so a full or recent invalidation arriving mid-job prevents the
/// completing job from recording a stale settled entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProviderClaimSnapshot {
    full: u64,
    recent: u64,
}

struct ProviderClaimSlot {
    full: std::sync::atomic::AtomicU64,
    recent: std::sync::atomic::AtomicU64,
}

impl Default for ProviderClaimSlot {
    fn default() -> Self {
        Self {
            full: std::sync::atomic::AtomicU64::new(1),
            recent: std::sync::atomic::AtomicU64::new(1),
        }
    }
}

/// Lock-free per-provider generation counters incremented whenever ownership
/// claims, import scope, or watched roots change.
///
/// Path jobs snapshot `current(provider)` before shipping so a claim change
/// arriving mid-job prevents that job from recording a stale settled entry
/// without disturbing unrelated providers.
#[derive(Default)]
pub(super) struct ProviderClaimGenerations {
    claude: ProviderClaimSlot,
    codex: ProviderClaimSlot,
    cursor: ProviderClaimSlot,
    omp: ProviderClaimSlot,
    pi: ProviderClaimSlot,
    opencode: ProviderClaimSlot,
    antigravity: ProviderClaimSlot,
    other: ProviderClaimSlot,
}

impl ProviderClaimGenerations {
    fn slot(&self, provider: &str) -> &ProviderClaimSlot {
        match provider {
            "claude" => &self.claude,
            "codex" => &self.codex,
            "cursor" => &self.cursor,
            "omp" => &self.omp,
            "pi" => &self.pi,
            "opencode" => &self.opencode,
            "antigravity" => &self.antigravity,
            _ => &self.other,
        }
    }

    pub(super) fn current(&self, provider: &str) -> ProviderClaimSnapshot {
        let slot = self.slot(provider);
        ProviderClaimSnapshot {
            full: slot.full.load(std::sync::atomic::Ordering::Acquire),
            recent: slot.recent.load(std::sync::atomic::Ordering::Acquire),
        }
    }

    pub(super) fn bump_provider(&self, provider: &str) {
        self.slot(provider)
            .full
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub(super) fn bump_provider_recent(&self, provider: &str) {
        self.slot(provider)
            .recent
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub(super) fn bump_all(&self) {
        for slot in [
            &self.claude,
            &self.codex,
            &self.cursor,
            &self.omp,
            &self.pi,
            &self.opencode,
            &self.antigravity,
            &self.other,
        ] {
            slot.full.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    pub(super) fn bump_all_recent(&self) {
        for slot in [
            &self.claude,
            &self.codex,
            &self.cursor,
            &self.omp,
            &self.pi,
            &self.opencode,
            &self.antigravity,
            &self.other,
        ] {
            slot.recent
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

#[derive(Clone, Copy)]
struct SettledScanEntry {
    provider: &'static str,
    stamp: discovery::SourceScanStamp,
    full_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ManagedStateInvalidation {
    Ignore,
    Global,
    RecentAll,
    FullProvider(&'static str),
    RecentProvider(&'static str),
    ClaimTargeted {
        provider: &'static str,
        full_provider: bool,
        source_path: Option<PathBuf>,
    },
}

#[derive(serde::Deserialize)]
struct ManagedClaimHint {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    source_path: Option<String>,
}

fn canonical_provider_name(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "cursor" => Some("cursor"),
        "omp" | "oh-my-pi" | "pi-omp" => Some("omp"),
        "pi" => Some("pi"),
        "opencode" => Some("opencode"),
        "antigravity" => Some("antigravity"),
        _ => None,
    }
}

/// Classify a change inside `managed-local/claims` or `agent/turn-claims`
/// without flushing all 10,000+ historical settled sources on every Console
/// turn or session end.
///
/// Ignore lock and WAL changes. Claim files and binding hints scope
/// invalidation to their named provider (plus exact-path invalidation on
/// `source_path` so adopting an older >24h source still takes effect
/// immediately). Deleted or transiently unreadable claim files fall back to
/// `RecentAll` (24h window) so active sessions are re-checked without wiping
/// months-old settled history.
fn classify_claim_file_change(path: &Path) -> ManagedStateInvalidation {
    if !matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("json" | "binding")
    ) {
        return ManagedStateInvalidation::Ignore;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return ManagedStateInvalidation::RecentAll;
    };
    let Ok(hint) = serde_json::from_slice::<ManagedClaimHint>(&bytes) else {
        return ManagedStateInvalidation::RecentAll;
    };
    let Some(provider) = hint.provider.as_deref().and_then(canonical_provider_name) else {
        return ManagedStateInvalidation::RecentAll;
    };
    let source_path = hint
        .source_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    // OpenCode stores all sessions in one SQLite DB file, so invalidating the
    // whole provider costs one file and guarantees rebinding regardless of age.
    let full_provider = provider == "opencode";
    ManagedStateInvalidation::ClaimTargeted {
        provider,
        full_provider,
        source_path,
    }
}

fn recent_cutoff_nanos(window: Duration) -> i128 {
    SystemTime::now()
        .checked_sub(window)
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// Classify a watched managed-state path relative to its managed root
/// (`managed-local`, `.claude`, `agent`, or `run`) so unrelated ancestor
/// components like `/Users/pi/...` can never misclassify an unknown directory.
fn classify_managed_state_change(path: &Path) -> ManagedStateInvalidation {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();

    // Check `managed-local` first (handles both `~/.longhouse/managed-local/...`
    // and `~/.claude/managed-local/opencode-server/...`).
    if let Some(idx) = parts.iter().rposition(|&part| part == "managed-local") {
        let sub = &parts[idx + 1..];
        return match sub.first().copied() {
            Some("claims") => classify_claim_file_change(path),
            Some("cursor-helm" | "cursor" | "cursor-console") => {
                ManagedStateInvalidation::FullProvider("cursor")
            }
            Some("omp-helm" | "omp" | "omp-console") => {
                ManagedStateInvalidation::FullProvider("omp")
            }
            Some("pi-helm" | "pi" | "pi-console") => ManagedStateInvalidation::FullProvider("pi"),
            Some("opencode" | "opencode-server" | "opencode-console") => {
                ManagedStateInvalidation::FullProvider("opencode")
            }
            Some("contracts") => match sub.get(1).copied() {
                Some("codex") => ManagedStateInvalidation::FullProvider("codex"),
                Some("claude") => ManagedStateInvalidation::FullProvider("claude"),
                Some("cursor") => ManagedStateInvalidation::FullProvider("cursor"),
                Some("omp") => ManagedStateInvalidation::FullProvider("omp"),
                Some("pi") => ManagedStateInvalidation::FullProvider("pi"),
                Some("opencode") => ManagedStateInvalidation::FullProvider("opencode"),
                Some("antigravity") => ManagedStateInvalidation::FullProvider("antigravity"),
                _ => ManagedStateInvalidation::Global,
            },
            Some("antigravity" | "antigravity-console") => {
                ManagedStateInvalidation::RecentProvider("antigravity")
            }
            Some("codex-bridge" | "codex" | "codex-console") => {
                ManagedStateInvalidation::RecentProvider("codex")
            }
            Some(
                "claude-channel" | "claude" | "claude-console" | "claude-print" | "claude-mod",
            ) => ManagedStateInvalidation::RecentProvider("claude"),
            _ => ManagedStateInvalidation::Global,
        };
    }

    if let Some(idx) = parts.iter().rposition(|&part| part == ".claude") {
        if matches!(parts.get(idx + 1).copied(), Some("channels")) {
            return ManagedStateInvalidation::RecentProvider("claude");
        }
    }

    if let Some(idx) = parts.iter().rposition(|&part| part == "run") {
        if matches!(parts.get(idx + 1).copied(), Some("claude-mcp")) {
            return ManagedStateInvalidation::RecentProvider("claude");
        }
    }

    if let Some(idx) = parts.iter().rposition(|&part| part == "agent") {
        if matches!(parts.get(idx + 1).copied(), Some("turn-claims")) {
            return classify_claim_file_change(path);
        }
    }

    // Conservative fallback: any unrecognized managed-state path invalidates
    // all providers rather than silently skipping.
    ManagedStateInvalidation::Global
}

/// Tracks sources already verified `reconciled_to_head` at a rested metadata
/// stamp `(inode, len, mtime, ctime, wal)` so 5-minute reconciliation scans
/// enqueue only sources that actually changed rather than all 10,000+ historical
/// files on disk.
pub(super) struct SettledScanCache {
    entries: HashMap<PathBuf, SettledScanEntry>,
    claim_generations: Arc<ProviderClaimGenerations>,
    last_full_verify_at: Instant,
}

impl SettledScanCache {
    pub(super) fn new(claim_generations: Arc<ProviderClaimGenerations>) -> Self {
        Self {
            entries: HashMap::new(),
            claim_generations,
            last_full_verify_at: Instant::now(),
        }
    }

    #[cfg(test)]
    pub(super) fn default_for_test() -> Self {
        Self::new(Arc::new(ProviderClaimGenerations::default()))
    }

    #[cfg(test)]
    pub(super) fn current_claim_generation(&self, provider: &str) -> ProviderClaimSnapshot {
        self.claim_generations.current(provider)
    }

    pub(super) fn record_settled(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        stamp: Option<discovery::SourceScanStamp>,
        job_claim_generation: ProviderClaimSnapshot,
    ) {
        let current = self.claim_generations.current(provider);
        if job_claim_generation.full != current.full {
            self.entries.remove(&path);
            return;
        }
        let Some(stamp) = stamp.filter(|s| s.at_rest) else {
            self.entries.remove(&path);
            return;
        };
        if job_claim_generation.recent != current.recent
            && stamp.modified_nanos.max(stamp.wal_modified_nanos)
                >= recent_cutoff_nanos(RECENT_STATE_INVALIDATION_WINDOW)
        {
            self.entries.remove(&path);
            return;
        }
        if self.entries.len() >= MAX_SETTLED_SCAN_ENTRIES && !self.entries.contains_key(&path) {
            self.entries.clear();
        }
        self.entries.insert(
            path,
            SettledScanEntry {
                provider,
                stamp,
                full_generation: current.full,
            },
        );
    }

    pub(super) fn is_settled(&self, file: &discovery::DiscoveredFile) -> bool {
        let Some(stamp) = file.stamp.filter(|s| s.at_rest) else {
            return false;
        };
        let Some(entry) = self.entries.get(&file.path) else {
            return false;
        };
        entry.provider == file.provider
            && entry.stamp == stamp
            && entry.full_generation == self.claim_generations.current(file.provider).full
    }

    pub(super) fn invalidate_path(&mut self, path: &Path) {
        self.entries.remove(path);
        // A Claude subagent `.meta.json` sidecar change affects its sibling `.jsonl`.
        if let Some(name) = path.file_name().and_then(|v| v.to_str()) {
            if let Some(stem) = name.strip_suffix(".meta.json") {
                self.entries
                    .remove(&path.with_file_name(format!("{stem}.jsonl")));
            }
        }
    }

    pub(super) fn invalidate_provider(&mut self, provider: &'static str) {
        self.claim_generations.bump_provider(provider);
    }

    pub(super) fn invalidate_all_recent(&mut self, window: Duration) {
        let cutoff_nanos = recent_cutoff_nanos(window);
        self.claim_generations.bump_all_recent();
        self.entries.retain(|_, entry| {
            entry
                .stamp
                .modified_nanos
                .max(entry.stamp.wal_modified_nanos)
                < cutoff_nanos
        });
    }

    pub(super) fn invalidate_all(&mut self) {
        self.entries.clear();
        self.claim_generations.bump_all();
        self.last_full_verify_at = Instant::now();
    }

    pub(super) fn maybe_expire_for_full_verify(&mut self) -> bool {
        if self.last_full_verify_at.elapsed() >= SETTLED_FULL_VERIFY_INTERVAL {
            self.invalidate_all();
            true
        } else {
            false
        }
    }

    /// Collapse a coalesced managed-state watcher batch into deduplicated
    /// provider/path invalidations before scanning `self.entries`, so a
    /// 300-path burst pays at most one `O(entries)` pass instead of 300.
    pub(super) fn invalidate_for_managed_changes(&mut self, paths: &[PathBuf]) {
        let mut full_providers: Vec<&'static str> = Vec::new();
        let mut recent_providers: Vec<&'static str> = Vec::new();
        let mut recent_all = false;
        let mut explicit_paths: Vec<PathBuf> = Vec::new();

        for path in paths {
            match classify_managed_state_change(path) {
                ManagedStateInvalidation::Ignore => {}
                ManagedStateInvalidation::Global => {
                    self.invalidate_all();
                    return;
                }
                ManagedStateInvalidation::RecentAll => {
                    recent_all = true;
                }
                ManagedStateInvalidation::FullProvider(provider) => {
                    if !full_providers.contains(&provider) {
                        full_providers.push(provider);
                    }
                }
                ManagedStateInvalidation::RecentProvider(provider) => {
                    if !recent_providers.contains(&provider) {
                        recent_providers.push(provider);
                    }
                }
                ManagedStateInvalidation::ClaimTargeted {
                    provider,
                    full_provider,
                    source_path,
                } => {
                    if let Some(source_path) = source_path {
                        explicit_paths.push(source_path);
                    }
                    if full_provider {
                        if !full_providers.contains(&provider) {
                            full_providers.push(provider);
                        }
                    } else if !recent_providers.contains(&provider) {
                        recent_providers.push(provider);
                    }
                }
            }
        }

        for path in explicit_paths {
            self.invalidate_path(&path);
            if let Ok(canonical) = std::fs::canonicalize(&path) {
                if canonical != path {
                    self.invalidate_path(&canonical);
                }
            }
        }
        for provider in &full_providers {
            self.invalidate_provider(provider);
        }
        if recent_all {
            self.invalidate_all_recent(RECENT_STATE_INVALIDATION_WINDOW);
            return;
        }
        let pending_recent: Vec<&'static str> = recent_providers
            .into_iter()
            .filter(|provider| !full_providers.contains(provider))
            .collect();
        if !pending_recent.is_empty() {
            let cutoff_nanos = recent_cutoff_nanos(RECENT_STATE_INVALIDATION_WINDOW);
            for provider in &pending_recent {
                self.claim_generations.bump_provider_recent(provider);
            }
            self.entries.retain(|_, entry| {
                !pending_recent.contains(&entry.provider)
                    || entry
                        .stamp
                        .modified_nanos
                        .max(entry.stamp.wal_modified_nanos)
                        < cutoff_nanos
            });
        }
    }
}

/// One source the reconciler wants scheduled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReconcileTarget {
    pub(super) path: PathBuf,
    pub(super) provider: String,
    pub(super) lag_bytes: u64,
    pub(super) never_shipped: bool,
}

pub(super) struct ReconcileScanResult {
    pub(super) targets: Vec<ReconcileTarget>,
    pub(super) scanned: usize,
    pub(super) elapsed_ms: u64,
    pub(super) error: Option<String>,
}

/// Decide whether a bound source needs shipping, from durable state alone.
///
/// The working set is the binding table, not the live observations: an owner
/// that exited still owes its tail, and a source bound before its first
/// shipment has no lane to compare against, so both would be invisible to a
/// live-observation scan.
pub(super) fn reconcile_target_for(
    conn: &rusqlite::Connection,
    binding: &crate::state::session_binding::SourceBinding,
) -> Option<ReconcileTarget> {
    let path = PathBuf::from(&binding.path);
    // A source we cannot stat is unknown, not current: say nothing rather than
    // claim it is up to date.
    let metadata = std::fs::metadata(&path).ok()?;
    if metadata.len() == 0 {
        return None;
    }
    let provider = binding.provider.as_str();
    // A source the host refused stays behind its file by construction: the
    // frozen envelope cannot ship, so the lane never advances. Scheduling it
    // every tick re-loads its whole request body to be told "blocked" (and,
    // before the shipper honoured the backoff, re-asked the host). It is due
    // again when its backoff elapses or a restart wakes it.
    if crate::state::pending_source_envelope::source_retry_is_deferred(
        conn,
        provider,
        &crate::storage_v2_shipper::opaque_source_id(&binding.path),
    )
    .unwrap_or(false)
    {
        return None;
    }
    let (position, never_shipped) =
        match crate::storage_v2_shipper::durable_lane_position(conn, provider, &binding.path) {
            Ok(Some(position)) => (position, false),
            Ok(None) => (0, true),
            Err(_) => return None,
        };
    let lag_bytes = metadata.len().saturating_sub(position);
    let lane_is_stale = lag_bytes > 0
        && crate::storage_v2_shipper::durable_lane_age_seconds(conn, provider, &binding.path)
            .is_some_and(|age| age >= STARVED_LIVE_TRANSCRIPT_STALE_SECONDS);
    if !never_shipped && lag_bytes < STARVED_LIVE_TRANSCRIPT_BYTES && !lane_is_stale {
        return None;
    }
    Some(ReconcileTarget {
        path,
        provider: binding.provider.clone(),
        lag_bytes,
        never_shipped,
    })
}

/// Bound sources found fully shipped (lane at the file's length), by
/// database and path, with the stat they were judged on.
///
/// The binding table keeps every session a launcher ever bound (1,472 rows on
/// cinder, 2026-10-11), and each pass did a stat plus three SQLite lookups per
/// row every second. A source whose lane had reached its length and whose
/// file has not changed cannot have become a target: with no lag it is
/// neither starved nor stale, whatever the clock says. So only the stat is
/// repeated for it, and a full pass every [`RECONCILE_FULL_PASS_INTERVAL`]
/// re-reads everything in case durable state moved without the file moving.
static RECONCILED_CURRENT: std::sync::LazyLock<std::sync::Mutex<ReconciledCurrent>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Default)]
struct ReconciledCurrent {
    full_pass_at: HashMap<PathBuf, Instant>,
    sources: HashMap<(PathBuf, String), SourceStat>,
}

/// How long a "fully shipped and unchanged" verdict is trusted.
const RECONCILE_FULL_PASS_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceStat {
    len: u64,
    modified_nanos: i128,
    inode: u64,
}

fn source_stat(metadata: &std::fs::Metadata) -> SourceStat {
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(metadata);
    #[cfg(not(unix))]
    let inode = 0;
    SourceStat {
        len: metadata.len(),
        modified_nanos: metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_nanos() as i128)
            .unwrap_or(-1),
        inode,
    }
}

/// Walk the bound working set off the event loop.
///
/// Measured 2026-09-18 on one machine (296 codex, 210 claude, 66 antigravity,
/// 63 cursor, 42 opencode observations): a full reconciliation takes 4.3 to
/// 8.4 s, dominated by Codex state-file reads at 0.5 to 8 ms each. Reaching a
/// 1 s target needs a cache inside the ownership-decision pass; that was
/// deliberately not built, so do not expect this walk to get cheap by tuning.
///
/// What it must not do is run *on* the loop: the reviewers' objection to a
/// timer inside a biased `select!` is that sustained events still starve it.
pub(super) fn maybe_start_reconcile_scan(
    tasks: &mut JoinSet<ReconcileScanResult>,
    db_path: Option<PathBuf>,
    db_pool: crate::state::db_pool::ConnectionPool,
) -> bool {
    if !tasks.is_empty() {
        return false;
    }
    tasks.spawn_blocking(move || {
        let started = Instant::now();
        let mut result = ReconcileScanResult {
            targets: Vec::new(),
            scanned: 0,
            elapsed_ms: 0,
            error: None,
        };
        match crate::state::db::resolve_db_path(db_path.as_deref())
            .and_then(|path| db_pool.get().map(|conn| (path, conn)))
        {
            Ok((path, conn)) => {
                match crate::state::session_binding::SessionBinding::new(&conn).list_bindings() {
                    Ok(bindings) => {
                        let mut current = RECONCILED_CURRENT
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let full_pass = current
                            .full_pass_at
                            .get(&path)
                            .is_none_or(|at| at.elapsed() >= RECONCILE_FULL_PASS_INTERVAL);
                        if full_pass {
                            current.sources.retain(|(db, _), _| db != &path);
                            current.full_pass_at.insert(path.clone(), Instant::now());
                        }
                        for binding in bindings {
                            result.scanned += 1;
                            let key = (path.clone(), binding.path.clone());
                            let stat = std::fs::metadata(&binding.path)
                                .ok()
                                .map(|metadata| source_stat(&metadata));
                            if stat.is_some() && current.sources.get(&key) == stat.as_ref() {
                                continue;
                            }
                            current.sources.remove(&key);
                            match reconcile_target_for(&conn, &binding) {
                                Some(target) => result.targets.push(target),
                                None => {
                                    if let Some(stat) = stat.filter(|stat| {
                                        stat.len > 0
                                            && crate::storage_v2_shipper::durable_lane_position(
                                                &conn,
                                                &binding.provider,
                                                &binding.path,
                                            )
                                            .ok()
                                            .flatten()
                                                == Some(stat.len)
                                    }) {
                                        current.sources.insert(key, stat);
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => result.error = Some(error.to_string()),
                }
            }
            Err(error) => result.error = Some(error.to_string()),
        }
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        result
    });
    true
}

/// A live transcript this far behind its own file is treated as starved.
pub(super) const STARVED_LIVE_TRANSCRIPT_BYTES: u64 = 256 * 1024;
/// A live transcript whose lane has not moved for this long is starved too.
///
/// The byte threshold alone cannot serve a slow producer: a session writing a
/// few bytes per second crosses any byte bound only after hours. Staleness
/// catches that case at the timescale a user would notice.
pub(super) const STARVED_LIVE_TRANSCRIPT_STALE_SECONDS: i64 = 120;

impl DaemonState {
    pub(super) fn on_discovery_done(
        &mut self,
        config: &ConnectConfig,
        discovery_result: Option<Result<DiscoveryTaskResult, tokio::task::JoinError>>,
    ) {
        match discovery_result {
            Some(Ok(result)) => {
                let mut files_to_enqueue = result.files;
                let mut skipped_settled = 0usize;
                if result.enqueue_files && result.priority == WorkPriority::Scan {
                    let full_verify = self.settled_scan_cache.maybe_expire_for_full_verify();
                    if !full_verify {
                        let before = files_to_enqueue.len();
                        files_to_enqueue.retain(|file| !self.settled_scan_cache.is_settled(file));
                        skipped_settled = before.saturating_sub(files_to_enqueue.len());
                    }
                }
                let reconciliation_paths = result.enqueue_files.then(|| {
                    files_to_enqueue
                        .iter()
                        .map(|file| file.path.clone())
                        .collect()
                });
                let previous_inventory_generation =
                    crate::state::source_inventory::load_inventory(&self.conn)
                        .ok()
                        .flatten()
                        .map(|inventory| inventory.generation);
                let inventory =
                    crate::state::source_inventory::persist_inventory(&self.conn, result.inventory);
                if result.enqueue_files {
                    // Any scan that enqueues what it found resets the overdue
                    // clock, whichever caller started it.
                    self.last_reconciliation_scan_at = Instant::now();
                    // Seed the re-check with what this scan found recently
                    // written; the scan already knows each file's mtime, so
                    // older sources cost nothing here.
                    let now = std::time::SystemTime::now();
                    let hot_after_ms =
                        now_ms().saturating_sub(super::hot_sources::HOT_WINDOW.as_millis() as i64);
                    for file in files_to_enqueue
                        .iter()
                        .filter(|file| file.modified_at_ms >= hot_after_ms)
                    {
                        self.hot_sources.note(file.path.clone(), file.provider, now);
                    }
                    let queued = enqueue_discovered_files(
                        &mut self.scheduler,
                        files_to_enqueue,
                        result.priority,
                        &mut self.deferred_retries,
                    );
                    tracing::debug!(
                        queued,
                        skipped_settled,
                        reason = result.reason,
                        "Queued paths for discovery scan"
                    );
                }
                match inventory {
                    Ok(snapshot) => {
                        tracing::info!(
                            generation = snapshot.generation,
                            source_count = snapshot.source_count,
                            skipped_settled,
                            footprint_bytes = snapshot.footprint_bytes,
                            scan_error_count = snapshot.scan_error_count,
                            "Updated durable transcript source inventory"
                        );
                        if let Some(remaining_paths) = reconciliation_paths {
                            match crate::state::source_inventory::begin_reconciliation(
                                &mut self.conn,
                                &snapshot,
                            ) {
                                Ok(Some(attempt)) => {
                                    self.open_history_reconciliation =
                                        Some(OpenHistoryReconciliation {
                                            attempt_id: attempt.attempt_id,
                                            remaining_paths,
                                            last_unsealed_check: None,
                                        });
                                }
                                Ok(None) => self.open_history_reconciliation = None,
                                Err(error) => {
                                    self.open_history_reconciliation = None;
                                    tracing::warn!(
                                        error = %error,
                                        "Failed to begin transcript reconciliation seal"
                                    );
                                }
                            }
                            maybe_seal_history_reconciliation(
                                &mut self.conn,
                                &mut self.open_history_reconciliation,
                                &self.scheduler,
                                &self.deferred_retries,
                                self.discovery_tasks.is_empty(),
                            );
                        }
                        if inventory_change_requires_projection(
                            previous_inventory_generation,
                            snapshot.generation,
                            self.last_unmanaged_session_bindings.is_some(),
                        ) && self.managed_observation_valid
                        {
                            self.projection_generation =
                                self.projection_generation.saturating_add(1);
                            let input = ProjectionBuildInput {
                                generation: self.projection_generation,
                                managed_observation_generation: self.managed_observation_generation,
                                managed_scan_partial: self.last_projected_managed_scan_partial,
                                managed_snapshot_complete: self
                                    .last_projected_managed_snapshot_complete,
                                managed_captured_at: self.last_managed_captured_at.clone(),
                                unmanaged_snapshot_complete: self
                                    .last_projected_unmanaged_snapshot_complete,
                                db_pool: self.task_context.db_pool.clone(),
                                parse_tracker: self.parse_tracker.clone(),
                                ship_stats: self.ship_stats.clone(),
                                is_offline: self.offline.is_offline(),
                                last_ship_at: self.last_ship_at.clone(),
                                machine_id: config.shipper_config.machine_name.clone(),
                                managed: self.last_projected_managed_observations.clone(),
                                unmanaged: self
                                    .last_unmanaged_session_bindings
                                    .clone()
                                    .unwrap_or_default(),
                                limiter: self.adaptive_limiter.snapshot(),
                                scheduler: self.scheduler.snapshot(),
                                archive_repair_mode: config.archive_repair_mode,
                                last_full_reconciled_at: self.last_full_reconciled_at.clone(),
                                continuation: self.last_resume_contracts.clone(),
                                session_snapshot_state: self.session_snapshot_state.clone(),
                            };
                            if !maybe_start_projection_build(
                                &mut self.projection_build_tasks,
                                input,
                            ) {
                                self.projection_build_pending = true;
                            }
                        }
                    }
                    Err(error) => tracing::warn!(
                        error = %error,
                        "Failed to persist transcript source inventory"
                    ),
                }
            }
            Some(Err(e)) => {
                tracing::warn!("Background discovery task failed: {}", e);
            }
            None => {}
        }
    }

    /// The startup scan is what finds history written before the daemon
    /// watched. It still yields to live work, but it is only done once it
    /// starts: dropping it here left a fresh install's backlog to the periodic
    /// fallback scan, minutes later, whenever a session was active at +30 s.
    /// Returns whether it is still pending, so the caller retries shortly.
    pub(super) fn on_startup_reconciliation_due(&mut self, config: &ConnectConfig) -> bool {
        self.startup_reconciliation_pending = start_startup_reconciliation(
            &mut self.discovery_tasks,
            &self.providers,
            &self.scheduler,
            &self.deferred_retries,
            config.archive_repair_mode,
        );
        self.startup_reconciliation_pending
    }

    pub(super) fn on_scope_tick(&mut self) {
        let current = crate::import_scope::fingerprint(&self.scope_dir);
        if current != self.last_scope_fingerprint {
            self.last_scope_fingerprint = current;
            if current.is_none() {
                // The file was deleted under a running daemon. What it
                // enforces did not change (it keeps the scope it last
                // knew), so put the file back rather than rescan.
                if crate::config::restore_lost_scope_file(&self.scope_dir) {
                    tracing::warn!(
                        "The import scope file was deleted; restored it from the running scope"
                    );
                }
            } else {
                let scope = crate::config::import_scope();
                crate::config::record_import_scope(&self.conn, &scope);
                tracing::info!("Import scope: {}", scope.describe());
                self.follow_account_roots();
                self.settled_scan_cache.invalidate_all();
                start_discovery_task(
                    &mut self.discovery_tasks,
                    &self.providers,
                    WorkPriority::Scan,
                    "import scope changed",
                );
            }
        }
    }

    /// Start or stop reading a second account's folder when the scope turns it
    /// on or off. One that cannot be watched yet stays pending and is retried.
    fn follow_account_roots(&mut self) {
        let configured = discovery::configured_provider_roots();
        for root in self
            .watcher
            .drop_provider_roots(&mut self.providers, |provider| {
                discovery::root_is_configured(&configured, provider)
            })
        {
            self.hot_sources.forget_under(&root);
        }
        self.pending_provider_roots
            .retain(|pending| !discovery::has_accounts(pending.name));
        self.pending_provider_roots.extend(
            configured
                .into_iter()
                .filter(|root| discovery::has_accounts(root.name)),
        );
        self.watcher
            .refresh_provider_roots(&mut self.providers, &mut self.pending_provider_roots);
    }

    pub(super) fn on_provider_roots_tick(&mut self) {
        if self
            .watcher
            .refresh_provider_roots(&mut self.providers, &mut self.pending_provider_roots)
        {
            self.settled_scan_cache.invalidate_all();
            start_discovery_task(
                &mut self.discovery_tasks,
                &self.providers,
                WorkPriority::Scan,
                "new provider transcript root",
            );
        }
    }

    pub(super) fn on_fallback_tick(&mut self, config: &ConnectConfig) {
        let fallback_interval = Duration::from_secs(config.fallback_scan_secs.max(10));
        let watcher_losses = self.watcher.loss_count();
        if !periodic_scan_due(
            watcher_losses == self.reconciliation_watcher_losses,
            // Less a little slack: the timer and the last scan's start drift
            // by milliseconds, which must not cost a whole extra interval.
            self.last_reconciliation_scan_at.elapsed() + Duration::from_secs(1),
            fallback_interval,
        ) {
            tracing::debug!(
                "Skipping reconciliation scan: the watcher reported every change since the last one"
            );
            return;
        }
        // Live work defers a scan, but never indefinitely: a source whose
        // event was lost and which is no longer hot is found only by a scan.
        let overdue = self.last_reconciliation_scan_at.elapsed()
            >= fallback_interval * SCAN_OVERDUE_INTERVALS;
        if maybe_start_reconciliation_scan_unless_live(
            &mut self.discovery_tasks,
            &self.providers,
            &self.scheduler,
            &self.deferred_retries,
            config.archive_repair_mode,
            "reconciliation scan",
            overdue,
        ) {
            self.last_reconciliation_scan_at = Instant::now();
            self.reconciliation_watcher_losses = watcher_losses;
        }
    }

    /// Enqueue the hot sources whose stat moved since they were last seen.
    pub(super) fn on_hot_recheck_tick(&mut self) {
        if crate::qa_fault::hot_recheck_off() {
            return;
        }
        let moved = self.hot_sources.recheck(std::time::SystemTime::now());
        if moved.is_empty() {
            return;
        }
        let import_scope = crate::config::import_scope();
        let now = now_ms();
        for (path, provider) in moved {
            if discovery::source_in_import_scope(&import_scope, provider, &path) {
                tracing::debug!(provider, path = %path.display(), "Hot source moved without a file event reaching it first");
                schedule_live_file_change(
                    &mut self.scheduler,
                    &mut self.deferred_retries,
                    &self.latest_transcript_wake_observed,
                    provider,
                    "hot_recheck",
                    WatcherEvent {
                        path,
                        observed_at_ms: now,
                        latest_observed_at_ms: now,
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_wake_cannot_hide_the_last_append_from_the_hot_recheck() {
        use std::io::Write;
        use std::time::SystemTime;
        let mut transcript = tempfile::NamedTempFile::new().unwrap();
        let path = transcript.path().to_path_buf();
        let mut hot = hot_sources::HotSources::default();
        hot.note(path.clone(), "codex", SystemTime::now());
        let wakes = HashMap::from([(path.clone(), now_ms())]);

        // No watcher event or later write follows the completion wake.
        writeln!(transcript, "{{}}").unwrap();
        let moved = hot.recheck(SystemTime::now());
        assert_eq!(moved, [(path.clone(), "codex")]);
        assert!(hot.recheck(SystemTime::now()).is_empty());
        let mut scheduler = PathScheduler::new(1);
        let mut retries = HashMap::new();
        let now = now_ms();
        for (path, provider) in moved {
            schedule_live_file_change(
                &mut scheduler,
                &mut retries,
                &wakes,
                provider,
                "hot_recheck",
                WatcherEvent {
                    path,
                    observed_at_ms: now,
                    latest_observed_at_ms: now,
                },
            );
        }
        assert!(scheduler.pop_launchable().is_none());
        let retry = retries
            .get_mut(&path)
            .expect("a consumed stat change needs a fallback");
        assert!(retry.due_at <= Instant::now() + MANAGED_WAKE_FSEVENT_FALLBACK_DELAY);
        retry.due_at = Instant::now();
        drain_due_local_retries(&mut scheduler, &mut retries);
        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.path, path);
        assert_eq!(job.priority, WorkPriority::Live);
        assert_eq!(job.observation.source, "hot_recheck");
        assert!(retries.is_empty());
    }

    #[test]
    fn managed_wake_fallback_keeps_its_deadline_during_a_burst_of_file_events() {
        let mut scheduler = PathScheduler::new(1);
        let mut retries = HashMap::new();
        let now = now_ms();
        let path = PathBuf::from("busy.jsonl");
        let wakes = HashMap::from([(path.clone(), now)]);
        let mut deadline = None;
        for t in [now, now + 10, now + 20] {
            schedule_live_file_change(
                &mut scheduler,
                &mut retries,
                &wakes,
                "codex",
                "fsevent",
                WatcherEvent {
                    path: path.clone(),
                    observed_at_ms: t,
                    latest_observed_at_ms: t,
                },
            );
            let retry = &retries[&path];
            assert_eq!(*deadline.get_or_insert(retry.due_at), retry.due_at);
            assert_eq!(retry.observation.observed_at_ms, now);
            assert_eq!(retry.observation.latest_observed_at_ms, Some(t));
        }
        assert_eq!(retries.len(), 1);
        assert!(scheduler.pop_launchable().is_none());
    }

    #[test]
    fn a_watcher_that_missed_nothing_holds_the_periodic_walk_to_the_long_cadence() {
        let five_minutes = Duration::from_secs(300);
        let half_hour = Duration::from_secs(30 * 60);
        assert!(!periodic_scan_due(true, five_minutes, five_minutes));
        assert!(!periodic_scan_due(
            true,
            half_hour - Duration::from_secs(5),
            five_minutes
        ));
        assert!(periodic_scan_due(true, half_hour, five_minutes));
        // Any reported miss walks on the next fallback tick.
        assert!(periodic_scan_due(false, five_minutes, five_minutes));
        // A harness asking for 2 s scans keeps a short backstop.
        assert!(periodic_scan_due(
            true,
            Duration::from_secs(12),
            Duration::from_secs(2)
        ));
    }

    fn sample_stamp_at(
        len: u64,
        modified_nanos: i128,
        at_rest: bool,
    ) -> discovery::SourceScanStamp {
        discovery::SourceScanStamp {
            inode: 42,
            len,
            modified_nanos,
            ctime_nanos: modified_nanos,
            wal_len: 0,
            wal_modified_nanos: -1,
            at_rest,
        }
    }

    fn sample_stamp(len: u64, at_rest: bool) -> discovery::SourceScanStamp {
        sample_stamp_at(len, 1_000_000_000, at_rest)
    }

    fn recent_stamp(len: u64, at_rest: bool) -> discovery::SourceScanStamp {
        let recent_nanos = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(1_000_000_000);
        sample_stamp_at(len, recent_nanos, at_rest)
    }

    fn discovered(
        path: &str,
        provider: &'static str,
        stamp: Option<discovery::SourceScanStamp>,
    ) -> discovery::DiscoveredFile {
        discovery::DiscoveredFile {
            path: PathBuf::from(path),
            provider,
            modified_at_ms: 1_000,
            stamp,
        }
    }

    #[test]
    fn settled_scan_cache_skips_unchanged_and_invalidates_on_change() {
        let mut cache = SettledScanCache::default_for_test();
        let path = PathBuf::from("/tmp/claude/session.jsonl");
        let rested = sample_stamp(1024, true);

        // Unrested files are never marked settled.
        let gen0 = cache.current_claim_generation("claude");
        cache.record_settled(
            path.clone(),
            "claude",
            Some(sample_stamp(1024, false)),
            gen0,
        );
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));

        // Rested file is skipped while stamp matches.
        cache.record_settled(path.clone(), "claude", Some(rested), gen0);
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));

        // Length, mtime, or WAL change breaks the match immediately.
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(sample_stamp(2048, true))
        )));

        // Claude subagent sidecar invalidates sibling jsonl.
        let sub = PathBuf::from("/tmp/claude/subagents/agent-1.jsonl");
        cache.record_settled(sub.clone(), "claude", Some(rested), gen0);
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/subagents/agent-1.jsonl",
            "claude",
            Some(rested)
        )));
        cache.invalidate_path(Path::new("/tmp/claude/subagents/agent-1.meta.json"));
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/subagents/agent-1.jsonl",
            "claude",
            Some(rested)
        )));

        // Provider-scoped managed claim change invalidates only that provider,
        // rejects stale in-flight completions for that provider, and leaves
        // unrelated providers' in-flight completions and settled entries intact.
        let cursor = PathBuf::from("/tmp/cursor/store.db");
        let omp = PathBuf::from("/tmp/omp/session.jsonl");
        let cursor_gen_before = cache.current_claim_generation("cursor");
        let omp_gen_before = cache.current_claim_generation("omp");
        cache.record_settled(cursor.clone(), "cursor", Some(rested), cursor_gen_before);
        cache.invalidate_for_managed_changes(&[PathBuf::from(
            "/Users/x/.longhouse/managed-local/cursor-helm/binding-probes/a.json",
        )]);
        assert!(!cache.is_settled(&discovered("/tmp/cursor/store.db", "cursor", Some(rested))));
        // Completing a cursor job started under the pre-claim generation must not re-settle it.
        cache.record_settled(cursor.clone(), "cursor", Some(rested), cursor_gen_before);
        assert!(!cache.is_settled(&discovered("/tmp/cursor/store.db", "cursor", Some(rested))));
        // An unrelated in-flight omp job still settles normally.
        cache.record_settled(omp.clone(), "omp", Some(rested), omp_gen_before);
        assert!(cache.is_settled(&discovered("/tmp/omp/session.jsonl", "omp", Some(rested))));
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));

        // Live Claude channel heartbeats invalidate recent Claude files and
        // reject in-flight recent Claude completions without flushing
        // historical Claude transcripts or unrelated providers.
        let recent_claude = PathBuf::from("/tmp/claude/recent.jsonl");
        let recent_in_flight = PathBuf::from("/tmp/claude/recent-in-flight.jsonl");
        let old_in_flight = PathBuf::from("/tmp/claude/old-in-flight.jsonl");
        let recent = recent_stamp(1024, true);
        let claude_gen_before = cache.current_claim_generation("claude");
        cache.record_settled(
            recent_claude.clone(),
            "claude",
            Some(recent),
            claude_gen_before,
        );
        cache.invalidate_for_managed_changes(&[PathBuf::from(
            "/Users/x/.claude/channels/longhouse/sessions/d700844a.json",
        )]);
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/recent.jsonl",
            "claude",
            Some(recent)
        )));
        // In-flight recent Claude job captured before the heartbeat is rejected.
        cache.record_settled(
            recent_in_flight.clone(),
            "claude",
            Some(recent),
            claude_gen_before,
        );
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/recent-in-flight.jsonl",
            "claude",
            Some(recent)
        )));
        // In-flight historical Claude job still settles normally.
        cache.record_settled(
            old_in_flight.clone(),
            "claude",
            Some(rested),
            claude_gen_before,
        );
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/old-in-flight.jsonl",
            "claude",
            Some(rested)
        )));
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));
        assert!(cache.is_settled(&discovered("/tmp/omp/session.jsonl", "omp", Some(rested))));

        // OpenCode server state under ~/.claude/managed-local/opencode-server
        // invalidates opencode specifically (not claude or global).
        let opencode = PathBuf::from("/tmp/opencode/opencode.db");
        let opencode_gen = cache.current_claim_generation("opencode");
        cache.record_settled(opencode.clone(), "opencode", Some(rested), opencode_gen);
        cache.invalidate_for_managed_changes(&[PathBuf::from(
            "/Users/x/.claude/managed-local/opencode-server/s1.json",
        )]);
        assert!(!cache.is_settled(&discovered(
            "/tmp/opencode/opencode.db",
            "opencode",
            Some(rested)
        )));
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));

        // Codex contract path performs full provider invalidation and rejects
        // stale in-flight Codex completions while leaving other providers alone.
        let codex_recent = PathBuf::from("/tmp/codex/rollout-recent.jsonl");
        let codex_old = PathBuf::from("/tmp/codex/rollout-old.jsonl");
        let codex_gen = cache.current_claim_generation("codex");
        cache.record_settled(codex_old.clone(), "codex", Some(rested), codex_gen);
        cache.invalidate_for_managed_changes(&[PathBuf::from(
            "/Users/x/.longhouse/managed-local/contracts/codex/c.json",
        )]);
        assert!(!cache.is_settled(&discovered(
            "/tmp/codex/rollout-old.jsonl",
            "codex",
            Some(rested)
        )));
        cache.record_settled(codex_recent.clone(), "codex", Some(recent), codex_gen);
        assert!(!cache.is_settled(&discovered(
            "/tmp/codex/rollout-recent.jsonl",
            "codex",
            Some(recent)
        )));
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));

        // Unknown managed-state path under a username matching a provider name
        // still conservatively invalidates all providers (not just `pi`).
        cache.invalidate_for_managed_changes(&[PathBuf::from(
            "/Users/pi/.longhouse/managed-local/future-unknown/x.json",
        )]);
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/session.jsonl",
            "claude",
            Some(rested)
        )));
        assert!(!cache.is_settled(&discovered("/tmp/omp/session.jsonl", "omp", Some(rested))));
    }

    #[test]
    fn claim_and_turn_claim_changes_do_not_flush_historical_settled_entries() {
        let dir = tempfile::tempdir().unwrap();
        let claims_dir = dir.path().join("managed-local/claims");
        let turn_claims_dir = dir.path().join("agent/turn-claims");
        std::fs::create_dir_all(&claims_dir).unwrap();
        std::fs::create_dir_all(&turn_claims_dir).unwrap();

        let mut cache = SettledScanCache::default_for_test();
        let old = sample_stamp(1024, true);
        let recent = recent_stamp(1024, true);

        let old_claude = PathBuf::from("/tmp/claude/old.jsonl");
        let adopted_claude = PathBuf::from("/tmp/claude/adopted-old.jsonl");
        let recent_claude = PathBuf::from("/tmp/claude/recent.jsonl");
        let old_omp = PathBuf::from("/tmp/omp/old.jsonl");
        let recent_omp = PathBuf::from("/tmp/omp/recent.jsonl");

        let claude_gen = cache.current_claim_generation("claude");
        let omp_gen = cache.current_claim_generation("omp");
        cache.record_settled(old_claude.clone(), "claude", Some(old), claude_gen);
        cache.record_settled(adopted_claude.clone(), "claude", Some(old), claude_gen);
        cache.record_settled(recent_claude.clone(), "claude", Some(recent), claude_gen);
        cache.record_settled(old_omp.clone(), "omp", Some(old), omp_gen);
        cache.record_settled(recent_omp.clone(), "omp", Some(recent), omp_gen);

        // Lockfile touches in managed-local/claims are ignored completely.
        cache.invalidate_for_managed_changes(&[claims_dir.join(".claims.lock")]);
        assert!(cache.is_settled(&discovered(
            "/tmp/claude/recent.jsonl",
            "claude",
            Some(recent)
        )));
        assert!(cache.is_settled(&discovered("/tmp/omp/recent.jsonl", "omp", Some(recent))));

        // A claim naming claude + explicit old source_path invalidates that
        // exact path and recent claude files, keeping historical claude + omp.
        let claim_file = claims_dir.join("sess-1.json");
        std::fs::write(
            &claim_file,
            r#"{"provider":"claude","source_path":"/tmp/claude/adopted-old.jsonl"}"#,
        )
        .unwrap();
        cache.invalidate_for_managed_changes(&[claim_file]);
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/adopted-old.jsonl",
            "claude",
            Some(old)
        )));
        assert!(!cache.is_settled(&discovered(
            "/tmp/claude/recent.jsonl",
            "claude",
            Some(recent)
        )));
        assert!(cache.is_settled(&discovered("/tmp/claude/old.jsonl", "claude", Some(old))));
        assert!(cache.is_settled(&discovered("/tmp/omp/old.jsonl", "omp", Some(old))));
        assert!(cache.is_settled(&discovered("/tmp/omp/recent.jsonl", "omp", Some(recent))));

        // A deleted turn-claim file invalidates recent entries across providers
        // without flushing months-old historical entries.
        cache.invalidate_for_managed_changes(&[turn_claims_dir.join("gone.json")]);
        assert!(!cache.is_settled(&discovered("/tmp/omp/recent.jsonl", "omp", Some(recent))));
        assert!(cache.is_settled(&discovered("/tmp/claude/old.jsonl", "claude", Some(old))));
        assert!(cache.is_settled(&discovered("/tmp/omp/old.jsonl", "omp", Some(old))));
    }
}
