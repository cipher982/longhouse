//! Multi-provider session file discovery.
//!
//! Discovers session files across all supported providers.
//! Replaces the Claude-only `bench::discover_session_files()`.

use longhouse_core::accounts::AccountHome;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use walkdir::WalkDir;

use crate::state::source_inventory::{ProviderSourceInventory, SourceInventoryObservation};

const DISCOVERY_MAX_DEPTH: usize = 6;

/// Configuration for a session provider.
#[derive(Clone)]
pub struct ProviderConfig {
    pub name: &'static str,
    pub root: PathBuf,
    pub extension: &'static str,
}

/// Get all known provider configurations.
///
/// Returns providers whose root directories exist on this system.
pub fn get_providers() -> Vec<ProviderConfig> {
    existing_provider_roots(configured_provider_roots())
}

/// Configured roots, including stores a provider has not created yet: every
/// provider's default folder and the second accounts the owner turned on.
pub fn configured_provider_roots() -> Vec<ProviderConfig> {
    let mut providers = default_provider_roots();
    for account in crate::config::import_scope().accounts {
        let (Some(name), Some(root)) = (
            canonical_provider_name(&account.provider),
            account.sessions_root(),
        ) else {
            continue;
        };
        if !providers
            .iter()
            .any(|provider| provider.name == name && provider.root == root)
        {
            providers.push(ProviderConfig {
                name,
                root,
                extension: "jsonl",
            });
        }
    }
    providers
}

/// Whether `provider`, a root in use, is still one of the `configured` ones.
/// Only a provider that can have second accounts loses a root while the
/// Machine Agent runs.
pub fn root_is_configured(configured: &[ProviderConfig], provider: &ProviderConfig) -> bool {
    !has_accounts(provider.name)
        || configured.iter().any(|root| {
            root.name == provider.name
                && (root.root == provider.root || canonical_path(&root.root) == provider.root)
        })
}

pub fn has_accounts(provider: &str) -> bool {
    matches!(provider, "claude" | "codex")
}

/// The second account whose folder holds this Claude or Codex session, whether
/// or not it is imported. `None` when the default folder holds it too.
pub(crate) fn second_account_holding(provider: &str, native_id: &str) -> Option<AccountHome> {
    if !has_accounts(provider)
        || native_id.is_empty()
        || !native_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let mut accounts = crate::config::import_scope().accounts;
    accounts.extend(longhouse_core::accounts::find_other_accounts(
        &PathBuf::from(std::env::var_os("HOME")?),
    ));
    accounts.retain(|account| account.provider == provider);
    if accounts.is_empty() {
        return None;
    }
    let holds = |root: &Path| match provider {
        "claude" => std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|project| project.path().join(format!("{native_id}.jsonl")).exists()),
        _ => crate::codex_exec::find_codex_rollout_path(root, native_id).is_some(),
    };
    if default_provider_roots()
        .iter()
        .any(|default| default.name == provider && holds(&default.root))
    {
        return None;
    }
    accounts
        .into_iter()
        .find(|account| account.sessions_root().is_some_and(|root| holds(&root)))
}

fn default_provider_roots() -> Vec<ProviderConfig> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let home = PathBuf::from(home);
    let claude_root = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let xdg_config_root = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));

    let mut providers = provider_candidates(&home, &claude_root, &xdg_config_root);
    // Provider homes that move with the environment. Applied here so
    // `provider_candidates` stays a pure function of its arguments.
    for provider in &mut providers {
        match provider.name {
            "codex" => provider.root = codex_home(&home).join("sessions"),
            "opencode" => provider.root = crate::opencode_db::opencode_data_dir(&home),
            "grok" => provider.root = grok_sessions_root(&home),
            _ => {}
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Ok(pi_roots) = crate::pi_session::configured_native_session_roots(&cwd) {
        for root in pi_roots {
            if !providers
                .iter()
                .any(|provider| provider.name == "pi" && provider.root == root)
            {
                providers.push(ProviderConfig {
                    name: "pi",
                    root,
                    extension: "jsonl",
                });
            }
        }
    }
    for root in crate::omp_session::configured_session_roots(&cwd) {
        if !providers
            .iter()
            .any(|provider| provider.name == "omp" && provider.root == root)
        {
            providers.push(ProviderConfig {
                name: "omp",
                root,
                extension: "jsonl",
            });
        }
    }
    if let Some(parent) = crate::opencode_db::opencode_db_override(&home)
        .as_deref()
        .and_then(Path::parent)
    {
        if !providers
            .iter()
            .any(|provider| provider.name == "opencode" && provider.root == parent)
        {
            providers.push(ProviderConfig {
                name: "opencode",
                root: parent.to_path_buf(),
                extension: "db",
            });
        }
    }
    providers
}

/// How deep discovery looks under a provider root. OpenCode's databases sit at
/// the top of their data directory, and `OPENCODE_DB` can name a file in any
/// directory, so its root is read one level deep (and watched without
/// recursion) instead of walking whatever that directory holds.
pub fn provider_root_depth(provider: &str) -> usize {
    if provider == "opencode" {
        1
    } else if provider == "claude" {
        // Cover nested subagent paths (e.g. spawnDepth >= 2 or workflow runs) under projects/.
        8
    } else {
        DISCOVERY_MAX_DEPTH
    }
}

/// Where Grok Build 2.x keeps one folder per session: `$GROK_HOME`, else
/// `~/.grok`, then `agent-host/sessions/<session>/session.sqlite`. The
/// `sessions/` folder directly under the home belongs to the legacy 1.x CLI
/// (JSONL), which Longhouse does not read.
fn grok_sessions_root(home: &Path) -> PathBuf {
    std::env::var_os("GROK_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".grok"))
        .join("agent-host")
        .join("sessions")
}

/// Codex's home: `$CODEX_HOME`, else `~/.codex`.
fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

fn existing_provider_roots(candidates: Vec<ProviderConfig>) -> Vec<ProviderConfig> {
    candidates
        .into_iter()
        .filter_map(|mut provider| {
            // Native watchers report physical paths (for example /private/tmp
            // on macOS). Use the same identity for scans and event routing.
            provider.root = provider.root.canonicalize().ok()?;
            Some(provider)
        })
        .collect()
}

/// Resolve persisted/wire provider names to the canonical static names used by
/// discovery and the scheduler. Keep aliases here so retry replay cannot drift
/// from the providers accepted by fresh discovery.
pub fn canonical_provider_name(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "antigravity" | "gemini" => Some("antigravity"),
        "opencode" => Some("opencode"),
        "pi" => Some("pi"),
        "omp" => Some("omp"),
        "cursor" => Some("cursor"),
        "grok" => Some("grok"),
        "cursor_acp" => Some("cursor_acp"),
        _ => None,
    }
}

fn provider_candidates(
    home: &Path,
    claude_root: &Path,
    xdg_config_root: &Path,
) -> Vec<ProviderConfig> {
    vec![
        ProviderConfig {
            name: "claude",
            root: claude_root.join("projects"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "codex",
            root: home.join(".codex").join("sessions"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "antigravity",
            root: home.join(".gemini").join("antigravity-cli").join("brain"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "antigravity",
            root: home.join(".gemini").join("antigravity").join("brain"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "opencode",
            root: home.join(".local").join("share").join("opencode"),
            extension: "db",
        },
        ProviderConfig {
            name: "pi",
            root: home.join(".longhouse").join("agent").join("pi-console"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "cursor",
            root: xdg_config_root.join("cursor").join("chats"),
            extension: "db",
        },
        ProviderConfig {
            name: "cursor",
            root: home.join(".cursor").join("chats"),
            extension: "db",
        },
        ProviderConfig {
            name: "cursor",
            root: home.join(".cursor").join("projects"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "cursor_acp",
            root: home
                .join(".longhouse")
                .join("agent")
                .join("cursor-acp-source"),
            extension: "jsonl",
        },
        ProviderConfig {
            name: "antigravity",
            root: home.join(".gemini").join("tmp"),
            extension: "json",
        },
        ProviderConfig {
            name: "grok",
            root: home.join(".grok").join("agent-host").join("sessions"),
            extension: "sqlite",
        },
    ]
}

/// Discover all session files across all providers.
///
/// Returns `(path, provider_name)` tuples sorted by modification time (newest first).
pub fn discover_all_files(providers: &[ProviderConfig]) -> Vec<(PathBuf, &'static str)> {
    discover_all_files_with_inventory(providers)
        .files
        .into_iter()
        .map(|file| (file.path, file.provider))
        .collect()
}

/// Metadata stamp capturing a source file (and its SQLite WAL when applicable)
/// so periodic reconciliation scans can skip files that have not moved since
/// they were last reconciled to head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceScanStamp {
    pub inode: u64,
    pub len: u64,
    pub modified_nanos: i128,
    pub ctime_nanos: i128,
    pub wal_len: u64,
    pub wal_modified_nanos: i128,
    /// True only when the file (and WAL, if present) has been unmodified for
    /// at least `AT_REST_AFTER`, avoiding same-tick write races.
    pub at_rest: bool,
}

fn system_time_nanos(value: SystemTime) -> i128 {
    value
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as i128)
        .unwrap_or(-1)
}

fn metadata_inode_and_ctime_nanos(metadata: &std::fs::Metadata) -> (u64, i128) {
    #[cfg(unix)]
    {
        let ctime_nanos = (metadata.ctime() as i128)
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec() as i128);
        (metadata.ino(), ctime_nanos)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, -1)
    }
}

fn is_time_at_rest(now: SystemTime, modified: SystemTime) -> bool {
    now.duration_since(modified)
        .is_ok_and(|age| age >= crate::state::file_identity::AT_REST_AFTER)
}

fn source_scan_stamp_from_meta(
    metadata: &std::fs::Metadata,
    wal_meta: Option<&std::fs::Metadata>,
    now: SystemTime,
) -> Option<SourceScanStamp> {
    let modified = metadata.modified().ok()?;
    let (inode, ctime_nanos) = metadata_inode_and_ctime_nanos(metadata);
    let (wal_len, wal_modified_nanos, wal_at_rest) = match wal_meta {
        Some(wal) => {
            let wal_mod = wal.modified().ok()?;
            (
                wal.len(),
                system_time_nanos(wal_mod),
                is_time_at_rest(now, wal_mod),
            )
        }
        None => (0, -1, true),
    };
    Some(SourceScanStamp {
        inode,
        len: metadata.len(),
        modified_nanos: system_time_nanos(modified),
        ctime_nanos,
        wal_len,
        wal_modified_nanos,
        at_rest: is_time_at_rest(now, modified) && wal_at_rest,
    })
}

fn claude_subagent_sidecar_meta(path: &Path) -> Option<std::fs::Metadata> {
    let name = path.file_name().and_then(|v| v.to_str())?;
    let stem = name.strip_suffix(".jsonl")?;
    if !stem.starts_with("agent-")
        || !path
            .components()
            .any(|component| component.as_os_str() == "subagents")
    {
        return None;
    }
    path.with_file_name(format!("{stem}.meta.json"))
        .metadata()
        .ok()
}

/// Capture the current [`SourceScanStamp`] for `path` (plus `-wal` for SQLite
/// providers or `.meta.json` sidecar for Claude subagents). Used before
/// shipping a path so a settled verdict can only match a future scan if the
/// file and its sidecar have not moved since before the job started.
pub fn scan_stamp_for_path(path: &Path, provider: &str) -> Option<SourceScanStamp> {
    let metadata = path.metadata().ok()?;
    let now = SystemTime::now();
    let needs_wal = (crate::cursor_store::is_cursor_harness_provider(provider)
        && crate::cursor_store::is_cursor_store_database_path(path))
        || (provider == "opencode" && crate::opencode_db::is_opencode_database_path(path));
    let sidecar_meta = if needs_wal {
        let mut wal_path = path.as_os_str().to_os_string();
        wal_path.push("-wal");
        Path::new(&wal_path).metadata().ok()
    } else if provider == "claude" {
        claude_subagent_sidecar_meta(path)
    } else {
        None
    };
    source_scan_stamp_from_meta(&metadata, sidecar_meta.as_ref(), now)
}

/// Imports carry an opaque source identity. Resolve it on the original machine,
/// applying the same duplicate-ID and Pi overlap rules as discovery. The caller
/// still validates the entire file and its workspace before invoking OMP.
pub(crate) fn imported_omp_file(native_id: &str) -> Option<PathBuf> {
    let roots: Vec<_> = configured_provider_roots()
        .into_iter()
        .filter(|p| matches!(p.name, "omp" | "pi"))
        .collect();
    find_omp_file(&roots, native_id)
}

fn find_omp_file(roots: &[ProviderConfig], native_id: &str) -> Option<PathBuf> {
    discover_all_files_with_inventory(roots)
        .files
        .into_iter()
        .find(|f| {
            f.provider == "omp"
                && cached_omp_native_id(&f.path, f.stamp).as_deref() == Some(native_id)
        })
        .map(|f| f.path)
}

const MAX_OMP_HEADER_CACHE_ENTRIES: usize = 8192;

static OMP_HEADER_CACHE: LazyLock<Mutex<HashMap<PathBuf, (SourceScanStamp, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_omp_native_id(path: &Path, stamp: Option<SourceScanStamp>) -> Option<String> {
    let key = stamp.filter(|s| s.at_rest && s.ctime_nanos >= 0);
    if let Some(key) = key {
        if let Ok(cache) = OMP_HEADER_CACHE.lock() {
            if let Some((prior, id)) = cache.get(path) {
                if *prior == key {
                    return Some(id.clone());
                }
            }
        }
    }
    let header = crate::omp_session::read_session_header(path).ok()?;
    if let Some(key) = key {
        if let Ok(mut cache) = OMP_HEADER_CACHE.lock() {
            if cache.len() >= MAX_OMP_HEADER_CACHE_ENTRIES && !cache.contains_key(path) {
                cache.clear();
            }
            cache.insert(path.to_path_buf(), (key, header.native_id.clone()));
        }
    }
    Some(header.native_id)
}

#[derive(Clone, Debug)]
pub struct DiscoveredFile {
    pub path: PathBuf,
    pub provider: &'static str,
    pub modified_at_ms: i64,
    pub stamp: Option<SourceScanStamp>,
}

pub struct DiscoveryScan {
    pub files: Vec<DiscoveredFile>,
    pub inventory: SourceInventoryObservation,
    /// Sources left out because the machine's import scope excludes them, by
    /// provider. They are not in `files` or `inventory`: the history import
    /// reports progress against what it may ship.
    pub excluded_by_scope: BTreeMap<&'static str, u64>,
}

/// Whether a transcript source is inside the machine's import scope.
///
/// OpenCode keeps every session in one database, so the database is always a
/// source and the scope is applied to each session where it is read. Cursor
/// keeps one database per conversation and judges it, and the projection of the
/// same conversation, by the conversation's own start and folder. Every other
/// provider writes one transcript file per session, judged by the file and its
/// own first records.
pub fn source_in_import_scope(
    scope: &crate::import_scope::ImportScope,
    provider: &str,
    path: &Path,
) -> bool {
    let admitted = match provider {
        "opencode" => true,
        "cursor" | "grok" => crate::cursor_store::source_in_import_scope(scope, path),
        "antigravity" if scope.selected.is_some() => scope
            .admits(crate::import_scope::file_started_at(path), || {
                source_cwd(provider, path)
            }),
        _ => scope.admits_file(path),
    };
    admitted || (scope.selected.is_some() && launched_source(path))
}

/// Whether Longhouse launched the session this transcript belongs to: from
/// `longhouse claude` and its siblings, or from the web or phone. Launching is
/// consent for that one session, even in a project the owner did not tick; it
/// says nothing about the project.
///
/// Launchers bind the transcript in the shipper database before it grows
/// (`state::session_binding`), and the set is small, so it is read whole and
/// kept briefly: a scan asks this for every source the scope refuses. A binding
/// that lands late is seen by the next event or scan. An unreadable database
/// admits nothing new.
pub fn launched_source(path: &Path) -> bool {
    type Known = Option<(
        PathBuf,
        std::time::Instant,
        std::collections::HashSet<PathBuf>,
    )>;
    static KNOWN: std::sync::Mutex<Known> = std::sync::Mutex::new(None);
    const FRESH: std::time::Duration = std::time::Duration::from_secs(2);
    let (Ok(machine_dir), Ok(mut known)) = (crate::config::get_machine_dir(), KNOWN.lock()) else {
        return false;
    };
    let fresh = matches!(&*known, Some((dir, read_at, _)) if *dir == machine_dir && read_at.elapsed() < FRESH);
    if !fresh {
        let read = || -> anyhow::Result<std::collections::HashSet<PathBuf>> {
            let Some(conn) = crate::config::open_canonical_state(&machine_dir)? else {
                return Ok(Default::default());
            };
            let bindings = crate::state::session_binding::SessionBinding::new(&conn);
            Ok(bindings
                .list_bindings()?
                .into_iter()
                .map(|binding| PathBuf::from(binding.path))
                .collect())
        };
        match read() {
            Ok(paths) => *known = Some((machine_dir, std::time::Instant::now(), paths)),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "Cannot read which sessions Longhouse launched");
                if !matches!(&*known, Some((dir, ..)) if *dir == machine_dir) {
                    return false;
                }
            }
        }
    }
    let Some((_, _, paths)) = &*known else {
        return false;
    };
    let anchor = crate::import_scope::session_anchor(path);
    paths.contains(&anchor)
        || anchor
            .canonicalize()
            .is_ok_and(|physical| paths.contains(&physical))
}

/// The folder a transcript's session ran in, from wherever its provider keeps
/// it. The project list and the import scope both ask here, so a session is
/// never offered under one project and judged by another. OpenCode answers per
/// session (`OpenCodeSessionCandidate::directory`).
pub fn source_cwd(provider: &str, path: &Path) -> Option<String> {
    match provider {
        "cursor" | "grok" => crate::cursor_store::source_cwd(path),
        "antigravity" => antigravity_cwd(path),
        _ => crate::import_scope::file_cwd(path),
    }
}

/// Antigravity records the folder beside the transcript, in a database. A
/// session's folder never changes, so one that is found is not read again.
fn antigravity_cwd(path: &Path) -> Option<String> {
    static KNOWN: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Default::default);
    if let Some(cwd) = KNOWN.lock().ok().and_then(|known| known.get(path).cloned()) {
        return Some(cwd);
    }
    // `brain/<conversation>/.system_generated/logs/transcript.jsonl`
    let conversation = path.ancestors().nth(3)?.file_name()?.to_str()?;
    let cwd = crate::antigravity_workspace::antigravity_workspace(path, conversation)?.cwd;
    if let Ok(mut known) = KNOWN.lock() {
        known.insert(path.to_path_buf(), cwd.clone());
    }
    Some(cwd)
}

/// Discover sources and build a path-free provider inventory in one traversal.
///
/// SQLite-backed providers include the main database and its WAL in physical
/// footprint bytes. SHM files are transient mappings and are intentionally not
/// counted. The inventory never contains a local path or filename.
pub fn discover_all_files_with_inventory(providers: &[ProviderConfig]) -> DiscoveryScan {
    discover_files_in_scope(providers, &crate::config::import_scope())
}

/// `discover_all_files_with_inventory` for an explicit import scope.
pub fn discover_files_in_scope(
    providers: &[ProviderConfig],
    scope: &crate::import_scope::ImportScope,
) -> DiscoveryScan {
    let started = Instant::now();
    let now = SystemTime::now();
    let mut excluded_by_scope: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut files: Vec<(PathBuf, &'static str, SystemTime, Option<SourceScanStamp>)> = Vec::new();
    let mut inventory: BTreeMap<&'static str, ProviderSourceInventory> = BTreeMap::new();
    let mut scan_error_count = 0_u64;

    for provider in providers {
        // Provider transcript layouts are shallow; bounding depth keeps fallback
        // discovery from wandering into unrelated or pathological directory trees.
        for entry in WalkDir::new(&provider.root)
            .follow_links(false)
            .max_depth(provider_root_depth(provider.name))
            .into_iter()
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    scan_error_count = scan_error_count.saturating_add(1);
                    continue;
                }
            };
            let path = entry.path();
            if is_provider_session_file(provider, path) {
                let meta = match path.metadata() {
                    Ok(meta) => meta,
                    Err(_) => {
                        scan_error_count = scan_error_count.saturating_add(1);
                        continue;
                    }
                };
                if meta.len() == 0 {
                    continue;
                }
                if !source_in_import_scope(scope, provider.name, path) {
                    // Counted as sessions: a subagent transcript belongs to its parent.
                    if !is_subagent_transcript(path) {
                        *excluded_by_scope.entry(provider.name).or_default() += 1;
                    }
                    continue;
                }
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let source_bytes = meta.len();
                let (wal_meta, wal_bytes, footprint_errors) = source_wal_meta(provider, path);
                let sidecar_meta = if wal_meta.is_some() {
                    wal_meta
                } else if provider.name == "claude" {
                    claude_subagent_sidecar_meta(path)
                } else {
                    None
                };
                let stamp = source_scan_stamp_from_meta(&meta, sidecar_meta.as_ref(), now);
                let footprint_bytes = source_bytes.saturating_add(wal_bytes);
                scan_error_count = scan_error_count.saturating_add(footprint_errors);
                let modified_at_ms = system_time_ms(modified);
                let provider_inventory =
                    inventory
                        .entry(provider.name)
                        .or_insert_with(|| ProviderSourceInventory {
                            provider: provider.name.to_string(),
                            ..ProviderSourceInventory::default()
                        });
                provider_inventory.source_count = provider_inventory.source_count.saturating_add(1);
                provider_inventory.source_bytes =
                    provider_inventory.source_bytes.saturating_add(source_bytes);
                provider_inventory.wal_bytes =
                    provider_inventory.wal_bytes.saturating_add(wal_bytes);
                provider_inventory.footprint_bytes = provider_inventory
                    .footprint_bytes
                    .saturating_add(footprint_bytes);
                provider_inventory.oldest_modified_at_ms = Some(
                    provider_inventory
                        .oldest_modified_at_ms
                        .map_or(modified_at_ms, |current| current.min(modified_at_ms)),
                );
                provider_inventory.newest_modified_at_ms = Some(
                    provider_inventory
                        .newest_modified_at_ms
                        .map_or(modified_at_ms, |current| current.max(modified_at_ms)),
                );
                files.push((path.to_path_buf(), provider.name, modified, stamp));
            }
        }
    }

    // Only `pi` and `omp` can collide on the same physical session file.
    // Skipping `canonicalize()` for the other providers avoids tens of thousands
    // of redundant `realpath` / `__getattrlist` syscalls on every scan.
    let has_pi_provider = providers.iter().any(|p| p.name == "pi");
    let has_omp_provider = providers.iter().any(|p| p.name == "omp");
    let check_pi_omp_ambiguity = has_pi_provider && has_omp_provider;
    let pi_omp_canonical_providers: Vec<ProviderConfig> = if check_pi_omp_ambiguity {
        providers
            .iter()
            .filter(|p| p.name == "pi" || p.name == "omp")
            .map(|p| ProviderConfig {
                name: p.name,
                root: canonical_path(&p.root),
                extension: p.extension,
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut providers_by_physical_path: BTreeMap<PathBuf, BTreeSet<&'static str>> = BTreeMap::new();
    let mut pi_omp_physical_paths: HashMap<PathBuf, PathBuf> = HashMap::new();
    if check_pi_omp_ambiguity {
        for (path, provider, _, _) in &files {
            if *provider == "pi" || *provider == "omp" {
                let physical = pi_omp_physical_paths
                    .entry(path.clone())
                    .or_insert_with(|| canonical_path(path))
                    .clone();
                providers_by_physical_path
                    .entry(physical)
                    .or_default()
                    .insert(*provider);
            }
        }
    }
    let ambiguous_provider_paths: BTreeSet<PathBuf> = providers_by_physical_path
        .iter()
        .filter(|(_, providers)| providers.contains("pi") && providers.contains("omp"))
        .map(|(path, _)| path.clone())
        .collect();
    let mut omp_sources_by_native_id: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (path, provider, _, stamp) in &files {
        if *provider == "omp" {
            if let Some(native_id) = cached_omp_native_id(path, *stamp) {
                omp_sources_by_native_id
                    .entry(native_id)
                    .or_default()
                    .push(path.clone());
            }
        }
    }
    let ambiguous_omp_paths: BTreeSet<PathBuf> = omp_sources_by_native_id
        .values()
        .filter(|paths| paths.iter().collect::<BTreeSet<_>>().len() > 1)
        .flatten()
        .cloned()
        .collect();
    let mut seen = BTreeSet::new();
    let mut files = files
        .into_iter()
        .filter_map(|(path, provider, modified, stamp)| {
            if check_pi_omp_ambiguity && (provider == "pi" || provider == "omp") {
                let physical_path = pi_omp_physical_paths
                    .get(&path)
                    .map(PathBuf::as_path)
                    .unwrap_or(path.as_path());
                let matches_pi = pi_omp_canonical_providers.iter().any(|p| {
                    p.name == "pi"
                        && physical_path.starts_with(&p.root)
                        && is_provider_session_file(p, physical_path)
                });
                let matches_omp = pi_omp_canonical_providers.iter().any(|p| {
                    p.name == "omp"
                        && physical_path.starts_with(&p.root)
                        && is_provider_session_file(p, physical_path)
                });
                if ambiguous_provider_paths.contains(physical_path) || (matches_pi && matches_omp) {
                    return None;
                }
            }
            if provider == "omp" && ambiguous_omp_paths.contains(&path) {
                return None;
            }
            seen.insert((path.clone(), provider))
                .then_some(DiscoveredFile {
                    path,
                    provider,
                    modified_at_ms: system_time_ms(modified),
                    stamp,
                })
        })
        .collect::<Vec<_>>();
    files.sort_by(|left, right| {
        right
            .modified_at_ms
            .cmp(&left.modified_at_ms)
            .then_with(|| left.path.cmp(&right.path))
    });
    let providers = inventory.into_values().collect::<Vec<_>>();
    let source_count = providers.iter().map(|item| item.source_count).sum();
    let source_bytes = providers.iter().map(|item| item.source_bytes).sum();
    let wal_bytes = providers.iter().map(|item| item.wal_bytes).sum();
    let footprint_bytes = providers.iter().map(|item| item.footprint_bytes).sum();
    DiscoveryScan {
        files,
        inventory: SourceInventoryObservation {
            observed_at: chrono::Utc::now().to_rfc3339(),
            scan_duration_ms: started.elapsed().as_millis() as u64,
            scan_error_count,
            source_count,
            source_bytes,
            wal_bytes,
            footprint_bytes,
            providers,
        },
        excluded_by_scope,
    }
}

/// How much of this machine's local history the import scope covers, per
/// provider. Read-only: `longhouse machine scope` shows it and the installers'
/// prompt quotes it, so a choice is made knowing what it hides. Counts are
/// sessions: a provider's subagent transcripts belong to their parent and are
/// not counted again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScopeSummaryProvider {
    pub provider: String,
    pub in_scope: u64,
    pub outside_scope: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScopeSummary {
    /// The scope in force, or the one the agent will settle on when it first
    /// starts if nobody has chosen.
    pub scope: crate::import_scope::ImportScope,
    /// Whether `scope` is stored on this machine (a file exists).
    pub stored: bool,
    pub described: String,
    pub providers: Vec<ScopeSummaryProvider>,
    pub total_in_scope: u64,
    pub total_outside_scope: u64,
    /// Second accounts found here and not turned on. Not counted above.
    pub other_accounts: Vec<OtherAccount>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OtherAccount {
    #[serde(flatten)]
    pub account: AccountHome,
    pub sessions: u64,
}

fn other_accounts(scope: &crate::import_scope::ImportScope) -> Vec<OtherAccount> {
    let Some(user_home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    longhouse_core::accounts::find_other_accounts(&user_home)
        .into_iter()
        .filter(|account| !scope.accounts.contains(account))
        .filter_map(|account| {
            let roots = existing_provider_roots(vec![ProviderConfig {
                name: canonical_provider_name(&account.provider)?,
                root: account.sessions_root()?,
                extension: "jsonl",
            }]);
            let everything = crate::import_scope::ImportScope::all("preview");
            let sessions = discover_files_in_scope(&roots, &everything)
                .files
                .iter()
                .filter(|file| !is_subagent_transcript(&file.path))
                .count() as u64;
            Some(OtherAccount { account, sessions })
        })
        .collect()
}

pub(crate) fn is_subagent_transcript(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "subagents")
}

pub fn scope_summary(
    providers: &[ProviderConfig],
    scope: crate::import_scope::ImportScope,
    stored: bool,
) -> ScopeSummary {
    let scan = discover_files_in_scope(providers, &scope);
    let mut counts: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for file in &scan.files {
        if file.provider != "opencode" && !is_subagent_transcript(&file.path) {
            counts.entry(file.provider.to_string()).or_default().0 += 1;
        }
    }
    for (provider, excluded) in &scan.excluded_by_scope {
        counts.entry((*provider).to_string()).or_default().1 += excluded;
    }
    // OpenCode's database is one source holding many sessions; count sessions.
    let opencode_dbs: Vec<&DiscoveredFile> = scan
        .files
        .iter()
        .filter(|file| file.provider == "opencode")
        .collect();
    if !opencode_dbs.is_empty() {
        let (mut inside, mut outside) = (0_u64, 0_u64);
        for file in opencode_dbs {
            let sessions =
                crate::opencode_db::list_opencode_sessions_page(&file.path, usize::MAX >> 1, 0)
                    .unwrap_or_default();
            for session in &sessions {
                if session.in_import_scope(&scope) {
                    inside += 1;
                } else {
                    outside += 1;
                }
            }
        }
        counts.insert("opencode".to_string(), (inside, outside));
    }
    let providers: Vec<ScopeSummaryProvider> = counts
        .into_iter()
        .map(
            |(provider, (in_scope, outside_scope))| ScopeSummaryProvider {
                provider,
                in_scope,
                outside_scope,
            },
        )
        .collect();
    ScopeSummary {
        described: scope.describe(),
        total_in_scope: providers.iter().map(|item| item.in_scope).sum(),
        total_outside_scope: providers.iter().map(|item| item.outside_scope).sum(),
        other_accounts: other_accounts(&scope),
        scope,
        stored,
        providers,
    }
}

/// One project on this machine, as Longhouse.app lists it before anything syncs.
#[derive(Debug, Default, serde::Serialize)]
pub struct LocalProject {
    pub path: PathBuf,
    /// Sessions per agent.
    pub agents: BTreeMap<String, u64>,
    pub sessions: u64,
    pub bytes: u64,
    pub last_used_ms: i64,
    /// Whether the folder is still there: test runs and deleted worktrees leave
    /// hundreds that are not. A folder macOS guards is not checked.
    pub exists: bool,
    /// Whether the stored scope syncs this project, and with its past sessions.
    pub selected: bool,
    pub past: bool,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct LocalProjects {
    /// Most recently used first.
    pub projects: Vec<LocalProject>,
    /// Sessions that record no folder. They are never offered, so never sync.
    pub unplaced: u64,
    pub errors: u64,
    /// Whether the owner has chosen by project on this machine.
    pub chosen: bool,
    pub other_accounts: Vec<OtherAccount>,
}

/// Every project coding agents have worked in here. Reads transcript heads and
/// provider metadata; sends nothing and writes nothing.
pub fn local_projects(
    providers: &[ProviderConfig],
    scope: &crate::import_scope::ImportScope,
) -> LocalProjects {
    let everything = crate::import_scope::ImportScope::all("preview");
    let scan = discover_files_in_scope(providers, &everything);
    let mut result = LocalProjects {
        errors: scan.inventory.scan_error_count,
        chosen: scope.selected.as_ref().is_some_and(|list| !list.is_empty()),
        other_accounts: other_accounts(scope),
        ..LocalProjects::default()
    };
    let mut projects: BTreeMap<PathBuf, LocalProject> = BTreeMap::new();
    let mut add = |provider: &str, cwd: Option<String>, bytes: u64, used_ms: i64| {
        let Some(cwd) = cwd else {
            return false;
        };
        let key = crate::import_scope::project_key(&cwd);
        if key.parent().is_none() {
            return false; // the whole disk is not a project
        }
        let project = projects.entry(key.clone()).or_default();
        project.path = key;
        *project.agents.entry(provider.to_string()).or_default() += 1;
        project.sessions += 1;
        project.bytes += bytes;
        project.last_used_ms = project.last_used_ms.max(used_ms);
        true
    };
    // Cursor can keep a store and a projection of one conversation; the scan
    // is newest first, and either names the same folder.
    let mut cursor_seen = std::collections::HashSet::new();
    for file in &scan.files {
        if is_subagent_transcript(&file.path) {
            continue;
        }
        if file.provider == "opencode" {
            match crate::opencode_db::list_opencode_sessions_page(&file.path, usize::MAX >> 1, 0) {
                Ok(sessions) => {
                    for session in sessions {
                        if !add("opencode", session.directory, 0, session.updated_ms) {
                            result.unplaced += 1;
                        }
                    }
                }
                Err(_) => result.errors += 1,
            }
            continue;
        }
        let is_cursor = matches!(file.provider, "cursor" | "grok");
        if is_cursor
            && crate::cursor_store::conversation_id(&file.path)
                .is_some_and(|id| !cursor_seen.insert((file.provider, id)))
        {
            continue;
        }
        let cwd = source_cwd(file.provider, &file.path);
        let bytes = file.path.metadata().map(|meta| meta.len()).unwrap_or(0);
        if !add(file.provider, cwd, bytes, file.modified_at_ms) {
            result.unplaced += 1;
        }
    }
    for project in projects.values_mut() {
        project.exists = crate::import_scope::folder_may_exist(&project.path);
        if let Some(ticked) = scope
            .selected
            .iter()
            .flatten()
            .find(|ticked| ticked.path == project.path)
        {
            project.selected = true;
            project.past = ticked.since.is_none();
        }
    }
    result.projects = projects.into_values().collect();
    result
        .projects
        .sort_by_key(|project| std::cmp::Reverse(project.last_used_ms));
    result
}

/// `longhouse-engine device projects`: what Longhouse.app offers to sync.
pub fn cmd_projects() -> anyhow::Result<()> {
    let (scope, _) = crate::config::preview_import_scope(&crate::config::get_machine_dir()?)?;
    println!(
        "{}",
        serde_json::to_string(&local_projects(&get_providers(), &scope))?
    );
    Ok(())
}

/// `longhouse-engine device import-scope`: print the scope in force (or the one
/// the agent will settle on) and what it covers on this machine.
pub fn cmd_import_scope(json: bool) -> anyhow::Result<()> {
    let machine_dir = crate::config::get_machine_dir()?;
    let (scope, stored) = crate::config::preview_import_scope(&machine_dir)?;
    let summary = scope_summary(&get_providers(), scope, stored);
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
        return Ok(());
    }
    if summary.stored {
        println!(
            "Import scope: {} (set by {})",
            summary.described, summary.scope.chosen_via
        );
    } else {
        println!(
            "Import scope: not chosen yet; the Machine Agent will use: {}",
            summary.described
        );
    }
    for item in &summary.providers {
        println!(
            "  {:<12} {} in scope, {} not imported",
            item.provider, item.in_scope, item.outside_scope
        );
    }
    println!(
        "  {:<12} {} in scope, {} not imported",
        "total", summary.total_in_scope, summary.total_outside_scope
    );
    if !summary.other_accounts.is_empty() {
        println!("Other accounts on this computer, not imported:");
        for other in &summary.other_accounts {
            println!(
                "  {:<12} {} ({} session{})",
                other.account.provider,
                other.account.home.display(),
                other.sessions,
                if other.sessions == 1 { "" } else { "s" }
            );
        }
    }
    Ok(())
}

fn source_wal_meta(
    provider: &ProviderConfig,
    path: &Path,
) -> (Option<std::fs::Metadata>, u64, u64) {
    if provider.name != "opencode"
        && !crate::cursor_store::is_cursor_harness_provider(provider.name)
    {
        return (None, 0, 0);
    }
    if !crate::cursor_store::is_cursor_store_database_path(path)
        && !(provider.name == "opencode" && crate::opencode_db::is_opencode_database_path(path))
    {
        return (None, 0, 0);
    }
    let Some(file_name) = path.file_name().and_then(|value| value.to_str()) else {
        return (None, 0, 1);
    };
    let wal_path = path.with_file_name(format!("{file_name}-wal"));
    match wal_path.metadata() {
        Ok(metadata) => {
            let len = metadata.len();
            (Some(metadata), len, 0)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => (None, 0, 0),
        Err(_) => (None, 0, 1),
    }
}

fn system_time_ms(value: SystemTime) -> i64 {
    value
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn canonical_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn provider_matches_path_with_physical(
    provider: &ProviderConfig,
    path: &Path,
    physical_path: &mut Option<PathBuf>,
) -> bool {
    if path.starts_with(&provider.root) && is_provider_session_file(provider, path) {
        return true;
    }
    let physical = physical_path
        .get_or_insert_with(|| canonical_path(path))
        .as_path();
    let root = canonical_path(&provider.root);
    if physical == path && root == provider.root {
        return false;
    }
    physical.starts_with(&root)
        && is_provider_session_file(
            &ProviderConfig {
                name: provider.name,
                root,
                extension: provider.extension,
            },
            physical,
        )
}

fn matching_provider_names(path: &Path, providers: &[ProviderConfig]) -> Vec<&'static str> {
    let mut physical_path = None;
    providers
        .iter()
        .filter(|provider| provider_matches_path_with_physical(provider, path, &mut physical_path))
        .map(|provider| provider.name)
        .collect()
}

fn ambiguous_provider_path(path: &Path, providers: &[ProviderConfig]) -> bool {
    let matches = matching_provider_names(path, providers);
    matches.contains(&"pi") && matches.contains(&"omp")
}

/// Determine the provider name for a file path based on registered providers.
///
/// Uses `Path::starts_with` for correct component-level matching
/// (avoids false positives like `projects2/` matching `projects/`).
pub fn provider_for_path(
    path: &std::path::Path,
    providers: &[ProviderConfig],
) -> Option<&'static str> {
    let matches = matching_provider_names(path, providers);
    if matches.contains(&"pi") && matches.contains(&"omp") {
        return None;
    }
    matches.into_iter().next()
}
/// Return every configured provider whose existing source-path rules match a
/// path, including names that are later rejected as canonically ambiguous.
///
/// Shadow's optional process scan uses this only to choose which provider
/// roots may need traversal; final source discovery still applies the
/// ambiguity and native-identity guards in `discover_all_files`.
pub(crate) fn matching_provider_names_for_path(
    path: &Path,
    providers: &[ProviderConfig],
) -> Vec<&'static str> {
    matching_provider_names(path, providers)
}

/// Provider hook paths are hints, not permission to enroll a second transcript.
/// Antigravity's transcript.jsonl truncates tool output and stringifies args.
/// Use its full native transcript for discovery, hooks and Console. Resolve
/// summary hints even before the full file arrives; never fall back to lossy data.
/// The short file marked 19 of 215 steps of one run truncated. Console and discovery once
/// picked different files and the served workspace showed every event twice; the fix is
/// source selection here, never a filter in the UI.
pub(crate) fn canonical_transcript_hint<'a>(provider: &str, path: &'a Path) -> Cow<'a, Path> {
    if provider.eq_ignore_ascii_case("antigravity")
        && path
            .file_name()
            .is_some_and(|name| name == "transcript.jsonl")
        && path.parent().is_some_and(|parent| {
            parent.file_name().is_some_and(|name| name == "logs")
                && parent.parent().is_some_and(|system| {
                    system
                        .file_name()
                        .is_some_and(|name| name == ".system_generated")
                })
        })
    {
        Cow::Owned(path.with_file_name("transcript_full.jsonl"))
    } else {
        Cow::Borrowed(path)
    }
}

/// Map an Antigravity task-log change back to its owning full transcript.
///
/// `.system_generated/tasks/<id>.log` is provider state, not an independent
/// session source. The task log has no complete session identity or parser
/// contract of its own, so enrolling it would create a duplicate/empty
/// session. A watcher event can still wake the authoritative parent archive,
/// whose `INVOKE_SUBAGENT`/task evidence is the only source Longhouse can
/// interpret without inventing a child identity.
/// The child does not name its parent; the parent's `INVOKE_SUBAGENT` result
/// (`conversationId`, `logAbsoluteUri`) is the only authoritative edge. Do not
/// recover lineage by scanning sibling `brain/*/` transcripts from the child:
/// that put a 126-directory scan on the shipper hot path for every child parse.
/// This is a layout-scoped watcher rule, not a claim about every Antigravity
/// release or a substitute for a current native source receipt.
fn antigravity_task_log_parent_transcript(path: &Path) -> Option<PathBuf> {
    if path.extension().and_then(|value| value.to_str()) != Some("log")
        || path.file_stem().and_then(|value| value.to_str()).is_none()
    {
        return None;
    }
    let tasks = path.parent()?;
    if tasks.file_name().and_then(|value| value.to_str()) != Some("tasks") {
        return None;
    }
    let system_generated = tasks.parent()?;
    if system_generated
        .file_name()
        .and_then(|value| value.to_str())
        != Some(".system_generated")
    {
        return None;
    }
    let conversation = system_generated.parent()?;
    conversation.file_name().and_then(|value| value.to_str())?;
    let brain = conversation.parent()?;
    if brain.file_name().and_then(|value| value.to_str()) != Some("brain") {
        return None;
    }
    Some(system_generated.join("logs").join("transcript_full.jsonl"))
}

/// Owned by the watcher. Index every changed source before routing any
/// event in the batch, so two new files with one id cannot race each other.
#[derive(Default)]
pub(crate) struct OmpWatcherIndex {
    paths: HashMap<String, BTreeSet<PathBuf>>,
    directories: Vec<(PathBuf, SystemTime)>,
    scanned: Option<(u64, Instant)>,
}

impl OmpWatcherIndex {
    fn native_id(path: &Path, providers: &[ProviderConfig]) -> Option<String> {
        if path.extension()? != "jsonl"
            || path
                .components()
                .any(|c| c.as_os_str() == crate::fork_staging::FORK_STAGE_DIR_NAME)
        {
            return None;
        }
        providers.iter().filter(|p| p.name == "omp").find_map(|p| {
            let root = if path.starts_with(&p.root) {
                Cow::Borrowed(p.root.as_path())
            } else {
                Cow::Owned(canonical_path(&p.root))
            };
            crate::omp_session::session_path_header(&root, path).map(|header| header.native_id)
        })
    }

    fn observe(&mut self, path: &Path, providers: &[ProviderConfig]) {
        if let Some(id) = Self::native_id(path, providers) {
            self.paths
                .entry(id)
                .or_default()
                .insert(canonical_path(path));
        }
    }

    pub(crate) fn refresh<'a>(
        &mut self,
        providers: &[ProviderConfig],
        losses: u64,
        paths: impl Iterator<Item = &'a Path>,
    ) {
        let mut changed = paths
            .filter(|path| {
                path.extension().is_some_and(|e| e == "jsonl")
                    && providers
                        .iter()
                        .any(|p| p.name == "omp" && path.starts_with(&p.root))
            })
            .peekable();
        if changed.peek().is_none() {
            return;
        }
        // Reconcile missed events and reclaim abandoned names even on
        // backends that silently coalesce notifications.
        if !self.scanned.is_some_and(|(prior, at)| {
            prior == losses && at.elapsed() < std::time::Duration::from_secs(300)
        }) || self.directories.iter().any(|(dir, prior)| {
            std::fs::metadata(dir)
                .and_then(|m| m.modified())
                .ok()
                .as_ref()
                != Some(prior)
        }) {
            self.paths.clear();
            self.directories.clear();
            for root in providers.iter().filter(|p| p.name == "omp") {
                for entry in WalkDir::new(&root.root)
                    .max_depth(DISCOVERY_MAX_DEPTH)
                    .into_iter()
                    .filter_map(Result::ok)
                {
                    // Recheck directory timestamps on the next batch. An append
                    // leaves them alone, a missed sibling creation does not.
                    if entry.file_type().is_dir() {
                        if let Ok(stamp) =
                            std::fs::metadata(entry.path()).and_then(|m| m.modified())
                        {
                            self.directories.push((entry.into_path(), stamp));
                        }
                    } else if entry.file_type().is_file() {
                        self.observe(entry.path(), providers);
                    }
                }
            }
            self.scanned = Some((losses, Instant::now()));
        }
        for path in changed {
            self.observe(path, providers);
        }
    }

    fn unique(&mut self, path: &Path, providers: &[ProviderConfig]) -> bool {
        let Some(id) = Self::native_id(path, providers) else {
            return false;
        };
        // A header can finish materializing between batch refresh and routing.
        let candidate = canonical_path(path);
        let paths = self.paths.entry(id.clone()).or_default();
        paths.insert(candidate.clone());
        !paths.iter().any(|other| {
            other != &candidate && Self::native_id(other, providers).as_ref() == Some(&id)
        })
    }
}

#[cfg(test)]
pub fn session_path_for_watcher_event(
    path: &Path,
    providers: &[ProviderConfig],
) -> Option<(PathBuf, &'static str)> {
    let mut index = OmpWatcherIndex::default();
    index.refresh(providers, 0, std::iter::once(path));
    route_watcher_event(path, providers, &mut index)
}

pub(crate) fn route_watcher_event(
    path: &Path,
    providers: &[ProviderConfig],
    index: &mut OmpWatcherIndex,
) -> Option<(PathBuf, &'static str)> {
    if ambiguous_provider_path(path, providers) {
        return None;
    }
    for provider in providers {
        if !path.starts_with(&provider.root) {
            continue;
        }
        if provider.name == "opencode" {
            if let Some(db_path) = opencode_database_path_for_event(path) {
                return Some((db_path, provider.name));
            }
            continue;
        }
        if provider.name == "omp" {
            if index.unique(path, providers) {
                return Some((path.to_path_buf(), provider.name));
            }
            continue;
        }
        if provider.name == "grok" {
            if let Some(db_path) = grok_database_path_for_event(path) {
                return Some((db_path, provider.name));
            }
            continue;
        }
        if provider.name == "cursor" {
            if let Some(db_path) = cursor_database_path_for_event(path) {
                return Some((db_path, provider.name));
            }
            if is_provider_session_file(provider, path) {
                return Some((path.to_path_buf(), provider.name));
            }
            continue;
        }
        if provider.name == "antigravity" {
            if let Some(parent_transcript) = antigravity_task_log_parent_transcript(path) {
                if parent_transcript.starts_with(&provider.root) {
                    return Some((parent_transcript, provider.name));
                }
            }
            if is_provider_session_file(provider, path) {
                return Some((path.to_path_buf(), provider.name));
            }
            continue;
        }
        if provider.name == "claude" {
            if let Some(transcript) = claude_subagent_transcript_for_sidecar(path) {
                return Some((transcript, provider.name));
            }
        }
        if is_provider_session_file(provider, path) {
            return Some((path.to_path_buf(), provider.name));
        }
    }
    if let Ok(physical) = path.canonicalize() {
        if physical != path {
            return route_watcher_event(&physical, providers, index);
        }
    }
    None
}

fn claude_subagent_transcript_for_sidecar(path: &Path) -> Option<PathBuf> {
    let name = path.file_name().and_then(|value| value.to_str())?;
    let stem = name.strip_suffix(".meta.json")?;
    if !stem.starts_with("agent-") {
        return None;
    }
    if !path
        .components()
        .any(|component| component.as_os_str() == "subagents")
    {
        return None;
    }
    let transcript = path.with_file_name(format!("{stem}.jsonl"));
    transcript.is_file().then_some(transcript)
}

fn cursor_database_path_for_event(path: &Path) -> Option<PathBuf> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("store.db") => Some(path.to_path_buf()),
        Some("store.db-wal") => Some(path.with_file_name("store.db")),
        // SQLite readers update WAL shared-memory coordination state. Treating
        // that ephemeral write as source data makes our own read enqueue the
        // database again forever. Durable commits also touch the WAL or DB.
        Some("store.db-shm") => None,
        _ => None,
    }
}

/// Grok Build's `session.sqlite`, the same way as Cursor's `store.db`.
fn grok_database_path_for_event(path: &Path) -> Option<PathBuf> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("session.sqlite") => Some(path.to_path_buf()),
        Some("session.sqlite-wal") => Some(path.with_file_name("session.sqlite")),
        // Our own reads touch `-shm`; see `cursor_database_path_for_event`.
        _ => None,
    }
}

fn opencode_database_path_for_event(path: &Path) -> Option<PathBuf> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    // Our own reads touch `-shm`; see `cursor_database_path_for_event`.
    if name.ends_with(".db-shm") {
        return None;
    }
    let database = match name.strip_suffix("-wal") {
        Some(database) => path.with_file_name(database),
        None => path.to_path_buf(),
    };
    crate::opencode_db::is_opencode_database_path(&database).then_some(database)
}

fn is_provider_session_file(provider: &ProviderConfig, path: &Path) -> bool {
    if path
        .components()
        .any(|component| component.as_os_str() == crate::fork_staging::FORK_STAGE_DIR_NAME)
    {
        return false;
    }
    if provider.name == "opencode" {
        return crate::opencode_db::is_opencode_database_path(path);
    }
    if provider.name == "codex" && crate::compressed_source::is_compressed_transcript(path) {
        // Codex compresses older rollouts in place (`rollout-*.jsonl.zst`).
        return true;
    }
    if provider.name == "cursor" {
        if path.file_name().and_then(|name| name.to_str()) == Some("store.db") {
            return true;
        }
        return provider.extension == "jsonl"
            && path.extension().and_then(|value| value.to_str()) == Some("jsonl")
            && path
                .components()
                .any(|component| component.as_os_str() == "agent-transcripts");
    }
    if provider.name == "grok" {
        return path.file_name().and_then(|name| name.to_str()) == Some("session.sqlite");
    }
    if provider.name == "cursor_acp" {
        return path.extension().and_then(|value| value.to_str()) == Some("jsonl");
    }
    if provider.name == "pi" {
        // Both the upstream cwd-encoded session tree and the historical
        // pi-console store are append-only JSONL sources. Keep this predicate
        // deliberately filename-agnostic: Pi permits explicit session paths.
        return path.extension().and_then(|value| value.to_str()) == Some("jsonl");
    }
    if provider.name == "omp" {
        return crate::omp_session::is_session_path(&provider.root, path);
    }
    let extension_matches = path
        .extension()
        .is_some_and(|ext| ext == provider.extension);
    if !extension_matches {
        return false;
    }
    if provider.name == "antigravity" {
        if provider.extension == "json" {
            // Legacy Gemini/Antigravity keeps one rewritten message log at
            // ~/.gemini/tmp/<project>/logs.json. Other JSON files under tmp
            // are configuration or sidecars and are not sessions.
            return path.file_name().and_then(|name| name.to_str()) == Some("logs.json");
        }
        return path.file_name().and_then(|name| name.to_str()) == Some("transcript_full.jsonl");
    }
    if provider.name == "claude" && is_workflow_journal(path) {
        // Dynamic-workflow runs write a `journal.jsonl` control ledger alongside
        // the real `agent-*.jsonl` subagent transcripts. It carries only
        // {type:"started"|"result"} bookkeeping lines (no role events), so it is
        // not a session — shipping it just pollutes the timeline with an empty
        // session row. The sibling agent transcripts are still discovered.
        return false;
    }
    true
}

/// True for a Claude dynamic-workflow `journal.jsonl` ledger, i.e. a file named
/// `journal.jsonl` living under a `.../subagents/workflows/<run>/` directory.
fn is_workflow_journal(path: &Path) -> bool {
    if path.file_name().and_then(|name| name.to_str()) != Some("journal.jsonl") {
        return false;
    }
    let parent = match path.parent().and_then(|p| p.parent()) {
        Some(p) => p,
        None => return false,
    };
    parent.file_name().and_then(|name| name.to_str()) == Some("workflows")
        && parent
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|name| name.to_str())
            == Some("subagents")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import_scope::ImportScope;
    use std::fs;

    fn claude_root(dir: &Path) -> Vec<ProviderConfig> {
        vec![ProviderConfig {
            name: "claude",
            root: dir.canonicalize().unwrap(),
            extension: "jsonl",
        }]
    }

    #[test]
    fn scope_keeps_older_sources_out_of_files_and_inventory() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("old.jsonl"), "{\"cwd\":\"/work/a\"}\n").unwrap();
        fs::write(
            root.path().join("older-elsewhere.jsonl"),
            "{\"cwd\":\"/work/z\"}\n",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let since = chrono::Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(60));
        fs::write(root.path().join("new.jsonl"), "{\"cwd\":\"/work/z\"}\n").unwrap();
        let providers = claude_root(root.path());

        // No scope: everything, and nothing is excluded.
        let all = discover_files_in_scope(&providers, &ImportScope::all("cli"));
        assert_eq!(all.files.len(), 3);
        assert!(all.excluded_by_scope.is_empty());

        // From now on: only the new session; the rest is counted, not listed,
        // and the inventory (which drives import progress) covers only what may ship.
        let from_now = ImportScope::starting(since, "cli");
        let scan = discover_files_in_scope(&providers, &from_now);
        let names: Vec<_> = scan
            .files
            .iter()
            .map(|file| file.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["new.jsonl"]);
        assert_eq!(scan.excluded_by_scope.get("claude"), Some(&2));
        assert_eq!(scan.inventory.source_count, 1);

        // Opting one project in brings back that project's old session only.
        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..from_now
        };
        let scan = discover_files_in_scope(&providers, &with_project);
        let mut names: Vec<_> = scan
            .files
            .iter()
            .map(|file| file.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["new.jsonl", "old.jsonl"]);
        assert_eq!(scan.excluded_by_scope.get("claude"), Some(&1));
    }

    /// The whole promise of choosing by project: an unticked one is listed and
    /// never discovered, unless Longhouse launched that very session.
    #[test]
    fn unticked_projects_are_listed_but_only_launched_sessions_of_theirs_ship() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let sessions = home.join("projects");
        fs::create_dir_all(sessions.join("bare/subagents")).unwrap();
        let line =
            |cwd: &str| format!("{{\"cwd\":\"{cwd}\",\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n");
        for (name, cwd) in [
            ("mine", "/w/mine"),
            ("bare", "/w/client"),
            ("launched", "/w/client"),
        ] {
            fs::write(sessions.join(format!("{name}.jsonl")), line(cwd)).unwrap();
        }
        fs::write(
            sessions.join("bare/subagents/agent-1.jsonl"),
            line("/w/mine"),
        )
        .unwrap();
        fs::write(sessions.join("nowhere.jsonl"), "{\"type\":\"summary\"}\n").unwrap();
        let state = home.join(".longhouse");
        fs::create_dir_all(state.join("agent")).unwrap();
        let conn =
            crate::state::db::open_db(Some(&state.join("agent/longhouse-shipper.db"))).unwrap();
        let launched = sessions.join("launched.jsonl");
        crate::state::session_binding::SessionBinding::new(&conn)
            .bind(&launched.to_string_lossy(), "managed", "claude")
            .unwrap();
        let scope = ImportScope::only(
            vec![crate::import_scope::SelectedProject {
                path: "/w/mine".into(),
                since: None,
            }],
            chrono::Utc::now(),
            "app",
        );
        let providers = claude_root(&sessions);
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(state.as_os_str())),
            ],
            || {
                let scan = discover_files_in_scope(&providers, &scope);
                let mut names: Vec<_> = scan
                    .files
                    .iter()
                    .map(|file| file.path.file_name().unwrap().to_string_lossy().to_string())
                    .collect();
                names.sort();
                assert_eq!(names, vec!["launched.jsonl", "mine.jsonl"]);

                let listed = local_projects(&providers, &scope);
                assert!(listed.chosen);
                assert_eq!(listed.unplaced, 1);
                let rows: Vec<_> = listed
                    .projects
                    .iter()
                    .map(|p| (p.path.to_str().unwrap(), p.sessions, p.selected, p.past))
                    .collect();
                assert!(rows.contains(&("/w/mine", 1, true, true)), "{rows:?}");
                assert!(rows.contains(&("/w/client", 2, false, false)), "{rows:?}");
            },
        );
    }

    #[test]
    fn widening_the_scope_admits_what_the_narrow_one_left_out() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("old.jsonl"), "{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let providers = claude_root(root.path());
        let narrow = ImportScope::starting(chrono::Utc::now(), "cli");
        assert!(discover_files_in_scope(&providers, &narrow)
            .files
            .is_empty());
        let wide = ImportScope::all("cli");
        assert_eq!(discover_files_in_scope(&providers, &wide).files.len(), 1);
    }

    #[test]
    fn opencode_database_is_always_a_source_and_gated_per_session() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("opencode.db"),
            "not a database but non-empty",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let providers = vec![ProviderConfig {
            name: "opencode",
            root: root.path().canonicalize().unwrap(),
            extension: "db",
        }];
        let scope = ImportScope::starting(chrono::Utc::now(), "cli");
        let scan = discover_files_in_scope(&providers, &scope);
        assert_eq!(
            scan.files.len(),
            1,
            "sessions inside are gated where they are read"
        );
        assert!(scan.excluded_by_scope.is_empty());
    }

    #[test]
    fn the_summary_counts_sessions_not_subagent_files_and_uses_the_scope_it_is_given() {
        let root = tempfile::tempdir().unwrap();
        let session = "11111111-2222-3333-4444-555555555555";
        let project = root.path().join("-work-a");
        fs::create_dir_all(project.join(session).join("subagents")).unwrap();
        fs::write(project.join(format!("{session}.jsonl")), "{}\n").unwrap();
        fs::write(
            project
                .join(session)
                .join("subagents")
                .join("agent-1.jsonl"),
            "{}\n",
        )
        .unwrap();
        fs::write(
            project.join("22222222-2222-3333-4444-555555555555.jsonl"),
            "{}\n",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let providers = claude_root(root.path());

        // Nothing chosen and the agent would import everything: all in scope.
        let all = scope_summary(&providers, ImportScope::all("unset"), false);
        assert_eq!((all.total_in_scope, all.total_outside_scope), (2, 0));
        assert!(!all.stored);

        // From now on: every existing session is outside, subagents not counted twice.
        let from_now = scope_summary(
            &providers,
            ImportScope::starting(chrono::Utc::now(), "default"),
            true,
        );
        assert_eq!(
            (from_now.total_in_scope, from_now.total_outside_scope),
            (0, 2)
        );
        assert_eq!(from_now.providers.len(), 1);
    }

    #[test]
    fn watcher_events_for_sources_outside_the_scope_are_dropped() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old.jsonl");
        fs::write(&old, "{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let scope = ImportScope::starting(chrono::Utc::now(), "cli");
        std::thread::sleep(std::time::Duration::from_millis(60));
        let new = root.path().join("new.jsonl");
        fs::write(&new, "{}\n").unwrap();
        assert!(!source_in_import_scope(&scope, "claude", &old));
        assert!(source_in_import_scope(&scope, "claude", &new));
        assert!(source_in_import_scope(&scope, "opencode", &old));
    }

    #[test]
    #[cfg(unix)]
    fn physical_watcher_paths_match_provider_roots_reached_through_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = home.join(".codex/sessions");
        fs::create_dir_all(&root).unwrap();
        let alias = temp.path().join("home-alias");
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let alias_file = alias.join(".codex/sessions/reply.jsonl");
        fs::write(&alias_file, b"{}\n").unwrap();
        let physical_file = alias_file.canonicalize().unwrap();
        let providers = existing_provider_roots(provider_candidates(
            &alias,
            &alias.join(".claude"),
            &alias.join(".config"),
        ));
        assert_eq!(
            session_path_for_watcher_event(&physical_file, &providers),
            Some((physical_file.clone(), "codex")),
        );
        assert_eq!(provider_for_path(&alias_file, &providers), Some("codex"));
        assert_eq!(
            discover_all_files(&providers),
            vec![(physical_file, "codex")],
        );
    }

    /// Root of the committed Claude dynamic-workflow fixture tree.
    /// Mirrors the real on-disk layout produced by a `/deep-research` run.
    fn workflow_fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("workflows")
            .join("claude")
    }

    const FIXTURE_SID: &str = "11111111-2222-3333-4444-555555555555";
    const FIXTURE_RUN: &str = "wf_testrun01";

    fn claude_provider_for(root: &Path) -> ProviderConfig {
        ProviderConfig {
            name: "claude",
            root: root.to_path_buf(),
            extension: "jsonl",
        }
    }

    #[test]
    fn inventory_aggregates_without_leaking_paths_and_counts_sqlite_wal() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_root = tmp.path().join("private-claude-path");
        let opencode_root = tmp.path().join("private-opencode-path");
        fs::create_dir_all(&claude_root).unwrap();
        fs::create_dir_all(&opencode_root).unwrap();
        fs::write(claude_root.join("session.jsonl"), vec![b'x'; 7]).unwrap();
        fs::write(opencode_root.join("opencode.db"), vec![b'x'; 11]).unwrap();
        fs::write(opencode_root.join("opencode.db-wal"), vec![b'x'; 13]).unwrap();
        fs::write(opencode_root.join("opencode.db-shm"), vec![b'x'; 17]).unwrap();
        let providers = vec![
            claude_provider_for(&claude_root),
            ProviderConfig {
                name: "opencode",
                root: opencode_root,
                extension: "db",
            },
        ];

        let scan = discover_all_files_with_inventory(&providers);
        assert_eq!(scan.files.len(), 2);
        assert_eq!(scan.inventory.source_count, 2);
        assert_eq!(scan.inventory.source_bytes, 18);
        assert_eq!(scan.inventory.wal_bytes, 13);
        assert_eq!(scan.inventory.footprint_bytes, 31);
        assert_eq!(scan.inventory.scan_error_count, 0);
        assert_eq!(scan.inventory.providers.len(), 2);

        let encoded = serde_json::to_string(&scan.inventory.providers).unwrap();
        assert!(!encoded.contains(tmp.path().to_string_lossy().as_ref()));
        assert!(!encoded.contains("session.jsonl"));
        assert!(!encoded.contains("opencode.db"));
    }
    #[test]
    fn shared_pi_omp_roots_are_single_provider_and_watcher_consistent() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        let path = shared.join("session.jsonl");
        fs::write(
            &path,
            b"{\"type\":\"session\",\"version\":3,\"id\":\"native-shared\",\"cwd\":\"/tmp/shared\"}\n",
        )
        .unwrap();
        let alias = temp.path().join("shared-alias");
        std::os::unix::fs::symlink(&shared, &alias).unwrap();
        let physical = path.canonicalize().unwrap();
        let providers = existing_provider_roots(vec![
            ProviderConfig {
                name: "omp",
                root: alias,
                extension: "jsonl",
            },
            ProviderConfig {
                name: "pi",
                root: shared,
                extension: "jsonl",
            },
        ]);

        assert_eq!(
            discover_all_files(&providers),
            Vec::<(PathBuf, &'static str)>::new()
        );
        assert_eq!(provider_for_path(&physical, &providers), None);
        assert_eq!(session_path_for_watcher_event(&physical, &providers), None);
    }

    // === Phase 0 characterization: TODAY's behavior for dynamic-workflow files ===
    // These assert the CURRENT (pre-fix) behavior so Phase 1 can invert them.

    #[test]
    fn workflow_journal_is_not_discovered_as_session() {
        // Phase 1: journal.jsonl is a control ledger, not a transcript. It must
        // never be discovered as a claude session (otherwise it pollutes the
        // timeline with an empty session). The sibling agent transcripts are
        // still discovered (see the test below).
        let providers = vec![claude_provider_for(&workflow_fixture_root())];
        let journal = workflow_fixture_root()
            .join(FIXTURE_SID)
            .join("subagents")
            .join("workflows")
            .join(FIXTURE_RUN)
            .join("journal.jsonl");
        assert!(
            journal.exists(),
            "fixture journal missing: {}",
            journal.display()
        );
        assert_eq!(
            provider_for_path(&journal, &providers),
            None,
            "journal.jsonl must not be treated as a session"
        );
        // The watcher-event mapping must agree with discovery.
        assert_eq!(session_path_for_watcher_event(&journal, &providers), None);
    }

    #[test]
    fn non_workflow_journal_jsonl_is_still_a_session() {
        // A file literally named journal.jsonl that is NOT under
        // subagents/workflows/<run>/ is a normal session and stays discoverable.
        let providers = [claude_provider_for(&workflow_fixture_root())];
        let path = workflow_fixture_root().join("journal.jsonl");
        assert!(is_provider_session_file(&providers[0], &path));
    }

    #[test]
    fn cursor_agent_transcript_jsonl_is_discovered_beside_store_db() {
        let home = PathBuf::from("/tmp/home");
        let providers =
            provider_candidates(&home, Path::new("/tmp/claude"), Path::new("/tmp/config"));
        let transcript = home
            .join(".cursor/projects/workspace/agent-transcripts")
            .join(
                "019c638d-0000-0000-0000-000000000099/019c638d-0000-0000-0000-000000000099.jsonl",
            );
        assert_eq!(provider_for_path(&transcript, &providers), Some("cursor"));
        assert_eq!(
            session_path_for_watcher_event(&transcript, &providers),
            Some((transcript, "cursor"))
        );
    }

    #[test]
    fn workflow_agent_transcript_is_discovered_as_claude_session() {
        // INVARIANT (must stay true across all phases): agent-*.jsonl ARE real
        // subagent transcripts and must always be discovered.
        let providers = vec![claude_provider_for(&workflow_fixture_root())];
        let agent = workflow_fixture_root()
            .join(FIXTURE_SID)
            .join("subagents")
            .join("workflows")
            .join(FIXTURE_RUN)
            .join("agent-a049eaf15e4dbcae3.jsonl");
        assert!(
            agent.exists(),
            "fixture agent file missing: {}",
            agent.display()
        );
        assert_eq!(provider_for_path(&agent, &providers), Some("claude"));
    }

    #[test]
    fn workflow_main_transcript_is_discovered() {
        let providers = vec![claude_provider_for(&workflow_fixture_root())];
        let main = workflow_fixture_root().join(format!("{FIXTURE_SID}.jsonl"));
        assert!(
            main.exists(),
            "fixture main transcript missing: {}",
            main.display()
        );
        assert_eq!(provider_for_path(&main, &providers), Some("claude"));
    }

    #[test]
    fn workflow_non_jsonl_sidecars_are_never_discovered() {
        // INVARIANT: .meta.json / .js / .txt sidecars are never sessions.
        let providers = vec![claude_provider_for(&workflow_fixture_root())];
        let meta = workflow_fixture_root()
            .join(FIXTURE_SID)
            .join("subagents")
            .join("workflows")
            .join(FIXTURE_RUN)
            .join("agent-a049eaf15e4dbcae3.meta.json");
        assert!(meta.exists());
        assert_eq!(provider_for_path(&meta, &providers), None);

        let script = workflow_fixture_root()
            .join(FIXTURE_SID)
            .join("workflows")
            .join("scripts")
            .join(format!("deep-research-{FIXTURE_RUN}.js"));
        assert!(script.exists());
        assert_eq!(provider_for_path(&script, &providers), None);
    }

    #[test]
    fn provider_candidates_use_claude_config_dir_for_claude_root() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let xdg_config_root = PathBuf::from("/tmp/custom-config");

        let providers = provider_candidates(&home, &claude_root, &xdg_config_root);

        assert_eq!(providers[0].name, "claude");
        assert_eq!(providers[0].root, claude_root.join("projects"));
        assert_eq!(providers[1].root, home.join(".codex").join("sessions"));
        assert_eq!(
            providers[2].root,
            home.join(".gemini").join("antigravity-cli").join("brain")
        );
        assert_eq!(
            providers[3].root,
            home.join(".gemini").join("antigravity").join("brain")
        );
        assert_eq!(
            providers[4].root,
            home.join(".local").join("share").join("opencode")
        );
        assert_eq!(
            providers[5].root,
            home.join(".longhouse").join("agent").join("pi-console")
        );
        assert_eq!(
            providers[6].root,
            xdg_config_root.join("cursor").join("chats")
        );
        assert_eq!(providers[7].root, home.join(".cursor").join("chats"));
        assert_eq!(providers[8].root, home.join(".cursor").join("projects"));
        assert_eq!(
            providers[9].root,
            home.join(".longhouse")
                .join("agent")
                .join("cursor-acp-source")
        );
        assert_eq!(providers[10].root, home.join(".gemini").join("tmp"));
        assert_eq!(providers[11].name, "grok");
        assert_eq!(
            providers[11].root,
            home.join(".grok").join("agent-host").join("sessions")
        );
        assert!(providers
            .iter()
            .all(|provider| canonical_provider_name(provider.name) == Some(provider.name)));
        assert_eq!(canonical_provider_name("gemini"), Some("antigravity"));
        assert_eq!(canonical_provider_name("unknown"), None);
    }

    #[test]
    fn omp_candidate_is_profile_aware_and_only_accepts_its_cwd_bucket() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("workspace");
        let xdg_data = home.path().join("xdg-data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(xdg_data.join("omp/sessions")).unwrap();
        std::fs::create_dir_all(xdg_data.join("omp/profiles/work/sessions")).unwrap();
        std::fs::create_dir_all(xdg_data.join("omp/profiles/other/sessions")).unwrap();
        temp_env::with_var("HOME", Some(home.path().to_str().unwrap()), || {
            temp_env::with_var("XDG_DATA_HOME", Some(xdg_data.to_str().unwrap()), || {
                temp_env::with_var("LONGHOUSE_OMP_CONFIG_DIR", Some("/omp/config"), || {
                    temp_env::with_var("PI_CONFIG_DIR", Some("/pi/config"), || {
                        temp_env::with_var("PI_CODING_AGENT_DIR", Some("/pi/agent"), || {
                            temp_env::with_var("PI_PROFILE", Some("pi-profile"), || {
                                temp_env::with_var("OMP_PROFILE", Some("work"), || {
                                    let roots = crate::omp_session::configured_session_roots(&cwd);
                                    assert!(roots
                                        .contains(&xdg_data.join("omp/profiles/work/sessions")));
                                    assert!(roots
                                        .contains(&xdg_data.join("omp/profiles/other/sessions")));
                                    assert!(roots.contains(&std::path::PathBuf::from(
                                        "/omp/config/profiles/work/agent/sessions",
                                    )));
                                    assert!(!roots.iter().any(|root| root.starts_with("/pi")));
                                })
                            })
                        })
                    })
                })
            })
        });
        let root = xdg_data.join("omp/profiles/work/sessions");
        std::fs::create_dir_all(root.join("-tmp-workspace")).unwrap();
        std::fs::create_dir_all(root.join("other").join("nested")).unwrap();
        let valid = root.join("-tmp-workspace").join("session.jsonl");
        let wrong_bucket = root.join("other").join("nested").join("session.jsonl");
        std::fs::write(
            &valid,
            b"{\"type\":\"session\",\"id\":\"native-valid\",\"cwd\":\"/tmp/workspace\"}\n",
        )
        .unwrap();
        std::fs::write(
            &wrong_bucket,
            b"{\"type\":\"session\",\"id\":\"native-wrong\",\"cwd\":\"/tmp/other\"}\n",
        )
        .unwrap();
        assert!(crate::omp_session::is_session_path(&root, &valid));
        assert!(!crate::omp_session::is_session_path(&root, &wrong_bucket));
    }

    #[test]
    fn omp_owned_session_override_is_additive_and_ignores_profile() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        temp_env::with_var("HOME", Some(home.path().to_str().unwrap()), || {
            temp_env::with_var("XDG_DATA_HOME", None::<&str>, || {
                temp_env::with_var("OMP_PROFILE", Some("work"), || {
                    temp_env::with_var("LONGHOUSE_OMP_SESSION_DIR", Some("omp-sessions"), || {
                        let roots = crate::omp_session::configured_session_roots(&cwd);
                        assert!(roots.contains(&cwd.join("omp-sessions")));
                        assert!(!roots.contains(&home.path().join(".local/share/omp/sessions")));
                        assert!(roots.contains(&home.path().join(".omp/agent/sessions")));
                    })
                })
            })
        });
    }

    #[test]
    fn omp_default_profile_uses_upstream_xdg_sessions_layout() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("workspace");
        let xdg_data = home.path().join("xdg-data");
        std::fs::create_dir_all(xdg_data.join("omp")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let roots = temp_env::with_var("HOME", Some(home.path().to_str().unwrap()), || {
            temp_env::with_var("XDG_DATA_HOME", Some(xdg_data.to_str().unwrap()), || {
                temp_env::with_var("OMP_PROFILE", None::<&str>, || {
                    temp_env::with_var("LONGHOUSE_OMP_DATA_DIR", None::<&str>, || {
                        temp_env::with_var("LONGHOUSE_OMP_CONFIG_DIR", None::<&str>, || {
                            crate::omp_session::configured_session_roots(&cwd)
                        })
                    })
                })
            })
        });

        assert!(roots.contains(&xdg_data.join("omp/sessions")));
    }

    #[test]
    fn non_omp_symlink_behavior_remains_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("claude");
        fs::create_dir_all(&root).unwrap();
        let real = root.join("real.jsonl");
        let link = root.join("link.jsonl");
        fs::write(&real, b"{}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let provider = ProviderConfig {
            name: "claude",
            root,
            extension: "jsonl",
        };
        #[cfg(unix)]
        assert_eq!(discover_all_files(&[provider]).len(), 2);
    }
    #[test]
    fn pi_native_source_is_discovered_once_without_managed_claim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pi/agent/sessions");
        let bucket = root.join("--tmp-project--");
        std::fs::create_dir_all(&bucket).unwrap();
        let source =
            bucket.join("2026-09-07T00-00-00-000Z_aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl");
        std::fs::write(
            &source,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\",\"cwd\":\"/tmp/project\"}\n",
                "{\"type\":\"message\",\"id\":\"user-1\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"shadow source\"}]}}\n"
            ),
        )
        .unwrap();
        let provider = ProviderConfig {
            name: "pi",
            root,
            extension: "jsonl",
        };

        assert_eq!(discover_all_files(&[provider]), vec![(source, "pi")]);
    }

    #[test]
    fn omp_native_source_is_discovered_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("xdg/omp/sessions");
        let bucket = root.join("-tmp-workspace");
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(
            bucket.join("session.jsonl"),
            b"{\"type\":\"session\",\"id\":\"opaque\",\"cwd\":\"/tmp/workspace\"}\n",
        )
        .unwrap();
        let provider = ProviderConfig {
            name: "omp",
            root,
            extension: "jsonl",
        };
        assert_eq!(
            discover_all_files(&[provider]),
            vec![(bucket.join("session.jsonl"), "omp")]
        );
    }

    #[test]
    fn omp_shadow_factory_certification_covers_restart_reload_serving_profiles_and_pi_separation() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/golden/omp/native.jsonl");
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        let custom_root = dir.path().join("custom-omp/sessions");
        let xdg_root = dir.path().join("xdg");
        let profile_root = xdg_root.join("omp/profiles/work/sessions");
        let bucket = profile_root.join("-tmp-workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bucket).unwrap();
        let source = bucket.join("session.jsonl");
        std::fs::copy(&fixture, &source).unwrap();
        let provider = ProviderConfig {
            name: "omp",
            root: profile_root.clone(),
            extension: "jsonl",
        };

        let first_discovery = discover_all_files(std::slice::from_ref(&provider));
        assert_eq!(first_discovery, vec![(source.clone(), "omp")]);
        let id = crate::omp_session::read_session_header(&source)
            .unwrap()
            .native_id;
        assert_eq!(
            find_omp_file(std::slice::from_ref(&provider), &id),
            Some(source.clone())
        );
        assert!(find_omp_file(std::slice::from_ref(&provider), "missing").is_none());
        let duplicate_root = dir.path().join("duplicate/sessions");
        std::fs::create_dir_all(duplicate_root.join("-tmp-workspace")).unwrap();
        std::fs::copy(
            &fixture,
            duplicate_root.join("-tmp-workspace/session.jsonl"),
        )
        .unwrap();
        assert!(discover_all_files(&[
            provider.clone(),
            ProviderConfig {
                name: "omp",
                root: duplicate_root,
                extension: "jsonl",
            },
        ])
        .is_empty());

        let roots = temp_env::with_var("HOME", Some(dir.path().to_str().unwrap()), || {
            temp_env::with_var("XDG_DATA_HOME", Some(xdg_root.to_str().unwrap()), || {
                temp_env::with_var(
                    "LONGHOUSE_OMP_SESSION_DIR",
                    Some(custom_root.to_str().unwrap()),
                    || {
                        temp_env::with_var("OMP_PROFILE", Some("work"), || {
                            crate::omp_session::configured_session_roots(&cwd)
                        })
                    },
                )
            })
        });
        assert!(roots.contains(&profile_root));
        assert!(roots.contains(&custom_root));
        assert!(!roots
            .iter()
            .any(|root| root.starts_with(dir.path().join("pi"))));

        let capabilities = crate::storage_v2_wire::StorageV2Capabilities {
            protocol_version: 2,
            cutover: true,
            tenant_id: "tenant-a".to_string(),
            machine_id: "test-machine".to_string(),
            ingest_path: "/api/agents/storage/v2/envelopes".to_string(),
            max_wire_body_bytes: 12 * 1024 * 1024,
            max_raw_record_bytes: 4 * 1024 * 1024,
            max_records: 10_000,
            media_claim_path: "/api/agents/storage/v2/media/claims".to_string(),
            media_upload_path_template: "/api/agents/storage/v2/media/{sha256}".to_string(),
            max_media_bytes: 32 * 1024 * 1024,
            max_media_claims: 512,
            range_kinds: vec!["byte_offset".to_string(), "record_ordinal".to_string()],
            lanes: vec!["live".to_string(), "repair".to_string()],
            lane_header: "X-Longhouse-Storage-Lane".to_string(),
            envelope_content_encodings: Vec::new(),
            envelope_record_encodings: vec!["utf8".to_string(), "base64".to_string()],
            source_resume_path: None,
            host_render: false,
            render_item_facts: false,
        };
        let state_path = dir.path().join("engine/state.sqlite");
        let (first_body, first_prepared) = {
            let mut conn = crate::state::db::open_db(Some(&state_path)).unwrap();
            crate::storage_v2_shipper::prepare_next_envelope_body_for_lane(
                &mut conn,
                &capabilities,
                &source,
                "omp",
                "live",
            )
            .unwrap()
            .expect("OMP source should produce a durable Shadow envelope")
        };
        let served_projection: serde_json::Value = serde_json::from_slice(&first_body).unwrap();
        let served_records = served_projection["render"]["records"]
            .as_array()
            .expect("OMP Shadow envelope should carry served render records");
        let event_ids: BTreeSet<&str> = served_records
            .iter()
            .filter_map(|record| record["event_id"].as_str())
            .collect();
        assert_eq!(
            event_ids.len(),
            served_records.len(),
            "served OMP transcript must converge exactly once"
        );
        assert_eq!(
            served_records
                .iter()
                .filter(|record| record["event_id"] == "omp-assistant-01")
                .count(),
            1
        );

        let (reloaded_body, reloaded_prepared) = {
            let mut conn = crate::state::db::open_db(Some(&state_path)).unwrap();
            crate::storage_v2_shipper::prepare_next_envelope_body_for_lane(
                &mut conn,
                &capabilities,
                &source,
                "omp",
                "live",
            )
            .unwrap()
            .expect("restart must reload the exact pending envelope")
        };
        assert_eq!(reloaded_body, first_body);
        assert_eq!(
            reloaded_prepared.envelope.expected_envelope_id,
            first_prepared.envelope.expected_envelope_id
        );
        assert_eq!(reloaded_prepared.range_start, first_prepared.range_start);
        assert_eq!(reloaded_prepared.range_end, first_prepared.range_end);

        let pi_root = dir.path().join("pi/sessions");
        assert!(crate::omp_session::ensure_session_dir_is_disjoint_from_pi(&cwd, &pi_root).is_ok());
        let overlap = temp_env::with_var(
            "PI_CODING_AGENT_DIR",
            Some(dir.path().join("pi").to_str().unwrap()),
            || crate::omp_session::ensure_session_dir_is_disjoint_from_pi(&cwd, &pi_root),
        );
        assert!(overlap.is_err());
        assert!(crate::omp_session::ensure_session_dir_is_disjoint_from_pi(
            &cwd,
            &pi_root.join("nested")
        )
        .is_ok());
    }

    #[test]
    fn omp_duplicate_native_ids_are_refused_instead_of_merged() {
        let dir = tempfile::tempdir().unwrap();
        let first_root = dir.path().join("first/sessions");
        let second_root = dir.path().join("second/sessions");
        let first_bucket = first_root.join("--workspace--");
        let second_bucket = second_root.join("--workspace--");
        std::fs::create_dir_all(&first_bucket).unwrap();
        std::fs::create_dir_all(&second_bucket).unwrap();
        let record = b"{\"type\":\"session\",\"id\":\"same-native\",\"cwd\":\"/workspace\"}\n";
        std::fs::write(first_bucket.join("first.jsonl"), record).unwrap();
        std::fs::write(second_bucket.join("second.jsonl"), record).unwrap();
        let providers = vec![
            ProviderConfig {
                name: "omp",
                root: first_root,
                extension: "jsonl",
            },
            ProviderConfig {
                name: "omp",
                root: second_root,
                extension: "jsonl",
            },
        ];
        assert!(discover_all_files(&providers).is_empty());
        let first = first_bucket.join("first.jsonl");
        let second = second_bucket.join("second.jsonl");
        let mut index = OmpWatcherIndex::default();
        index.refresh(&providers, 0, std::iter::once(first.as_path()));
        assert!(!index.unique(&first, &providers));
        std::fs::remove_file(&second).unwrap();
        index.refresh(&providers, 0, std::iter::once(first.as_path()));
        assert!(index.unique(&first, &providers));
        let built = index.scanned;
        index.refresh(&providers, 0, std::iter::once(first.as_path()));
        assert_eq!(index.scanned, built);
        std::fs::write(&second, record).unwrap();
        // Simulate the timestamp change even on coarse-grained filesystems.
        for (path, stamp) in &mut index.directories {
            if path == &second_bucket {
                *stamp = UNIX_EPOCH;
            }
        }
        index.refresh(&providers, 0, std::iter::once(first.as_path()));
        assert!(!index.unique(&first, &providers));
        let late = first_bucket.join("late.jsonl");
        std::fs::write(&late, "").unwrap();
        index.refresh(&providers, 0, std::iter::once(late.as_path()));
        std::fs::write(
            &late,
            br#"{"type":"session","id":"late","cwd":"/workspace"}"#,
        )
        .unwrap();
        assert!(route_watcher_event(&late, &providers, &mut index).is_some());
        index.refresh(&providers, 1, std::iter::once(first.as_path()));
        assert!(!index.unique(&first, &providers));
    }

    #[test]
    fn antigravity_provider_ignores_truncated_transcript_mirror() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let transcript = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join("conversation")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let full_transcript = transcript.with_file_name("transcript_full.jsonl");

        assert_eq!(provider_for_path(&transcript, &providers), None);
        assert_eq!(
            provider_for_path(&full_transcript, &providers),
            Some("antigravity")
        );
    }

    #[test]
    fn antigravity_task_logs_wake_parent_without_enrolling_child_source() {
        let home = PathBuf::from("/tmp/home");
        let providers = provider_candidates(
            &home,
            &PathBuf::from("/tmp/custom-claude"),
            &home.join(".config"),
        );
        let parent = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join("conversation-id");
        let task = parent
            .join(".system_generated")
            .join("tasks")
            .join("task-7.log");
        let transcript = parent
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");

        assert_eq!(provider_for_path(&task, &providers), None);
        assert_eq!(
            session_path_for_watcher_event(&task, &providers),
            Some((transcript, "antigravity"))
        );
        assert_eq!(
            session_path_for_watcher_event(
                &parent
                    .join(".system_generated")
                    .join("tasks")
                    .join("task-7.json"),
                &providers,
            ),
            None
        );
    }

    #[test]
    fn antigravity_legacy_logs_json_is_discovered_but_other_tmp_json_is_not() {
        let home = PathBuf::from("/tmp/home");
        let providers = provider_candidates(
            &home,
            Path::new("/tmp/custom-claude"),
            &home.join(".config"),
        );
        let logs = home
            .join(".gemini")
            .join("tmp")
            .join("project-hash")
            .join("logs.json");
        let config = logs.with_file_name("settings.json");

        assert_eq!(provider_for_path(&logs, &providers), Some("antigravity"));
        assert_eq!(provider_for_path(&config, &providers), None);
    }

    #[test]
    fn opencode_provider_only_matches_canonical_database_file() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let db = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("opencode.db");
        let wal = db.with_file_name("opencode.db-wal");

        assert_eq!(provider_for_path(&db, &providers), Some("opencode"));
        assert_eq!(provider_for_path(&wal, &providers), None);
    }

    #[test]
    fn opencode_watcher_maps_durable_files_but_ignores_shared_memory() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let db = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("opencode.db");
        let wal = db.with_file_name("opencode.db-wal");
        let shm = db.with_file_name("opencode.db-shm");

        assert_eq!(
            session_path_for_watcher_event(&db, &providers),
            Some((db.clone(), "opencode"))
        );
        assert_eq!(
            session_path_for_watcher_event(&wal, &providers),
            Some((db.clone(), "opencode"))
        );
        assert_eq!(session_path_for_watcher_event(&shm, &providers), None);
    }

    #[test]
    fn opencode_channel_databases_are_sources_and_their_wal_maps_back() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let root = home.join(".local").join("share").join("opencode");
        let beta = root.join("opencode-beta.db");

        assert_eq!(provider_for_path(&beta, &providers), Some("opencode"));
        assert_eq!(
            session_path_for_watcher_event(&root.join("opencode-beta.db-wal"), &providers),
            Some((beta.clone(), "opencode"))
        );
        assert_eq!(
            session_path_for_watcher_event(&root.join("opencode-beta.db-shm"), &providers),
            None
        );
        assert_eq!(
            provider_for_path(&root.join("opencode-.db"), &providers),
            None
        );
        assert_eq!(provider_for_path(&root.join("other.db"), &providers), None);
    }

    #[test]
    fn an_opencode_root_is_read_one_level_deep() {
        // OPENCODE_DB=/data/opencode.db makes /data the root; a scan must not
        // walk the rest of /data.
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("opencode.db"), b"db").unwrap();
        let nested = root.path().join("projects").join("x");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("opencode.db"), b"db").unwrap();
        let providers = vec![ProviderConfig {
            name: "opencode",
            root: root.path().canonicalize().unwrap(),
            extension: "db",
        }];
        let scan =
            discover_files_in_scope(&providers, &crate::import_scope::ImportScope::all("cli"));
        let found: Vec<_> = scan.files.iter().map(|file| file.path.clone()).collect();
        assert_eq!(found, vec![providers[0].root.join("opencode.db")]);
    }

    #[test]
    fn compressed_codex_rollouts_are_discovered() {
        let home = tempfile::tempdir().unwrap();
        let day = home
            .path()
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("10")
            .join("07");
        fs::create_dir_all(&day).unwrap();
        let compressed = day.join("rollout-2026-10-07T00-20-11-abc.jsonl.zst");
        fs::write(&compressed, b"not empty").unwrap();
        fs::write(day.join("notes.zst"), b"not a rollout").unwrap();
        let providers = existing_provider_roots(provider_candidates(
            home.path(),
            &home.path().join(".claude"),
            &home.path().join(".config"),
        ));

        let found: Vec<PathBuf> =
            discover_files_in_scope(&providers, &crate::import_scope::ImportScope::all("test"))
                .files
                .into_iter()
                .filter(|file| file.provider == "codex")
                .map(|file| file.path)
                .collect();
        assert_eq!(found, vec![compressed.canonicalize().unwrap()]);
    }

    #[test]
    fn cursor_provider_only_matches_the_canonical_store_database() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let db = home
            .join(".cursor")
            .join("chats")
            .join("chat-a")
            .join("store.db");
        let wal = db.with_file_name("store.db-wal");

        assert_eq!(provider_for_path(&db, &providers), Some("cursor"));
        assert_eq!(provider_for_path(&wal, &providers), None);
    }

    #[test]
    fn cursor_watcher_maps_durable_files_but_ignores_shared_memory() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let db = home
            .join(".cursor")
            .join("chats")
            .join("chat-a")
            .join("store.db");
        let wal = db.with_file_name("store.db-wal");
        let shm = db.with_file_name("store.db-shm");

        assert_eq!(
            session_path_for_watcher_event(&db, &providers),
            Some((db.clone(), "cursor"))
        );
        assert_eq!(
            session_path_for_watcher_event(&wal, &providers),
            Some((db.clone(), "cursor"))
        );
        assert_eq!(session_path_for_watcher_event(&shm, &providers), None);
    }

    #[test]
    fn grok_matches_only_each_session_database_and_maps_its_wal() {
        let home = PathBuf::from("/tmp/home");
        let claude_root = PathBuf::from("/tmp/custom-claude");
        let providers = provider_candidates(&home, &claude_root, &home.join(".config"));
        let session = home
            .join(".grok")
            .join("agent-host")
            .join("sessions")
            .join("6ad39846-bb6d-4ec0-9035-cb558de3d6e9");
        let db = session.join("session.sqlite");
        let wal = session.join("session.sqlite-wal");
        let shm = session.join("session.sqlite-shm");

        assert_eq!(provider_for_path(&db, &providers), Some("grok"));
        assert_eq!(
            provider_for_path(&session.join("meta.json"), &providers),
            None
        );
        assert_eq!(
            provider_for_path(&session.join("usage.json"), &providers),
            None
        );
        assert_eq!(
            session_path_for_watcher_event(&db, &providers),
            Some((db.clone(), "grok"))
        );
        assert_eq!(
            session_path_for_watcher_event(&wal, &providers),
            Some((db.clone(), "grok"))
        );
        assert_eq!(session_path_for_watcher_event(&shm, &providers), None);
        // The legacy 1.x CLI's JSONL sessions sit outside the agent host.
        let legacy = home
            .join(".grok")
            .join("sessions")
            .join("%2Ftmp")
            .join("s1")
            .join("updates.jsonl");
        assert_eq!(provider_for_path(&legacy, &providers), None);
        assert!(
            scan_stamp_for_path(&db, "grok").is_none(),
            "no file, no stamp"
        );
    }

    /// One source per provider lane, in the layout the provider writes it.
    /// Returned as `(lane, provider, path)`.
    fn write_lane_sources(
        home: &Path,
        tag: &str,
        created_ms: i64,
    ) -> Vec<(&'static str, &'static str, PathBuf)> {
        let mut written = Vec::new();
        let mut put = |lane: &'static str, provider: &'static str, path: PathBuf, body: String| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            written.push((lane, provider, path));
        };
        let cwd = format!("/work/{tag}");
        let claude_line = format!("{{\"cwd\":\"{cwd}\",\"type\":\"user\"}}\n");
        put(
            "claude",
            "claude",
            home.join(".claude/projects")
                .join(format!("-work-{tag}"))
                .join(format!("{tag}.jsonl")),
            claude_line,
        );
        put(
            "codex",
            "codex",
            home.join(".codex/sessions/2026/09/30")
                .join(format!("rollout-{tag}.jsonl")),
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"{cwd}\"}}}}\n"),
        );
        for (lane, brain) in [
            ("antigravity-cli", ".gemini/antigravity-cli/brain"),
            ("antigravity", ".gemini/antigravity/brain"),
        ] {
            put(
                lane,
                "antigravity",
                home.join(brain)
                    .join(tag)
                    .join(".system_generated/logs/transcript_full.jsonl"),
                "{\"step\":1}\n".to_string(),
            );
        }
        put(
            "gemini",
            "antigravity",
            home.join(".gemini/tmp").join(tag).join("logs.json"),
            "[{\"sessionId\":\"s\",\"message\":\"hi\"}]".to_string(),
        );
        put(
            "pi-console",
            "pi",
            home.join(".longhouse/agent/pi-console")
                .join(format!("{tag}.jsonl")),
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"pi-console-{tag}\",\"cwd\":\"{cwd}\"}}\n"),
        );
        put(
            "pi-native",
            "pi",
            home.join(".pi/agent/sessions/--work--")
                .join(format!("{tag}.jsonl")),
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"pi-native-{tag}\",\"cwd\":\"{cwd}\"}}\n"),
        );
        put(
            "omp",
            "omp",
            home.join(".omp/agent/sessions")
                .join(format!("{tag}.jsonl")),
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"omp-{tag}\",\"cwd\":\"{cwd}\"}}\n"
            ),
        );
        put(
            "cursor-acp",
            "cursor_acp",
            home.join(".longhouse/agent/cursor-acp-source")
                .join(format!("{tag}.jsonl")),
            "{\"role\":\"user\"}\n".to_string(),
        );
        let id = format!(
            "{}-0000-4000-8000-000000000000",
            &uuid::Uuid::new_v4().to_string()[..8]
        );
        let conversation = crate::cursor_store::scope_fixtures::conversation(
            &home.join(".cursor"),
            "ws",
            &id,
            created_ms,
            Some(&cwd),
        );
        written.push(("cursor-store", "cursor", conversation.store));
        written.push(("cursor-projection", "cursor", conversation.projection));
        written
    }

    /// A second account's folder is read once it is turned on, and a session it
    /// holds is known to be that account's either way, so it is never continued
    /// on the default one.
    #[test]
    fn a_second_account_is_read_only_when_turned_on() {
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let claude = |account: &str, id: &str| {
            let project = home.join(account).join("projects/-w");
            fs::create_dir_all(&project).unwrap();
            fs::write(project.join(format!("{id}.jsonl")), "{}\n").unwrap();
        };
        claude(".claude", "aaaa-1");
        claude(".claude", "both-3");
        claude(".claude-work", "bbbb-2");
        claude(".claude-work", "both-3");
        let day = home.join(".codex-work/sessions/2026/12/21");
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("rollout-2026-cccc-4.jsonl"), "{}\n").unwrap();
        let env: Vec<(&str, Option<PathBuf>)> = vec![
            ("HOME", Some(home.clone())),
            ("LONGHOUSE_HOME", Some(home.join(".longhouse"))),
            ("CLAUDE_CONFIG_DIR", None),
            ("CODEX_HOME", None),
        ];
        temp_env::with_vars(env, || {
            let machine = home.join(".longhouse/machine");
            let mut scope = crate::import_scope::ImportScope::all("cli");
            scope.save(&machine).unwrap();
            let roots = || {
                configured_provider_roots()
                    .into_iter()
                    .filter(|root| has_accounts(root.name))
                    .map(|root| root.root)
                    .collect::<Vec<_>>()
            };
            let default = vec![home.join(".claude/projects"), home.join(".codex/sessions")];
            assert_eq!(roots(), default);
            let summary = scope_summary(&get_providers(), scope.clone(), true);
            assert_eq!(summary.total_in_scope, 2);
            assert_eq!(
                summary
                    .other_accounts
                    .iter()
                    .map(|other| (other.account.provider.as_str(), other.sessions))
                    .collect::<Vec<_>>(),
                vec![("claude", 2), ("codex", 1)]
            );
            let holder = |provider: &str, id: &str| {
                second_account_holding(provider, id).map(|account| account.home)
            };
            let check_holders = || {
                assert_eq!(holder("claude", "bbbb-2"), Some(home.join(".claude-work")));
                assert_eq!(holder("codex", "cccc-4"), Some(home.join(".codex-work")));
                for (provider, id) in [
                    ("claude", "aaaa-1"),
                    ("claude", "both-3"),
                    ("claude", "nowhere"),
                    ("claude", "../-w/bbbb-2"),
                    ("pi", "bbbb-2"),
                ] {
                    assert_eq!(holder(provider, id), None, "{provider} {id}");
                }
            };
            check_holders();

            scope.accounts = longhouse_core::accounts::find_other_accounts(&home);
            scope.save(&machine).unwrap();
            let on = get_providers();
            assert_eq!(roots().len(), 4);
            let summary = scope_summary(&on, scope.clone(), true);
            assert!(summary.other_accounts.is_empty());
            assert_eq!(summary.total_in_scope, 5);
            check_holders();

            scope.accounts.clear();
            scope.save(&machine).unwrap();
            let configured = configured_provider_roots();
            let kept: Vec<PathBuf> = on
                .iter()
                .filter(|root| has_accounts(root.name) && root_is_configured(&configured, root))
                .map(|root| root.root.clone())
                .collect();
            assert_eq!(kept, vec![home.join(".claude/projects")]);
        });
    }

    /// The import scope is enforced for every lane the engine ships: at
    /// discovery (first scan, reconciliation, one-shot `ship`) and at the gate a
    /// live watcher event passes. A lane that stops honouring it fails here by
    /// name. OpenCode keeps all its sessions in one database and is gated per
    /// session (`opencode_db::tests::opencode_sessions_are_gated_one_by_one` and
    /// `storage_v2_shipper::tests::the_opencode_walk_ships_only_sessions_inside_the_import_scope`).
    #[test]
    fn every_provider_lane_honours_the_import_scope() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path().canonicalize().unwrap();
        let long_ago = chrono::Utc::now().timestamp_millis() - 30 * 24 * 3600 * 1000;
        let old = write_lane_sources(&home, "old", long_ago);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let since = chrono::Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let after = since.timestamp_millis() + 30_000;
        let new = write_lane_sources(&home, "new", after);

        let mut providers = existing_provider_roots(provider_candidates(
            &home,
            &home.join(".claude"),
            &home.join(".config"),
        ));
        for (name, root) in [
            ("pi", home.join(".pi/agent/sessions")),
            ("omp", home.join(".omp/agent/sessions")),
        ] {
            providers.push(ProviderConfig {
                name,
                root,
                extension: "jsonl",
            });
        }

        // Every source is a real source: with no restriction all of them are found.
        let everything = discover_files_in_scope(&providers, &ImportScope::all("cli"));
        let found: BTreeSet<&Path> = everything.files.iter().map(|f| f.path.as_path()).collect();
        for (lane, _, path) in old.iter().chain(&new) {
            assert!(
                found.contains(path.as_path()),
                "{lane}: {path:?} is not discoverable at all"
            );
        }

        // From now on: discovery lists the new sources and only those.
        let scope = ImportScope::starting(since, "cli");
        let scan = discover_files_in_scope(&providers, &scope);
        let listed: BTreeSet<&Path> = scan.files.iter().map(|f| f.path.as_path()).collect();
        for (lane, _, path) in &old {
            assert!(
                !listed.contains(path.as_path()),
                "{lane}: an old source was discovered: {path:?}"
            );
        }
        for (lane, _, path) in &new {
            assert!(
                listed.contains(path.as_path()),
                "{lane}: a new source was left out: {path:?}"
            );
        }

        // And the gate a live watcher event passes agrees, path by path.
        for (lane, provider, path) in &old {
            let routed = session_path_for_watcher_event(path, &providers)
                .unwrap_or_else(|| panic!("{lane}: no provider routes {path:?}"));
            assert!(
                !source_in_import_scope(&scope, routed.1, &routed.0),
                "{lane} ({provider}): a live event for an old source would ship it"
            );
        }
        for (lane, provider, path) in &new {
            let routed = session_path_for_watcher_event(path, &providers)
                .unwrap_or_else(|| panic!("{lane}: no provider routes {path:?}"));
            assert!(
                source_in_import_scope(&scope, routed.1, &routed.0),
                "{lane} ({provider}): a live event for a new source is dropped"
            );
        }

        // One project brought back: only its old sources, in every lane.
        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/old")],
            ..scope
        };
        let scan = discover_files_in_scope(&providers, &with_project);
        let listed: BTreeSet<&Path> = scan.files.iter().map(|f| f.path.as_path()).collect();
        for (lane, _, path) in &new {
            assert!(
                listed.contains(path.as_path()),
                "{lane}: project opt-in hid a new source"
            );
        }
        // Lanes that record a folder in the source can be opted in by it. Claude
        // and Codex name it in their first records, Pi and OMP in the header,
        // Cursor in the sidecar beside the store; the others record none.
        let by_folder = [
            "claude",
            "codex",
            "pi-console",
            "pi-native",
            "omp",
            "cursor-store",
            "cursor-projection",
        ];
        for (lane, _, path) in &old {
            assert_eq!(
                listed.contains(path.as_path()),
                by_folder.contains(lane),
                "{lane}: project opt-in for {path:?}"
            );
        }
    }

    #[test]
    fn claude_depth8_subagent_discovery_and_meta_sidecar_watcher_mapping() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path().canonicalize().unwrap();
        let claude_root = home.join(".claude").join("projects");
        let nested_dir = claude_root
            .join("proj-a")
            .join("11111111-2222-3333-4444-555555555555")
            .join("subagents")
            .join("workflows")
            .join("wf_run01")
            .join("nested");
        fs::create_dir_all(&nested_dir).unwrap();
        let transcript = nested_dir.join("agent-nested123.jsonl");
        let meta = nested_dir.join("agent-nested123.meta.json");
        fs::write(
            &transcript,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"timestamp\":\"2026-11-14T10:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        )
        .unwrap();
        fs::write(&meta, "{\"agentType\":\"Explore\",\"finished\":false}").unwrap();

        let providers = existing_provider_roots(provider_candidates(
            &home,
            &home.join(".claude"),
            &home.join(".config"),
        ));
        assert_eq!(provider_root_depth("claude"), 8);
        let scan = discover_files_in_scope(&providers, &ImportScope::all("cli"));
        let discovered: BTreeSet<&Path> = scan.files.iter().map(|f| f.path.as_path()).collect();
        assert!(discovered.contains(transcript.as_path()));
        assert!(!discovered.contains(meta.as_path()));

        let routed = session_path_for_watcher_event(&meta, &providers)
            .expect(".meta.json watcher event should map to sibling agent transcript");
        assert_eq!(routed.0, transcript);
        assert_eq!(routed.1, "claude");
    }

    #[test]
    fn codex_discovery_and_watcher_ignore_fork_staging_dir() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path().canonicalize().unwrap();
        let stage_dir = home
            .join(".codex")
            .join("sessions")
            .join(crate::fork_staging::FORK_STAGE_DIR_NAME);
        fs::create_dir_all(&stage_dir).unwrap();
        let staged_rollout = stage_dir
            .join("rollout-1970-01-01T00-00-00-11111111-2222-3333-4444-555555555555.jsonl");
        fs::write(&staged_rollout, "{\"type\":\"session_meta\"}\n").unwrap();

        let real_day = home
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("07");
        fs::create_dir_all(&real_day).unwrap();
        let real_rollout =
            real_day.join("rollout-2026-12-07T01-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl");
        fs::write(&real_rollout, "{\"type\":\"session_meta\"}\n").unwrap();

        let providers = existing_provider_roots(provider_candidates(
            &home,
            &home.join(".claude"),
            &home.join(".config"),
        ));
        let scan = discover_files_in_scope(&providers, &ImportScope::all("cli"));
        let discovered: BTreeSet<&Path> = scan.files.iter().map(|f| f.path.as_path()).collect();
        assert!(discovered.contains(real_rollout.as_path()));
        assert!(!discovered.contains(staged_rollout.as_path()));
        assert!(session_path_for_watcher_event(&staged_rollout, &providers).is_none());
    }
}
