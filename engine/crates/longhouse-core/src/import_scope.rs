//! Which local history the Machine Agent may import.
//!
//! A machine's provider folders can hold years of transcripts, some of them
//! about work that was never meant to leave it. The scope is the one durable
//! answer to "what may this agent send": a time bound plus optional project
//! folders, stored beside the device credentials in
//! `<longhouse home>/machine/import-scope.json`.
//!
//! - `since`: a session is in scope when it *started* at or after this
//!   instant. `None` means no lower bound: all local history. A session's start
//!   is its file's creation time (last modification where the file system keeps
//!   no creation time), or its own first timestamp when that is earlier.
//! - `projects`: folders whose sessions are in scope whatever their age. A
//!   session belongs to a folder when its recorded working directory is that
//!   folder or below it.
//!
//! - `accounts`: folders of further Claude and Codex accounts whose sessions
//!   are imported at all, under the two rules above (see `accounts`).
//!
//! - `selected`: when present, the owner ticked projects (Longhouse.app does
//!   this) and nothing else is in scope, old or new. A project is a repository
//!   root (`project_key`), matched exactly, so ticking a folder never brings in
//!   the projects inside it. A session with no recorded folder, or in a project
//!   first seen later, is held until the owner says so. Only a session launched
//!   through Longhouse is admitted regardless (`discovery::launched_source`).
//!
//! Without `selected`, sessions that start after the scope was chosen are always
//! in scope, so choosing "from now on" never hides new work. The engine enforces the scope
//! at the seams where a source enters shipping (discovery, watcher events, the
//! OpenCode session walk, Claude presence hooks); the `longhouse` facade
//! writes it. Providers that keep a conversation's start and folder in their own
//! metadata (Cursor) are judged by that metadata, not by the age of their files.
//! This module is shared by both binaries and has no dependency on either.
//!
//! An absent file means nobody ever chose. The engine resolves that once at
//! startup (`config::resolve_import_scope`): a machine whose shipper state
//! already holds history keeps shipping all of it, a machine connected to a
//! Runtime Host with no history starts "from now on", and an engine run by hand
//! with no machine state is unrestricted. A process that never ran that
//! resolution (the Claude presence hook) settles the same answer without
//! writing it (`config::import_scope_in`), so an absent file is never read as
//! "everything" on a machine that could be protected.
//!
//! Decisions behind the shape (do not relax them without a reason as strong):
//!
//! - Default: old history is imported only when a person picks it. Installing
//!   chooses nothing; connecting asks (Longhouse.app by project, the installer in
//!   a terminal), and a connect nobody can answer takes "from now on". An
//!   earlier default of "all" was saved by demo installs with no terminal and then
//!   silently honoured by a later connect. The engine alone, with no machine choice recorded
//!   (a bare `longhouse-engine connect`), still starts "from now on".
//! - Fail closed: an unreadable scope file or state database never resolves to
//!   "everything". Guessing "history" would import a stranger's archive;
//!   guessing "none" would strand what a machine already sent. Only an engine
//!   run by hand with no machine state is unrestricted.
//! - Widening backfills; narrowing stops. Narrowing never deletes what was
//!   uploaded, and envelopes already queued still drain.
//! - A session already running at install time is old and does not ship; the
//!   next session does. New sessions always ship.
//! - A release that predates scopes imports all history; `install.sh` warns
//!   before connecting.

#![allow(dead_code)] // The facade and the engine each use a different half.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::accounts::AccountHome;

pub const FILE_NAME: &str = "import-scope.json";
const SCHEMA_VERSION: u8 = 1;
/// A scope with `selected`. An engine that predates it refuses the file instead
/// of ignoring the field and shipping every new session.
const SELECTION_SCHEMA_VERSION: u8 = 2;

/// Bytes read from the front of a transcript to find its working directory.
/// Provider transcripts state `cwd` in their first records; Codex puts a long
/// system prompt in the first line, which fits with room to spare.
const CWD_PEEK_BYTES: usize = 64 * 1024;
const CWD_PEEK_LINES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportScope {
    pub schema_version: u8,
    /// Sessions that started at or after this instant are in scope; `None`
    /// means no lower bound.
    pub since: Option<DateTime<Utc>>,
    /// Folders whose sessions are in scope regardless of age. Canonical paths.
    #[serde(default)]
    pub projects: Vec<PathBuf>,
    /// Second accounts the owner turned on. Canonical folders.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountHome>,
    /// The projects the owner ticked; nothing else is in scope. An empty list is
    /// a machine that is connected but has not chosen yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<Vec<SelectedProject>>,
    pub chosen_at: DateTime<Utc>,
    /// Who chose: `cli`, `prompt`, `default` (the engine's first-run answer) or
    /// `legacy` (a machine that shipped everything before scopes existed).
    pub chosen_via: String,
}

/// One ticked project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedProject {
    /// As `project_key` names it.
    pub path: PathBuf,
    /// Sessions started at or after this instant; `None` includes past ones.
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
}

impl ImportScope {
    /// Only the ticked projects. `since` is also set at the top level, so a
    /// reader that somehow misses `selected` still never imports history.
    pub fn only(selected: Vec<SelectedProject>, now: DateTime<Utc>, via: &str) -> Self {
        Self {
            schema_version: SELECTION_SCHEMA_VERSION,
            selected: Some(selected),
            ..Self::starting(now, via)
        }
    }

    /// All local history, present and future.
    pub fn all(via: &str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            since: None,
            projects: Vec::new(),
            accounts: Vec::new(),
            selected: None,
            chosen_at: Utc::now(),
            chosen_via: via.to_string(),
        }
    }

    /// Only sessions that start from `now` on.
    pub fn starting(now: DateTime<Utc>, via: &str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            since: Some(now),
            projects: Vec::new(),
            accounts: Vec::new(),
            selected: None,
            chosen_at: Utc::now(),
            chosen_via: via.to_string(),
        }
    }

    pub fn is_unrestricted(&self) -> bool {
        self.since.is_none() && self.selected.is_none()
    }

    /// Whether a session in `cwd` that began at `started` is in a ticked
    /// project. `None` when the owner did not choose by project.
    fn selection_admits(
        &self,
        started: Option<DateTime<Utc>>,
        cwd: impl FnOnce() -> Option<String>,
    ) -> Option<bool> {
        let selected = self.selected.as_ref()?;
        Some(
            !selected.is_empty()
                && cwd().is_some_and(|cwd| {
                    let key = project_key(&cwd);
                    selected.iter().any(|project| {
                        project.path == key
                            && match (project.since, started) {
                                (Some(since), Some(started)) => started >= since,
                                _ => true,
                            }
                    })
                }),
        )
    }

    /// Whether activity in this folder may be reported at all.
    pub fn admits_folder(&self, cwd: Option<&str>) -> bool {
        self.selection_admits(None, || cwd.map(str::to_string))
            .unwrap_or(true)
    }

    /// Stable text for change detection and cache keys.
    pub fn signature(&self) -> String {
        let projects = self
            .projects
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let mut signature = format!(
            "{}|{projects}",
            self.since
                .map_or_else(|| "all".to_string(), |t| t.to_rfc3339())
        );
        for account in &self.accounts {
            signature.push('|');
            signature.push_str(&account.home.display().to_string());
        }
        if let Some(selected) = &self.selected {
            signature.push_str("|only");
            for project in selected {
                signature.push_str(&format!(
                    "\u{1f}{}@{}",
                    project.path.display(),
                    project
                        .since
                        .map_or_else(|| "all".to_string(), |t| t.to_rfc3339())
                ));
            }
        }
        signature
    }

    /// One line a person can read back.
    pub fn describe(&self) -> String {
        let base = match self.since {
            None => "all local history".to_string(),
            Some(since) => format!(
                "sessions that start on or after {}",
                since.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z")
            ),
        };
        let list = |paths: Vec<&PathBuf>| {
            paths
                .into_iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut described = match &self.selected {
            Some(selected) if selected.is_empty() => {
                "nothing yet; no projects are chosen".to_string()
            }
            Some(selected) => format!(
                "only these projects: {}",
                list(selected.iter().map(|project| &project.path).collect())
            ),
            None => base,
        };
        if self.selected.is_none() && self.since.is_some() && !self.projects.is_empty() {
            described.push_str(&format!(
                ", plus the full history of: {}",
                list(self.projects.iter().collect())
            ));
        }
        if !self.accounts.is_empty() {
            described.push_str(&format!(
                ", including the accounts in: {}",
                list(self.accounts.iter().map(|account| &account.home).collect())
            ));
        }
        described
    }

    /// Whether a source that started at `started` and ran in the folder `cwd`
    /// is in scope. `started == None` means the source does not exist yet, so
    /// it is new by definition. `cwd` is only asked for when age alone does not
    /// decide, because reading it costs a file read.
    pub fn admits(
        &self,
        started: Option<DateTime<Utc>>,
        cwd: impl FnOnce() -> Option<String>,
    ) -> bool {
        let mut cwd = Some(cwd);
        if let Some(admitted) =
            self.selection_admits(started, || cwd.take().and_then(|read| read()))
        {
            return admitted;
        }
        let Some(since) = self.since else {
            return true;
        };
        match started {
            None => return true,
            Some(started) if started >= since => return true,
            Some(_) => {}
        }
        if self.projects.is_empty() {
            return false;
        }
        cwd.and_then(|read| read())
            .is_some_and(|cwd| self.project_contains(&cwd))
    }

    /// Whether a transcript file is in scope.
    ///
    /// The file system decides first: a file created (or, with no creation time
    /// recorded, modified) before `since` is old. A file that looks new is then
    /// checked against the session's own first timestamp, because the file
    /// system can be wrong in the direction that leaks: a copy made without its
    /// creation time, a file a provider replaced, or a file system that records
    /// no creation time all make an old session look new. A file that does not
    /// exist yet is new.
    pub fn admits_file(&self, path: &Path) -> bool {
        if self.selected.is_some() {
            // Unlike age, a folder nobody has read yet proves nothing: hold it.
            let anchor = session_anchor(path);
            return self
                .selection_admits(file_started_at(path), || file_cwd(&anchor))
                .unwrap_or(false);
        }
        let Some(since) = self.since else {
            return true;
        };
        let anchor = session_anchor(path);
        let Some(file_time) = file_time(&anchor).or_else(|| file_time(path)) else {
            return true;
        };
        if file_time >= since {
            match file_first_record_at(&anchor) {
                Some(first) if first < since => {}
                _ => return true,
            }
        }
        if self.projects.is_empty() {
            return false;
        }
        file_cwd(&anchor).is_some_and(|cwd| self.project_contains(&cwd))
    }

    /// Whether a source whose start and folder live in the provider's own
    /// metadata rather than in its first records is in scope: a SQLite store, or
    /// a projection of one.
    ///
    /// The file system decides "old" first, exactly as in `admits_file`. A file
    /// that looks new is then checked against `recorded_start`, the conversation's
    /// own creation time, because the file system is wrong in the direction that
    /// leaks: a provider can write a conversation's file long after the
    /// conversation began, and a copy or a rewrite gives an old conversation a
    /// fresh file. A source with no recorded start is left to the file system.
    pub fn admits_recorded(
        &self,
        path: &Path,
        recorded_start: impl FnOnce() -> Option<DateTime<Utc>>,
        cwd: impl FnOnce() -> Option<String>,
    ) -> bool {
        if self.selected.is_some() {
            let started = recorded_start().or_else(|| file_time(path));
            return self.selection_admits(started, cwd).unwrap_or(false);
        }
        let Some(since) = self.since else {
            return true;
        };
        let Some(file_time) = file_time(path) else {
            return true;
        };
        let started = if file_time >= since {
            recorded_start().map_or(file_time, |recorded| recorded.min(file_time))
        } else {
            file_time
        };
        self.admits(Some(started), cwd)
    }

    /// Whether the file system alone says this source began before the scope:
    /// the cheap first question, asked before anything is looked up.
    pub fn file_is_older(&self, path: &Path) -> bool {
        if self.selected.is_some() {
            return false; // each ticked project has its own bound
        }
        match (self.since, file_time(path)) {
            (Some(since), Some(file_time)) => file_time < since,
            _ => false,
        }
    }

    fn project_contains(&self, cwd: &str) -> bool {
        let cwd = Path::new(cwd);
        let physical = cwd.canonicalize().ok();
        self.projects.iter().any(|project| {
            cwd.starts_with(project)
                || physical
                    .as_deref()
                    .is_some_and(|physical| physical.starts_with(project))
        })
    }

    pub fn path(machine_dir: &Path) -> PathBuf {
        machine_dir.join(FILE_NAME)
    }

    /// `Ok(None)` when no scope was ever chosen. A file that exists but cannot
    /// be trusted is an error: guessing would either hide or leak history.
    pub fn load(machine_dir: &Path) -> Result<Option<Self>> {
        let path = Self::path(machine_dir);
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let scope: Self = serde_json::from_slice(&raw)
            .with_context(|| format!("{} is not a valid import scope", path.display()))?;
        let expected = match scope.selected {
            Some(_) => SELECTION_SCHEMA_VERSION,
            None => SCHEMA_VERSION,
        };
        if scope.schema_version != expected {
            bail!(
                "{} has schema version {}, this build understands {expected}",
                path.display(),
                scope.schema_version
            );
        }
        Ok(Some(scope))
    }

    /// Replace the stored scope. The rename makes the change all-or-nothing for
    /// a running engine that reads the file at any moment.
    pub fn save(&self, machine_dir: &Path) -> Result<()> {
        let temporary = self.write_temporary(machine_dir)?;
        let target = Self::path(machine_dir);
        std::fs::rename(&temporary, &target).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            anyhow::Error::from(error).context(format!("write {}", target.display()))
        })
    }

    /// Store this scope only if none exists. Returns whether it was stored, so
    /// the engine's first-run default can never overwrite a choice made a
    /// moment earlier by `longhouse machine scope`.
    pub fn save_if_absent(&self, machine_dir: &Path) -> Result<bool> {
        let temporary = self.write_temporary(machine_dir)?;
        let target = Self::path(machine_dir);
        let outcome = std::fs::hard_link(&temporary, &target);
        let _ = std::fs::remove_file(&temporary);
        match outcome {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error).with_context(|| format!("write {}", target.display())),
        }
    }

    fn write_temporary(&self, machine_dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(machine_dir)
            .with_context(|| format!("create {}", machine_dir.display()))?;
        let temporary = machine_dir.join(format!(
            ".{FILE_NAME}.{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        let body = format!("{}\n", serde_json::to_string_pretty(self)?);
        write_private(&temporary, body.as_bytes())
            .with_context(|| format!("write {}", temporary.display()))?;
        Ok(temporary)
    }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Modification stamp of the stored scope, for cheap change detection.
pub fn fingerprint(machine_dir: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(ImportScope::path(machine_dir)).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The engine's first-run answer, written once and never revisited.
///
/// `has_shipped_history` says whether this machine's shipper state already
/// tracks sources. Such a machine was imported in full before scopes existed and
/// keeps that: silently narrowing it would strand history half-shipped. A
/// machine with no history starts from now, so a stranger's old transcripts are
/// never imported until they say so.
pub fn resolve_at_startup(machine_dir: &Path, has_shipped_history: bool) -> Result<ImportScope> {
    if let Some(scope) = ImportScope::load(machine_dir)? {
        return Ok(scope);
    }
    let scope = if has_shipped_history {
        ImportScope::all("legacy")
    } else {
        ImportScope::starting(Utc::now(), "default")
    };
    if scope.save_if_absent(machine_dir)? {
        return Ok(scope);
    }
    ImportScope::load(machine_dir)?
        .context("import scope vanished while resolving the first-run default")
}

/// Parse `--since`: `now`, `all`, a local date, or an RFC 3339 instant.
/// `None` in the result means "all".
pub fn parse_since(value: &str, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    let value = value.trim();
    match value.to_ascii_lowercase().as_str() {
        "now" => return Ok(Some(now)),
        "all" => return Ok(None),
        _ => {}
    }
    if let Ok(instant) = DateTime::parse_from_rfc3339(value) {
        return Ok(Some(instant.with_timezone(&Utc)));
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let midnight = date.and_hms_opt(0, 0, 0).context("invalid date")?;
        let local = Local
            .from_local_datetime(&midnight)
            .earliest()
            .context("that local date does not exist")?;
        return Ok(Some(local.with_timezone(&Utc)));
    }
    bail!("expected `now`, `all`, a date like 2026-09-01, or an RFC 3339 time; got `{value}`")
}

// ---------------------------------------------------------------------------
// Facts about a source file
// ---------------------------------------------------------------------------

/// When the file system says the transcript file began: its creation time, or
/// its last modification where the file system records no creation time.
/// `None` when the file does not exist.
fn file_time(path: &Path) -> Option<DateTime<Utc>> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = meta.created().or_else(|_| meta.modified()).ok()?;
    Some(DateTime::<Utc>::from(stamp))
}

/// When the session behind a transcript file started, as far as the file system
/// and the session's own first timestamp together can tell: the earlier of the
/// two. A Claude subagent transcript belongs to its parent session and takes the
/// parent's, so resuming an old session never makes its subagents look new.
/// `None` when the file does not exist.
pub fn file_started_at(path: &Path) -> Option<DateTime<Utc>> {
    let anchor = session_anchor(path);
    let file = file_time(&anchor).or_else(|| file_time(path))?;
    Some(match file_first_record_at(&anchor) {
        Some(first) if first < file => first,
        _ => file,
    })
}

/// `<projects>/<dir>/<session>/subagents/**/x.jsonl` -> `<projects>/<dir>/<session>.jsonl`.
pub fn session_anchor(path: &Path) -> PathBuf {
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.file_name().is_some_and(|name| name == "subagents") {
            if let Some(session_dir) = dir.parent() {
                let parent = session_dir.with_extension("jsonl");
                if parent.is_file() {
                    return parent;
                }
            }
            break;
        }
        ancestor = dir.parent();
    }
    path.to_path_buf()
}

/// The project a session's folder belongs to: its repository root, with a
/// worktree counted as its main repository, or the folder itself outside git.
///
/// Read from the recorded path upwards. The home folder never claims what is
/// below it, so a dotfiles repository in `~` is not every project. Folders macOS
/// guards with a permission dialog are named without being opened: a surprise
/// "wants to access your Documents" is worse than a subfolder listed on its own.
pub fn project_key(cwd: &str) -> PathBuf {
    type Known = Mutex<HashMap<String, (Instant, PathBuf)>>;
    static KNOWN: LazyLock<Known> = LazyLock::new(Default::default);
    const FRESH: Duration = Duration::from_secs(60);
    if let Ok(known) = KNOWN.lock() {
        if let Some((read_at, key)) = known.get(cwd) {
            if read_at.elapsed() < FRESH {
                return key.clone();
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let key = project_key_below(Path::new(cwd), home.as_deref());
    if let Ok(mut known) = KNOWN.lock() {
        if known.len() >= HEAD_CACHE_MAX_ENTRIES {
            known.clear();
        }
        known.insert(cwd.to_string(), (Instant::now(), key.clone()));
    }
    key
}

/// Whether a project's folder is still there, without raising a macOS
/// permission dialog: a guarded folder counts as there, except on a drive that
/// is not mounted.
pub fn folder_may_exist(path: &Path) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Ok(on_volume) = path.strip_prefix("/Volumes") {
        return on_volume
            .components()
            .next()
            .is_some_and(|volume| Path::new("/Volumes").join(volume).exists());
    }
    guarded_below(path, home.as_deref()) || path.is_dir()
}

fn guarded_below(path: &Path, home: Option<&Path>) -> bool {
    path.starts_with("/Volumes")
        || home.is_some_and(|home| {
            ["Desktop", "Documents", "Downloads", "Library"]
                .iter()
                .any(|name| path.starts_with(home.join(name)))
        })
}

fn project_key_below(cwd: &Path, home: Option<&Path>) -> PathBuf {
    // Drops a trailing slash and `.` parts, so one folder has one name.
    let cwd: PathBuf = cwd.components().collect();
    if guarded_below(&cwd, home) {
        return cwd;
    }
    for dir in cwd.ancestors() {
        if Some(dir) == home || dir.parent().is_none() {
            break;
        }
        let git = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&git) else {
            continue;
        };
        if meta.is_file() {
            let main = std::fs::read_to_string(&git).ok().and_then(|text| {
                let target = text.trim().strip_prefix("gitdir:")?.trim().to_string();
                let (main, _) = target.split_once("/.git/worktrees/")?;
                Some(PathBuf::from(main))
            });
            return main.unwrap_or_else(|| dir.to_path_buf());
        }
        return dir.to_path_buf();
    }
    cwd
}

/// What a transcript's first records say about its session.
#[derive(Clone, Default)]
struct HeadFacts {
    cwd: Option<String>,
    first_record_at: Option<DateTime<Utc>>,
}

/// Cached by path. An entry is final once both facts are known or the whole
/// peek window has been read (a session's folder and start never change); a
/// small file with facts still missing is looked at again once it grows.
type HeadCache = Mutex<HashMap<PathBuf, (u64, HeadFacts)>>;
static HEAD_CACHE: LazyLock<HeadCache> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// One entry per transcript ever scanned; a long-lived daemon on a machine with
/// a very large archive drops the cache rather than let it grow without end.
const HEAD_CACHE_MAX_ENTRIES: usize = 50_000;

fn head_facts(path: &Path) -> HeadFacts {
    let Ok(len) = std::fs::metadata(path).map(|meta| meta.len()) else {
        return HeadFacts::default();
    };
    if let Ok(cache) = HEAD_CACHE.lock() {
        if let Some((seen_len, facts)) = cache.get(path) {
            let complete = facts.cwd.is_some() && facts.first_record_at.is_some();
            if complete || *seen_len == len || *seen_len >= CWD_PEEK_BYTES as u64 {
                return facts.clone();
            }
        }
    }
    let facts = peek_head(path);
    if let Ok(mut cache) = HEAD_CACHE.lock() {
        if cache.len() >= HEAD_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (len, facts.clone()));
    }
    facts
}

/// The working directory a transcript records, read from its first records.
pub fn file_cwd(path: &Path) -> Option<String> {
    head_facts(path).cwd
}

/// The timestamp of a transcript's first timestamped record.
pub fn file_first_record_at(path: &Path) -> Option<DateTime<Utc>> {
    head_facts(path).first_record_at
}

fn peek_head(path: &Path) -> HeadFacts {
    let mut head = Vec::with_capacity(CWD_PEEK_BYTES);
    // A compressed Codex rollout's first records are inside the zstd stream.
    let read = if crate::compressed_source::is_compressed_transcript(path) {
        crate::compressed_source::open_decompressed(path)
            .ok()
            .and_then(|stream| {
                stream
                    .take(CWD_PEEK_BYTES as u64)
                    .read_to_end(&mut head)
                    .ok()
            })
    } else {
        std::fs::File::open(path)
            .ok()
            .and_then(|file| file.take(CWD_PEEK_BYTES as u64).read_to_end(&mut head).ok())
    };
    if read.is_none() {
        return HeadFacts::default();
    }
    // The last line may be cut off by the byte limit; only whole lines count.
    let complete = match head.iter().rposition(|byte| *byte == b'\n') {
        Some(end) => &head[..end],
        None if head.len() < CWD_PEEK_BYTES => &head[..],
        None => return HeadFacts::default(),
    };
    let mut facts = HeadFacts::default();
    for record in complete
        .split(|byte| *byte == b'\n')
        .take(CWD_PEEK_LINES)
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
    {
        if facts.cwd.is_none() {
            facts.cwd = record_cwd(&record);
        }
        if facts.first_record_at.is_none() {
            facts.first_record_at = record_timestamp(&record);
        }
        if facts.cwd.is_some() && facts.first_record_at.is_some() {
            break;
        }
    }
    facts
}

/// Claude and Pi/OMP write `cwd` on the record, Codex inside `payload`.
fn record_cwd(record: &serde_json::Value) -> Option<String> {
    let text = |value: &serde_json::Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_string)
    };
    record
        .get("cwd")
        .and_then(text)
        .or_else(|| record.get("payload")?.get("cwd").and_then(text))
}

/// Claude, Codex and Pi/OMP stamp records with an RFC 3339 `timestamp` (Codex
/// also inside `payload`); a number is epoch milliseconds or seconds.
fn record_timestamp(record: &serde_json::Value) -> Option<DateTime<Utc>> {
    let parse = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => DateTime::parse_from_rfc3339(text.trim())
            .ok()
            .map(|time| time.with_timezone(&Utc)),
        serde_json::Value::Number(number) => number.as_i64().and_then(|number| {
            if number > 100_000_000_000 {
                DateTime::from_timestamp_millis(number)
            } else {
                DateTime::from_timestamp(number, 0)
            }
        }),
        _ => None,
    };
    record
        .get("timestamp")
        .and_then(parse)
        .or_else(|| record.get("payload")?.get("timestamp").and_then(parse))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn scope_since(since: &str, projects: &[&str]) -> ImportScope {
        ImportScope {
            schema_version: SCHEMA_VERSION,
            since: Some(at(since)),
            projects: projects.iter().map(PathBuf::from).collect(),
            accounts: Vec::new(),
            selected: None,
            chosen_at: at("2026-09-30T00:00:00Z"),
            chosen_via: "cli".to_string(),
        }
    }

    #[test]
    fn unrestricted_scope_admits_everything_without_reading_anything() {
        let scope = ImportScope::all("cli");
        assert!(scope.admits(Some(at("2001-01-01T00:00:00Z")), || panic!(
            "cwd not needed"
        )));
        assert!(scope.admits_file(Path::new("/nonexistent/anything.jsonl")));
    }

    #[test]
    fn sessions_started_before_the_bound_are_out_and_after_are_in() {
        let scope = scope_since("2026-09-30T12:00:00Z", &[]);
        assert!(!scope.admits(Some(at("2026-09-30T11:59:59Z")), || None));
        assert!(scope.admits(Some(at("2026-09-30T12:00:00Z")), || None));
        assert!(scope.admits(Some(at("2026-10-01T00:00:00Z")), || None));
    }

    #[test]
    fn a_source_that_does_not_exist_yet_is_new() {
        let scope = scope_since("2026-09-30T12:00:00Z", &[]);
        assert!(scope.admits(None, || None));
    }

    #[test]
    fn age_alone_decides_new_sessions_without_reading_the_folder() {
        let scope = scope_since("2026-09-30T12:00:00Z", &["/work/a"]);
        assert!(scope.admits(Some(at("2026-10-01T00:00:00Z")), || panic!(
            "cwd not needed"
        )));
    }

    #[test]
    fn old_sessions_need_a_listed_project_and_a_recorded_folder() {
        let scope = scope_since("2026-09-30T12:00:00Z", &["/work/a"]);
        let old = Some(at("2026-01-01T00:00:00Z"));
        assert!(scope.admits(old, || Some("/work/a".into())));
        assert!(scope.admits(old, || Some("/work/a/sub/deeper".into())));
        assert!(
            !scope.admits(old, || Some("/work/ab".into())),
            "component match, not prefix"
        );
        assert!(!scope.admits(old, || Some("/work/b".into())));
        assert!(
            !scope.admits(old, || None),
            "no recorded folder is never opted in"
        );
    }

    fn ticked(path: &Path, since: Option<&str>) -> SelectedProject {
        SelectedProject {
            path: path.to_path_buf(),
            since: since.map(at),
        }
    }

    #[test]
    fn an_unticked_project_never_ships_old_or_new() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for repo in ["mine", "client"] {
            fs::create_dir_all(root.join(repo).join(".git")).unwrap();
        }
        let scope = ImportScope::only(
            vec![ticked(&root.join("mine"), None), ticked(&root, None)],
            at("2026-12-22T00:00:00Z"),
            "app",
        );
        let cwd = |name: &str| Some(root.join(name).display().to_string());
        let new = Some(at("2027-01-01T00:00:00Z"));
        let old = Some(at("2025-01-01T00:00:00Z"));
        for started in [None, old, new] {
            assert!(scope.admits(started, || cwd("mine")));
            assert!(scope.admits(started, || cwd("mine/src/deep")));
            assert!(!scope.admits(started, || cwd("client")));
            assert!(!scope.admits(started, || cwd("client/src")));
            assert!(!scope.admits(started, || cwd("cloned-later")));
            assert!(!scope.admits(started, || None), "no folder is held");
        }
        assert!(scope.admits_folder(cwd("mine").as_deref()));
        assert!(!scope.admits_folder(cwd("client").as_deref()));
        assert!(!scope.admits_folder(None));
        assert!(!scope.is_unrestricted());
    }

    #[test]
    fn a_ticked_project_can_leave_its_past_behind() {
        let project = Path::new("/nonexistent/app");
        let scope = ImportScope::only(
            vec![ticked(project, Some("2026-12-22T00:00:00Z"))],
            at("2026-12-22T00:00:00Z"),
            "app",
        );
        let cwd = || Some("/nonexistent/app".to_string());
        assert!(!scope.admits(Some(at("2026-12-01T00:00:00Z")), cwd));
        assert!(scope.admits(Some(at("2026-12-23T00:00:00Z")), cwd));
    }

    #[test]
    fn a_transcript_is_held_until_it_names_a_ticked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        let scope = ImportScope::only(
            vec![ticked(Path::new("/nonexistent/app"), None)],
            at("2026-12-22T00:00:00Z"),
            "app",
        );
        assert!(!scope.admits_file(&file), "not written yet");
        fs::write(&file, "{\"type\":\"summary\"}\n").unwrap();
        assert!(!scope.admits_file(&file), "no folder recorded yet");
        fs::write(
            &file,
            "{\"type\":\"summary\"}\n{\"cwd\":\"/nonexistent/app\",\"timestamp\":\"2025-01-01T00:00:00Z\"}\n",
        )
        .unwrap();
        assert!(scope.admits_file(&file));
        let none = ImportScope::only(Vec::new(), at("2026-12-22T00:00:00Z"), "app");
        assert!(!none.admits_file(&file), "connected but not chosen");
    }

    #[test]
    fn a_project_is_its_repository_and_a_worktree_is_its_main_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let repo = home.join("git/app");
        fs::create_dir_all(repo.join(".git/worktrees/fix")).unwrap();
        fs::create_dir_all(home.join(".git")).unwrap();
        let tree = home.join("trees/fix");
        fs::create_dir_all(&tree).unwrap();
        fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", repo.join(".git/worktrees/fix").display()),
        )
        .unwrap();
        let key = |path: PathBuf| project_key_below(&path, Some(&home));
        assert_eq!(key(repo.join("gone/deleted")), repo);
        assert_eq!(key(tree.join("src")), repo);
        assert_eq!(key(home.join("git/")), home.join("git"));
        assert_eq!(key(home.join("notes")), home.join("notes"));
        assert_eq!(key(home.clone()), home);
        // Guarded folders are named, not opened.
        fs::create_dir_all(home.join("Documents/app/.git")).unwrap();
        assert_eq!(
            key(home.join("Documents/app/src")),
            home.join("Documents/app/src")
        );
    }

    #[test]
    fn a_selection_round_trips_and_older_engines_refuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let scope = ImportScope::only(
            vec![ticked(Path::new("/a"), None)],
            at("2026-12-22T00:00:00Z"),
            "app",
        );
        scope.save(dir.path()).unwrap();
        assert_eq!(ImportScope::load(dir.path()).unwrap(), Some(scope.clone()));
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(ImportScope::path(dir.path())).unwrap()).unwrap();
        assert_eq!(raw["schema_version"], 2);
        assert!(
            raw["since"].is_string(),
            "a reader that misses `selected` imports no history"
        );
        assert_ne!(
            scope.signature(),
            ImportScope::only(vec![], at("2026-12-22T00:00:00Z"), "app").signature()
        );
    }

    #[test]
    fn projects_are_matched_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir_all(real.join("sub")).unwrap();
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let scope = ImportScope {
            projects: vec![real.canonicalize().unwrap()],
            ..scope_since("2026-09-30T12:00:00Z", &[])
        };
        let old = Some(at("2026-01-01T00:00:00Z"));
        assert!(scope.admits(old, || Some(link.join("sub").display().to_string())));
    }

    #[test]
    fn parse_since_accepts_now_all_dates_and_instants() {
        let now = at("2026-09-30T12:00:00Z");
        assert_eq!(parse_since("now", now).unwrap(), Some(now));
        assert_eq!(parse_since(" ALL ", now).unwrap(), None);
        assert_eq!(
            parse_since("2026-10-01T05:00:00+02:00", now).unwrap(),
            Some(at("2026-10-01T03:00:00Z"))
        );
        let date = parse_since("2026-09-01", now).unwrap().unwrap();
        assert!(date >= at("2026-08-31T00:00:00Z") && date <= at("2026-09-02T00:00:00Z"));
        assert!(parse_since("yesterday", now).is_err());
    }

    #[test]
    fn scope_round_trips_and_a_missing_file_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ImportScope::load(dir.path()).unwrap().is_none());
        let scope = scope_since("2026-09-30T12:00:00Z", &["/work/a"]);
        scope.save(dir.path()).unwrap();
        assert_eq!(ImportScope::load(dir.path()).unwrap(), Some(scope));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(ImportScope::path(dir.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "scope is private to the user");
        }
    }

    #[test]
    fn a_corrupt_or_future_scope_file_is_refused_not_guessed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(ImportScope::path(dir.path()), "{not json").unwrap();
        assert!(ImportScope::load(dir.path()).is_err());
        let mut future = ImportScope::all("cli");
        future.schema_version = 99;
        fs::write(
            ImportScope::path(dir.path()),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();
        assert!(ImportScope::load(dir.path()).is_err());
    }

    #[test]
    fn first_run_default_is_from_now_and_history_keeps_everything() {
        let fresh = tempfile::tempdir().unwrap();
        let scope = resolve_at_startup(fresh.path(), false).unwrap();
        assert_eq!(scope.chosen_via, "default");
        assert!(scope.since.is_some());
        assert!(scope.projects.is_empty());
        assert_eq!(ImportScope::load(fresh.path()).unwrap(), Some(scope));

        let existing = tempfile::tempdir().unwrap();
        let scope = resolve_at_startup(existing.path(), true).unwrap();
        assert_eq!(scope.chosen_via, "legacy");
        assert!(scope.is_unrestricted());
    }

    #[test]
    fn the_default_never_overwrites_a_choice_already_made() {
        let dir = tempfile::tempdir().unwrap();
        ImportScope::all("cli").save(dir.path()).unwrap();
        // Even a machine with no history keeps the explicit choice.
        let scope = resolve_at_startup(dir.path(), false).unwrap();
        assert_eq!(scope.chosen_via, "cli");
        assert!(scope.is_unrestricted());
        // And the race itself: a default written after a choice does not land.
        assert!(!ImportScope::starting(Utc::now(), "default")
            .save_if_absent(dir.path())
            .unwrap());
        assert_eq!(
            ImportScope::load(dir.path()).unwrap().unwrap().chosen_via,
            "cli"
        );
    }

    #[test]
    fn cwd_is_read_from_claude_pi_and_codex_records() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude.jsonl");
        fs::write(
            &claude,
            "{\"type\":\"file-history-snapshot\"}\n{\"cwd\":\"/work/a\",\"type\":\"user\"}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&claude).as_deref(), Some("/work/a"));

        let codex = dir.path().join("codex.jsonl");
        fs::write(
            &codex,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"x\",\"cwd\":\"/work/b\"}}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&codex).as_deref(), Some("/work/b"));

        let none = dir.path().join("none.jsonl");
        fs::write(&none, "{\"type\":\"user\"}\nnot json\n").unwrap();
        assert_eq!(file_cwd(&none), None);
    }

    #[test]
    fn a_file_with_no_records_yet_is_read_again_once_it_grows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.jsonl");
        fs::write(&path, "{\"type\":\"summary\"}\n").unwrap();
        assert_eq!(file_cwd(&path), None);
        fs::write(&path, "{\"type\":\"summary\"}\n{\"cwd\":\"/work/late\"}\n").unwrap();
        assert_eq!(file_cwd(&path).as_deref(), Some("/work/late"));
    }

    #[test]
    fn a_line_cut_off_by_the_peek_limit_is_not_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.jsonl");
        let padding = "x".repeat(CWD_PEEK_BYTES + 10);
        fs::write(
            &path,
            format!("{{\"pad\":\"{padding}\",\"cwd\":\"/work/hidden\"}}\n"),
        )
        .unwrap();
        assert_eq!(file_cwd(&path), None);
    }

    #[test]
    fn file_scope_follows_creation_order_and_project_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        fs::write(&old, "{\"cwd\":\"/work/a\"}\n").unwrap();
        let other = dir.path().join("other.jsonl");
        fs::write(&other, "{\"cwd\":\"/work/z\"}\n").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let since = Utc::now();
        std::thread::sleep(Duration::from_millis(60));
        let new = dir.path().join("new.jsonl");
        fs::write(&new, "{\"cwd\":\"/work/z\"}\n").unwrap();

        let scope = ImportScope::starting(since, "cli");
        assert!(!scope.admits_file(&old));
        assert!(!scope.admits_file(&other));
        assert!(scope.admits_file(&new));
        assert!(scope.admits_file(&dir.path().join("not-created-yet.jsonl")));

        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..scope.clone()
        };
        assert!(
            with_project.admits_file(&old),
            "old but in an opted-in project"
        );
        assert!(!with_project.admits_file(&other));
        assert!(with_project.admits_file(&new));
    }

    /// The file system can be wrong in the direction that leaks: a copy made
    /// without its creation time, a file a provider replaced, or a file system
    /// with no creation time all make an old session look new. The session's own
    /// first timestamp corrects it.
    #[test]
    fn a_file_that_looks_new_but_records_an_older_start_is_old() {
        let dir = tempfile::tempdir().unwrap();
        let since = Utc::now();
        std::thread::sleep(Duration::from_millis(60));
        // All three files were created after `since`.
        let copied_old = dir.path().join("copied.jsonl");
        fs::write(
            &copied_old,
            "{\"type\":\"summary\"}\n{\"timestamp\":\"2026-01-10T10:00:00.000Z\",\"cwd\":\"/work/a\"}\n",
        )
        .unwrap();
        let codex_old = dir.path().join("codex.jsonl");
        fs::write(
            &codex_old,
            "{\"type\":\"session_meta\",\"payload\":{\"timestamp\":\"2026-01-10T10:00:00Z\",\"cwd\":\"/work/b\"}}\n",
        )
        .unwrap();
        let numeric_old = dir.path().join("numeric.jsonl");
        fs::write(
            &numeric_old,
            "{\"timestamp\":1768039200000,\"cwd\":\"/work/c\"}\n",
        )
        .unwrap();
        let genuinely_new = dir.path().join("new.jsonl");
        fs::write(
            &genuinely_new,
            format!(
                "{{\"timestamp\":\"{}\",\"cwd\":\"/work/a\"}}\n",
                (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339()
            ),
        )
        .unwrap();
        let no_timestamp = dir.path().join("plain.jsonl");
        fs::write(&no_timestamp, "{\"cwd\":\"/work/a\"}\n").unwrap();

        let scope = ImportScope::starting(since, "cli");
        assert!(!scope.admits_file(&copied_old));
        assert!(!scope.admits_file(&codex_old));
        assert!(!scope.admits_file(&numeric_old));
        assert!(scope.admits_file(&genuinely_new));
        assert!(
            scope.admits_file(&no_timestamp),
            "no timestamp: the file system decides"
        );

        // The corrected start is the earlier of the two, and a project opt-in
        // still brings an old session back whatever its file says.
        assert_eq!(
            file_started_at(&copied_old),
            Some(at("2026-01-10T10:00:00Z"))
        );
        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..scope
        };
        assert!(with_project.admits_file(&copied_old));
        assert!(!with_project.admits_file(&codex_old));
    }

    #[test]
    fn the_head_cache_is_bounded_and_final_once_the_window_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.jsonl");
        // No cwd or timestamp anywhere in the first window.
        let filler = format!("{{\"note\":\"{}\"}}\n", "x".repeat(1000));
        fs::write(&big, filler.repeat(80)).unwrap();
        assert_eq!(file_cwd(&big), None);
        // Later lines never change the answer: the head of a full window is final.
        let mut appended = fs::OpenOptions::new().append(true).open(&big).unwrap();
        std::io::Write::write_all(&mut appended, b"{\"cwd\":\"/work/late\"}\n").unwrap();
        assert_eq!(file_cwd(&big), None);
    }

    #[test]
    fn subagent_transcripts_take_their_parent_sessions_start() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work-a");
        let session = "11111111-2222-3333-4444-555555555555";
        fs::create_dir_all(project.join(session).join("subagents")).unwrap();
        let parent = project.join(format!("{session}.jsonl"));
        fs::write(&parent, "{\"cwd\":\"/work/a\"}\n").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let since = Utc::now();
        std::thread::sleep(Duration::from_millis(60));
        // The subagent file is created after `since`, as when an old session resumes.
        let child = project
            .join(session)
            .join("subagents")
            .join("agent-1.jsonl");
        fs::write(&child, "{\"cwd\":\"/work/a\"}\n").unwrap();

        let scope = ImportScope::starting(since, "cli");
        assert!(!scope.admits_file(&parent));
        assert!(
            !scope.admits_file(&child),
            "an old session's subagent is old"
        );
    }

    /// A source whose start lives in the provider's own metadata: the file
    /// system says "old" on its own, and a file that looks new is checked against
    /// the recorded start before it is believed.
    #[test]
    fn a_source_is_dated_by_its_recorded_start_when_the_file_looks_newer() {
        let dir = tempfile::tempdir().unwrap();
        let old_file = dir.path().join("old.db");
        fs::write(&old_file, "x").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let since = Utc::now();
        std::thread::sleep(Duration::from_millis(60));
        let new_file = dir.path().join("new.db");
        fs::write(&new_file, "x").unwrap();
        let scope = ImportScope::starting(since, "cli");
        let long_ago = Some(at("2020-01-01T00:00:00Z"));
        let later = Some(since + chrono::Duration::seconds(30));

        // The file system alone settles an old file: nothing else is read.
        assert!(scope.file_is_older(&old_file));
        assert!(!scope.file_is_older(&new_file));
        assert!(!scope.file_is_older(&dir.path().join("not-yet.db")));
        assert!(!ImportScope::all("cli").file_is_older(&old_file));
        assert!(!scope.admits_recorded(
            &old_file,
            || panic!("the recorded start is not needed"),
            || None
        ));
        // A new-looking file that records an older start is old.
        assert!(!scope.admits_recorded(&new_file, || long_ago, || None));
        assert!(scope.admits_recorded(&new_file, || later, || panic!("age decides")));
        // A recorded start later than the file never makes a source look newer.
        assert!(!scope.admits_recorded(&old_file, || later, || None));
        // No recorded start: the file system decides, as for any other source.
        assert!(scope.admits_recorded(&new_file, || None, || None));
        assert!(scope.admits_recorded(&dir.path().join("not-yet.db"), || long_ago, || None));
        // Project opt-in brings an old conversation back by its recorded folder.
        let with_project = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..scope.clone()
        };
        assert!(with_project.admits_recorded(&new_file, || long_ago, || Some("/work/a".into())));
        assert!(!with_project.admits_recorded(&new_file, || long_ago, || Some("/work/b".into())));
        assert!(!with_project.admits_recorded(&new_file, || long_ago, || None));
        // Unrestricted: everything, reading nothing.
        assert!(ImportScope::all("cli").admits_recorded(
            &old_file,
            || panic!("not needed"),
            || panic!("not needed")
        ));
    }

    #[test]
    fn signature_changes_with_every_dimension() {
        let base = scope_since("2026-09-30T12:00:00Z", &[]);
        let later = scope_since("2026-10-01T12:00:00Z", &[]);
        let with_project = scope_since("2026-09-30T12:00:00Z", &["/work/a"]);
        let all = ImportScope::all("cli");
        let signatures = [
            base.signature(),
            later.signature(),
            with_project.signature(),
            all.signature(),
        ];
        for (index, left) in signatures.iter().enumerate() {
            for right in &signatures[index + 1..] {
                assert_ne!(left, right);
            }
        }
    }

    #[test]
    fn is_unrestricted_and_describe_cover_all_scope_combinations() {
        let all = ImportScope::all("cli");
        assert!(all.is_unrestricted());
        assert_eq!(all.describe(), "all local history");

        // Projects listed alongside an unrestricted scope do not change the description.
        let all_with_projects = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..all
        };
        assert!(all_with_projects.is_unrestricted());
        assert_eq!(all_with_projects.describe(), "all local history");

        let bounded = scope_since("2026-09-30T12:00:00Z", &[]);
        assert!(!bounded.is_unrestricted());
        let bounded_desc = bounded.describe();
        assert!(bounded_desc.starts_with("sessions that start on or after "));
        assert!(!bounded_desc.contains("plus the full history"));

        let bounded_with_projects = scope_since("2026-09-30T12:00:00Z", &["/work/a", "/work/b"]);
        assert!(!bounded_with_projects.is_unrestricted());
        let projects_desc = bounded_with_projects.describe();
        assert!(projects_desc.starts_with("sessions that start on or after "));
        assert!(projects_desc.ends_with(", plus the full history of: /work/a, /work/b"));
    }

    #[test]
    fn exact_since_boundary_is_admitted_and_not_older() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundary.jsonl");
        let exact_record = at("2026-09-30T12:00:00Z");
        fs::write(
            &path,
            format!("{{\"timestamp\":\"{}\"}}\n", exact_record.to_rfc3339()),
        )
        .unwrap();

        // First record timestamp == since: must be admitted (not strictly older).
        let scope_at_record = ImportScope::starting(exact_record, "cli");
        assert!(scope_at_record.admits_file(&path));

        // File creation/mtime == since: file_is_older must be false.
        let exact_file = file_time(&path).unwrap();
        let scope_at_file = ImportScope::starting(exact_file, "cli");
        assert!(!scope_at_file.file_is_older(&path));
    }

    #[test]
    fn load_errors_on_non_not_found_io_failure_and_fingerprint_tracks_changes() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fingerprint(dir.path()), None);

        // Creating a directory at the scope file path triggers EISDIR (not NotFound).
        fs::create_dir(ImportScope::path(dir.path())).unwrap();
        assert!(ImportScope::load(dir.path()).is_err());
        fs::remove_dir(ImportScope::path(dir.path())).unwrap();

        let first = ImportScope::all("cli");
        first.save(dir.path()).unwrap();
        let fp1 = fingerprint(dir.path()).expect("fingerprint exists after save");
        assert!(fp1.1 > 0);

        let second = scope_since("2026-09-30T12:00:00Z", &["/work/a", "/work/b"]);
        second.save(dir.path()).unwrap();
        let fp2 = fingerprint(dir.path()).expect("fingerprint exists after update");
        assert_ne!(fp1.1, fp2.1);
    }

    #[test]
    fn file_started_at_keeps_file_time_when_first_record_is_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future-record.jsonl");
        let future = Utc::now() + chrono::Duration::hours(1);
        fs::write(
            &path,
            format!("{{\"timestamp\":\"{}\"}}\n", future.to_rfc3339()),
        )
        .unwrap();
        let expected_file_time = file_time(&path).unwrap();
        assert_eq!(file_started_at(&path), Some(expected_file_time));
    }

    #[test]
    fn peek_head_handles_long_lines_split_facts_and_exact_window_limit() {
        let dir = tempfile::tempdir().unwrap();

        // A ~4 KiB first line (e.g. Codex system prompt) is well above `64 + 1024`
        // and inside `64 * 1024`, so it must still be parsed.
        let codex_long = dir.path().join("codex-long.jsonl");
        let prompt = "p".repeat(4096);
        fs::write(
            &codex_long,
            format!("{{\"prompt\":\"{prompt}\",\"cwd\":\"/work/codex-long\"}}\n"),
        )
        .unwrap();
        assert_eq!(file_cwd(&codex_long).as_deref(), Some("/work/codex-long"));

        // Split facts across lines: line 1 has only cwd, line 2 has timestamp.
        let split = dir.path().join("split.jsonl");
        fs::write(
            &split,
            "{\"cwd\":\"/work/split\"}\n{\"timestamp\":\"2026-01-05T00:00:00Z\"}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&split).as_deref(), Some("/work/split"));
        assert_eq!(
            file_first_record_at(&split),
            Some(at("2026-01-05T00:00:00Z"))
        );

        // Single line without a trailing newline shorter than CWD_PEEK_BYTES is parsed.
        let no_nl = dir.path().join("no-nl.jsonl");
        fs::write(
            &no_nl,
            "{\"cwd\":\"/work/no-nl\",\"timestamp\":\"2026-01-06T00:00:00Z\"}",
        )
        .unwrap();
        assert_eq!(file_cwd(&no_nl).as_deref(), Some("/work/no-nl"));

        // Single line without a trailing newline at EXACTLY CWD_PEEK_BYTES may be
        // truncated at the window edge and must not be parsed.
        let exact_limit = dir.path().join("exact-limit.jsonl");
        let prefix = "{\"cwd\":\"/work/exact\",\"pad\":\"";
        let suffix = "\"}";
        let pad_len = CWD_PEEK_BYTES - prefix.len() - suffix.len();
        let body = format!("{prefix}{}{suffix}", "x".repeat(pad_len));
        assert_eq!(body.len(), CWD_PEEK_BYTES);
        fs::write(&exact_limit, body).unwrap();
        assert_eq!(file_cwd(&exact_limit), None);
    }

    #[test]
    fn head_cache_re_reads_partial_entries_and_retains_final_ones() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Partial facts (timestamp only): must re-read once the file grows with cwd.
        let partial = dir.path().join("partial.jsonl");
        fs::write(&partial, "{\"timestamp\":\"2026-01-01T00:00:00Z\"}\n").unwrap();
        assert_eq!(
            file_first_record_at(&partial),
            Some(at("2026-01-01T00:00:00Z"))
        );
        assert_eq!(file_cwd(&partial), None);
        fs::write(
            &partial,
            "{\"timestamp\":\"2026-01-01T00:00:00Z\"}\n{\"cwd\":\"/work/partial\"}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&partial).as_deref(), Some("/work/partial"));

        // 2. Complete facts (both cwd and timestamp): cached even if the file length
        //    later changes or another file is read in between.
        let complete = dir.path().join("complete.jsonl");
        fs::write(
            &complete,
            "{\"cwd\":\"/work/original\",\"timestamp\":\"2026-01-02T00:00:00Z\"}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&complete).as_deref(), Some("/work/original"));
        let other = dir.path().join("other.jsonl");
        fs::write(&other, "{\"cwd\":\"/work/other\"}\n").unwrap();
        assert_eq!(file_cwd(&other).as_deref(), Some("/work/other"));
        // Overwrite with different length and different cwd; complete cache entry stays final.
        fs::write(
            &complete,
            "{\"cwd\":\"/work/changed-after-complete\",\"timestamp\":\"2026-01-03T00:00:00Z\"}\n",
        )
        .unwrap();
        assert_eq!(file_cwd(&complete).as_deref(), Some("/work/original"));

        // 3. Full peek window (>= CWD_PEEK_BYTES) with missing facts stays final even
        //    if the file length later changes.
        let full_window = dir.path().join("full-window.jsonl");
        let filler = format!("{{\"note\":\"{}\"}}\n", "x".repeat(1000));
        fs::write(&full_window, filler.repeat(80)).unwrap();
        assert_eq!(file_cwd(&full_window), None);
        fs::write(
            &full_window,
            format!("{{\"cwd\":\"/work/rewritten\"}}\n{}", filler.repeat(85)),
        )
        .unwrap();
        assert_eq!(file_cwd(&full_window), None);
    }

    #[test]
    fn record_timestamp_distinguishes_epoch_seconds_and_millis_at_boundary() {
        // Epoch seconds (<= 100_000_000_000).
        let sec = serde_json::json!({"timestamp": 1_768_039_200_i64});
        assert_eq!(
            record_timestamp(&sec),
            DateTime::from_timestamp(1_768_039_200, 0)
        );
        // Exact threshold 100_000_000_000 is still treated as seconds (`>` not `>=`).
        let boundary = serde_json::json!({"timestamp": 100_000_000_000_i64});
        assert_eq!(
            record_timestamp(&boundary),
            DateTime::from_timestamp(100_000_000_000, 0)
        );
        // Just above threshold is treated as milliseconds.
        let millis = serde_json::json!({"timestamp": 100_000_000_001_i64});
        assert_eq!(
            record_timestamp(&millis),
            DateTime::from_timestamp_millis(100_000_000_001)
        );
    }
}
