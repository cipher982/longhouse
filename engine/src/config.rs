//! Shipper configuration.
//!
//! Reads canonical machine state from `~/.longhouse/machine/state.json` and the
//! device token from `~/.longhouse/machine/device-token`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// Shipper configuration (mirrors Python `ShipperConfig`).
#[derive(Debug, Clone)]
pub struct ShipperConfig {
    pub api_url: String,
    pub api_token: Option<String>,
    pub db_path: Option<PathBuf>,
    pub workers: usize,
    pub max_batch_bytes: u64,
    pub timeout_seconds: u64,
    /// Human-readable machine label (set when the machine connects with `longhouse auth`).
    /// Stored in `~/.longhouse/machine/state.json`. Defaults to hostname.
    pub machine_name: String,
}

#[derive(Debug, Default, Deserialize)]
struct MachineStateFile {
    runtime_url: Option<String>,
    machine_name: Option<String>,
}

/// Logical CPUs available to this process (honours cgroup quotas on Linux).
pub fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

impl Default for ShipperConfig {
    fn default() -> Self {
        Self {
            api_url: "http://localhost:8080".to_string(),
            api_token: None,
            db_path: None,
            workers: cpu_count(),
            max_batch_bytes: 50 * 1024 * 1024, // 50 MB
            timeout_seconds: 60,
            machine_name: default_machine_name(),
        }
    }
}

impl ShipperConfig {
    /// Load config from standard file locations.
    pub fn from_env() -> Result<Self> {
        let machine_dir = get_machine_dir()?;
        let mut config = Self::default();

        let state_path = machine_dir.join("state.json");
        if state_path.exists() {
            let state = load_machine_state(&state_path)?;
            if let Some(name) = normalized_state_field(state.machine_name) {
                config.machine_name = name;
            }
            if let Some(url) = normalized_state_field(state.runtime_url) {
                config.api_url = url;
            }
        }

        // Read token from file
        let token_path = machine_dir.join("device-token");
        if token_path.exists() {
            let token = std::fs::read_to_string(&token_path)
                .with_context(|| format!("reading {}", token_path.display()))?
                .trim()
                .to_string();
            if !token.is_empty() {
                config.api_token = Some(token);
            }
        }

        Ok(config)
    }

    /// Apply the plaintext-http rule to this config's Runtime Host address:
    /// `https://`, loopback and Tailscale pass, a LAN address needs the opt-in
    /// (environment, or the one `longhouse auth` stored for that same address),
    /// anything else is an error. An opted-in LAN address prints the warning.
    /// Whether Tailscale is up for a Tailscale address is not judged here: it
    /// can change while the engine runs, so the shipper and the control
    /// channel check it before each request and connect.
    pub fn enforce_transport(&self) -> Result<()> {
        let allow = crate::plaintext_http::opt_in_enabled(&get_machine_dir()?, &self.api_url);
        crate::plaintext_http::enforce(&self.api_url, allow)?;
        Ok(())
    }

    /// Override fields from CLI args (only override if non-default).
    pub fn with_overrides(
        mut self,
        url: Option<&str>,
        token: Option<&str>,
        db_path: Option<&Path>,
        workers: Option<usize>,
        machine_name: Option<&str>,
        max_batch_bytes: Option<u64>,
    ) -> Self {
        if let Some(u) = url {
            self.api_url = u.to_string();
        }
        if let Some(t) = token {
            self.api_token = Some(t.to_string());
        }
        if let Some(p) = db_path {
            self.db_path = Some(p.to_path_buf());
        }
        if let Some(w) = workers {
            if w > 0 {
                self.workers = w;
            }
        }
        if let Some(m) = machine_name {
            if !m.is_empty() {
                self.machine_name = m.to_string();
            }
        }
        if let Some(bytes) = max_batch_bytes {
            if bytes > 0 {
                self.max_batch_bytes = bytes;
            }
        }
        self
    }
}

/// Default machine name: read from hostname command.
fn default_machine_name() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Build a ShipperConfig as if CLAUDE_CONFIG_DIR points to a temp dir.
    fn config_from_dir(dir: &std::path::Path) -> ShipperConfig {
        let mut config = ShipperConfig::default();
        let machine_dir = dir.join("machine");
        let state_path = machine_dir.join("state.json");

        if state_path.exists() {
            let state = load_machine_state(&state_path).unwrap();
            if let Some(name) = normalized_state_field(state.machine_name) {
                config.machine_name = name;
            }
            if let Some(url) = normalized_state_field(state.runtime_url) {
                config.api_url = url;
            }
        }
        config
    }

    #[cfg(unix)]
    #[test]
    fn a_private_dir_is_created_owner_only_and_an_unsafe_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        let fresh = temp.path().join("fresh");
        ensure_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        ensure_private_dir(&fresh).unwrap();

        // This user's own, readable by others: narrowed, not refused.
        let readable = temp.path().join("readable");
        std::fs::create_dir(&readable).unwrap();
        std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&readable).unwrap();
        assert_eq!(mode(&readable), 0o700);

        // Writable by others: someone else may already have put things in it.
        for unsafe_mode in [0o777, 0o1777, 0o770] {
            let open = temp.path().join(format!("open-{unsafe_mode:o}"));
            std::fs::create_dir(&open).unwrap();
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(unsafe_mode)).unwrap();
            let error = ensure_private_dir(&open).unwrap_err().to_string();
            assert!(error.contains("writable by other users"), "{error}");
            assert_eq!(
                std::fs::symlink_metadata(&open)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                unsafe_mode,
                "a refused directory is left alone"
            );
        }

        // A symlink, even to this user's own private directory, is refused.
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&fresh, &link).unwrap();
        assert!(ensure_private_dir(&link)
            .unwrap_err()
            .to_string()
            .contains("not a directory"));
        let file = temp.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(ensure_private_dir(&file).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_private_socket_is_owner_only_and_so_is_its_directory() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let existing = temp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o775)).unwrap();
        for path in [
            existing.join("bridge.sock"),
            temp.path().join("new/agent/transcript-wake.sock"),
        ] {
            // A stale socket file from an earlier process is replaced.
            if path.parent().unwrap().exists() {
                fs::write(&path, "").unwrap();
            }
            let listener = bind_private_socket(&path).unwrap();
            assert_eq!(mode(&path), 0o600, "{}", path.display());
            assert_eq!(mode(path.parent().unwrap()), 0o700, "{}", path.display());
            let client = tokio::net::UnixStream::connect(&path).await;
            assert!(client.is_ok(), "the owner can still connect");
            drop(listener);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_owned_by_another_user_is_refused() {
        let problem = existing_private_dir_problem(true, 1001, 0o40700, 1000).unwrap();
        assert!(problem.contains("another user"), "{problem}");
        assert_eq!(
            existing_private_dir_problem(true, 1000, 0o40700, 1000),
            None
        );
        assert_eq!(
            existing_private_dir_problem(true, 1000, 0o40755, 1000),
            None
        );
        assert!(existing_private_dir_problem(true, 1000, 0o40775, 1000).is_some());
        assert!(existing_private_dir_problem(false, 1000, 0o100600, 1000).is_some());
    }

    #[test]
    fn enforce_transport_honours_the_stored_lan_opt_in_only_for_its_own_address() {
        let _guard = crate::console_adapter::agent_state_guard();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("machine")).unwrap();
        fs::write(
            dir.path().join("machine").join("state.json"),
            r#"{"runtime_url":"http://192.168.1.20:8080","allow_insecure_http":true}"#,
        )
        .unwrap();
        let home = dir.path().display().to_string();
        temp_env::with_vars(
            [
                ("LONGHOUSE_HOME", Some(home.as_str())),
                ("CLAUDE_CONFIG_DIR", None),
                ("LONGHOUSE_ALLOW_INSECURE_HTTP", None),
            ],
            || {
                let at = |url: &str| {
                    ShipperConfig::default().with_overrides(Some(url), None, None, None, None, None)
                };
                assert!(at("http://192.168.1.20:8080").enforce_transport().is_ok());
                assert!(at("http://100.64.0.1:8080").enforce_transport().is_ok());
                let other = at("http://192.168.1.99:8080")
                    .enforce_transport()
                    .unwrap_err()
                    .to_string();
                assert!(other.contains("--allow-insecure-http"), "{other}");
            },
        );
    }

    #[test]
    fn adopt_command_quotes_the_token_path_for_the_shell() {
        let _guard = crate::console_adapter::agent_state_guard();
        let command = temp_env::with_vars(
            [
                ("LONGHOUSE_HOME", Some("/tmp/it's here/.longhouse")),
                ("CLAUDE_CONFIG_DIR", None),
            ],
            adopt_device_identity_command,
        );
        assert!(
            command.starts_with(
                "LONGHOUSE_DEVICE_TOKEN=\"$(cat '/tmp/it'\\''s here/.longhouse/machine/device-token')\" longhouse auth"
            ),
            "{command}"
        );
    }

    #[test]
    fn test_machine_name_loaded_from_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("machine")).unwrap();
        fs::write(
            dir.path().join("machine").join("state.json"),
            r#"{"machine_name":"work-macbook"}"#,
        )
        .unwrap();

        let config = config_from_dir(dir.path());
        assert_eq!(config.machine_name, "work-macbook");
    }

    #[test]
    fn test_machine_name_falls_back_to_hostname_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_from_dir(dir.path());
        // Should not be empty — falls back to hostname or "unknown"
        assert!(!config.machine_name.is_empty());
    }

    #[test]
    fn test_machine_name_empty_file_ignored() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("machine")).unwrap();
        fs::write(
            dir.path().join("machine").join("state.json"),
            "{\"machine_name\":\"   \"}",
        )
        .unwrap();

        let config = config_from_dir(dir.path());
        // Empty file → falls back to hostname, not empty string
        assert!(!config.machine_name.is_empty());
        assert!(config.machine_name != "   ");
    }

    #[test]
    fn test_with_overrides_sets_machine_name() {
        let config = ShipperConfig::default().with_overrides(
            None,
            None,
            None,
            None,
            Some("home-server"),
            None,
        );
        assert_eq!(config.machine_name, "home-server");
    }

    #[test]
    fn test_with_overrides_empty_machine_name_ignored() {
        let original = ShipperConfig::default();
        let original_name = original.machine_name.clone();
        let config = original.with_overrides(None, None, None, None, Some(""), None);
        // Empty string override is ignored — keeps existing name
        assert_eq!(config.machine_name, original_name);
    }

    #[test]
    fn test_with_overrides_none_machine_name_keeps_existing() {
        let config = ShipperConfig {
            machine_name: "my-machine".to_string(),
            ..ShipperConfig::default()
        };
        let config = config.with_overrides(None, None, None, None, None, None);
        assert_eq!(config.machine_name, "my-machine");
    }

    #[test]
    fn test_with_overrides_sets_max_batch_bytes() {
        let config =
            ShipperConfig::default().with_overrides(None, None, None, None, None, Some(1234));
        assert_eq!(config.max_batch_bytes, 1234);
    }

    #[test]
    fn test_provider_home_maps_custom_env_path_to_sibling_longhouse() {
        let mapped = provider_home_to_longhouse_home(PathBuf::from("/tmp/custom-claude"));
        assert_eq!(mapped, PathBuf::from("/tmp/.longhouse"));
    }
}

fn load_machine_state(path: &Path) -> Result<MachineStateFile> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice::<MachineStateFile>(&bytes)
        .with_context(|| format!("parsing {}", path.display()))
}

fn normalized_state_field(value: Option<String>) -> Option<String> {
    value.and_then(|item| {
        let normalized = item.trim().to_string();
        if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        }
    })
}

/// Resolve the Longhouse-owned machine config directory.
pub fn get_machine_dir() -> Result<PathBuf> {
    Ok(get_longhouse_home()?.join("machine"))
}

/// Resolve the Longhouse-owned agent state directory.
pub fn get_agent_dir() -> Result<PathBuf> {
    Ok(get_longhouse_home()?.join("agent"))
}

pub fn get_agent_outbox_dir() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("outbox"))
}

pub fn get_agent_runtime_events_outbox_dir() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("runtime-events-outbox"))
}

pub fn get_agent_status_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("engine-status.json"))
}

/// Make `dir` a directory only this user can use, for a path under a shared
/// temp directory where another local user could have created it first.
///
/// A new directory is created 0700. An existing one must be a real directory
/// (not a symlink) owned by this user and not writable by group or others;
/// it is then narrowed to 0700. Anything else is refused rather than
/// repaired: whoever owns or can write the directory can swap what we put in
/// it. The parent must exist.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| format!("creating {}", dir.display()));
        }
    }
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if let Some(problem) =
        existing_private_dir_problem(meta.file_type().is_dir(), meta.uid(), meta.mode(), uid)
    {
        anyhow::bail!("{}: {problem}", dir.display());
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("narrowing {} to 0700", dir.display()))?;
    }
    Ok(())
}

/// Why an existing path cannot serve as this user's private directory.
#[cfg(unix)]
fn existing_private_dir_problem(is_dir: bool, owner: u32, mode: u32, uid: u32) -> Option<String> {
    if !is_dir {
        return Some("exists and is not a directory; remove it and retry".to_string());
    }
    if owner != uid {
        return Some(format!(
            "owned by another user (uid {owner}), not this one (uid {uid}); refusing to use it"
        ));
    }
    if mode & 0o022 != 0 {
        return Some(format!(
            "writable by other users (mode {:o}); refusing to use it. Remove it and retry",
            mode & 0o7777
        ));
    }
    None
}

#[cfg(not(unix))]
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Bind a Unix socket only this user can connect to. The parent directory
/// is made 0700 before the bind, so no other user can reach the socket even
/// for the moment before it is set 0600; the socket mode is not left to the
/// umask.
#[cfg(unix)]
pub fn bind_private_socket(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().context("socket path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("making {} owner-only", parent.display()))?;
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("making {} owner-only", path.display()))?;
    Ok(listener)
}

pub fn get_agent_transcript_wake_socket_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("transcript-wake.sock"))
}

pub fn get_agent_db_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("longhouse-shipper.db"))
}

pub fn get_agent_archive_repair_control_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("archive-repair-control.json"))
}

pub fn get_agent_update_control_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("update-control.json"))
}

pub fn get_agent_update_status_path() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("update-status.json"))
}

pub fn get_agent_log_dir() -> Result<PathBuf> {
    Ok(get_agent_dir()?.join("logs"))
}

pub fn get_codex_bridge_state_dir() -> Result<PathBuf> {
    Ok(get_longhouse_home()?
        .join("managed-local")
        .join("codex-bridge"))
}

pub fn get_agent_flight_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("LONGHOUSE_ENGINE_FLIGHT_RECORDER_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Ok(get_agent_dir()?.join("flight-recorder"))
}

/// The one command that re-adopts the stored device token's own name.
///
/// `longhouse auth` asks the Runtime Host which device a token belongs to and
/// stores that name, so re-running it over the token already on disk repairs a
/// machine configured under any other name without minting a new token.
pub fn adopt_device_identity_command() -> String {
    // Single-quote a resolved path (escaping any quote in it); the fallback
    // stays unquoted so the shell still expands $HOME.
    let token_path = get_longhouse_home()
        .map(|home| {
            let path = home.join("machine").join("device-token");
            format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
        })
        .unwrap_or_else(|_| "\"$HOME/.longhouse/machine/device-token\"".to_string());
    format!(
        "LONGHOUSE_DEVICE_TOKEN=\"$(cat {token_path})\" longhouse auth && longhouse machine repair --repair-service"
    )
}

pub fn get_longhouse_home() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("LONGHOUSE_HOME") {
        return Ok(PathBuf::from(dir));
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        return Ok(provider_home_to_longhouse_home(PathBuf::from(dir)));
    }
    let home = std::env::var("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home).join(".longhouse"))
}

fn provider_home_to_longhouse_home(path: PathBuf) -> PathBuf {
    if matches!(
        path.file_name().and_then(|value| value.to_str()),
        Some(".longhouse")
    ) {
        return path;
    }
    path.parent()
        .map(|parent| parent.join(".longhouse"))
        .unwrap_or_else(|| path.join(".longhouse"))
}

// ---------------------------------------------------------------------------
// Import scope (what local history this engine may ship)
// ---------------------------------------------------------------------------

use crate::import_scope::ImportScope;

/// The import scope this process enforces right now (see `import_scope`).
pub fn import_scope() -> ImportScope {
    import_scope_for(get_machine_dir())
}

/// A machine directory that cannot be resolved (no `HOME`) is not "no scope":
/// nothing can be checked, so history stays closed.
fn import_scope_for(machine_dir: Result<PathBuf>) -> ImportScope {
    match machine_dir {
        Ok(machine_dir) => import_scope_in(&machine_dir),
        Err(_) => closed_scope(Path::new("<unresolved>"), "unresolved"),
    }
}

/// History closed from the moment this process first needed it for this machine
/// directory: only sessions that start from then on. The moment is per
/// directory and fixed, so it does not slide forward on every call.
fn closed_scope(machine_dir: &Path, via: &str) -> ImportScope {
    let closed = closed_from_first_moment(machine_dir, via);
    remember_scope(machine_dir, &closed);
    closed
}

/// `closed_scope` without remembering it, for an answer that should be asked
/// again next time (a state database that was unreadable this once).
fn closed_from_first_moment(machine_dir: &Path, via: &str) -> ImportScope {
    static SINCE: std::sync::LazyLock<
        std::sync::Mutex<HashMap<PathBuf, chrono::DateTime<chrono::Utc>>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let since = SINCE
        .lock()
        .map(|mut known| {
            *known
                .entry(machine_dir.to_path_buf())
                .or_insert_with(chrono::Utc::now)
        })
        .unwrap_or_else(|_| chrono::Utc::now());
    ImportScope::starting(since, via)
}

/// The scope each machine directory last resolved to in this process. A daemon
/// that loses its scope file keeps enforcing what it last knew instead of
/// reading an absent file as "no scope, import everything".
static LAST_KNOWN_SCOPE: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, ImportScope>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn remember_scope(machine_dir: &Path, scope: &ImportScope) {
    if let Ok(mut known) = LAST_KNOWN_SCOPE.lock() {
        known.insert(machine_dir.to_path_buf(), scope.clone());
    }
}

fn last_known_scope(machine_dir: &Path) -> Option<ImportScope> {
    LAST_KNOWN_SCOPE.lock().ok()?.get(machine_dir).cloned()
}

/// `import_scope` for an explicit machine directory.
///
/// `resolve_import_scope` writes the first-run answer when the daemon starts, so
/// a running daemon always has one. A process that never resolved (the Claude
/// presence hook, a command run beside the daemon) settles it the way the daemon
/// would (`unsettled_scope`). A stored scope that cannot be read is not guessed
/// at: history stays closed from the moment this process first noticed, and the
/// error is logged. A corrupt file can hide history that should ship; it can
/// never leak history that should not.
pub fn import_scope_in(machine_dir: &Path) -> ImportScope {
    match ImportScope::load(machine_dir) {
        Ok(Some(scope)) => {
            remember_scope(machine_dir, &scope);
            scope
        }
        Ok(None) => last_known_scope(machine_dir).unwrap_or_else(|| unsettled_scope(machine_dir)),
        Err(error) => {
            if !matches!(last_known_scope(machine_dir), Some(known) if known.chosen_via == "invalid")
            {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "Import scope is unreadable; importing only sessions that start from now until it is fixed"
                );
            }
            // Remembered, so deleting the broken file does not read as "no scope".
            closed_scope(machine_dir, "invalid")
        }
    }
}

/// No file and nothing remembered: nobody chose and this process has not run the
/// daemon's first-run resolution. Answer as the daemon would, without writing,
/// and never "everything" by default.
///
/// - A recorded choice stands.
/// - A machine that shipped before scopes existed keeps its history: silently
///   narrowing it would strand what it already sent.
/// - A machine connected to a Runtime Host with no history starts from now on.
/// - A machine with no Runtime Host at all has nothing that could receive a
///   session and nobody to protect: it is an engine run by hand, as tests and
///   benchmarks do, and stays unrestricted.
///
/// A state database that cannot be read decides nothing: history stays closed,
/// and the question is asked again next time rather than remembered.
fn unsettled_scope(machine_dir: &Path) -> ImportScope {
    let history = match machine_history(machine_dir, None) {
        Ok(history) => history,
        Err(error) => {
            tracing::error!(
                error = %format!("{error:#}"),
                "Cannot tell whether this machine has shipped before; importing only sessions that start from now until it can"
            );
            return closed_from_first_moment(machine_dir, "unreadable");
        }
    };
    if let Some(recorded) = history.recorded {
        remember_scope(machine_dir, &recorded);
        return recorded;
    }
    if history.has_history {
        let legacy = ImportScope::all("legacy");
        remember_scope(machine_dir, &legacy);
        return legacy;
    }
    if machine_is_connected(machine_dir) {
        return closed_scope(machine_dir, "default");
    }
    ImportScope::all("unset")
}

/// Write the scope this process last knew back to disk if its file is gone.
/// Returns whether a file was restored.
pub fn restore_lost_scope_file(machine_dir: &Path) -> bool {
    match (
        ImportScope::load(machine_dir),
        last_known_scope(machine_dir),
    ) {
        (Ok(None), Some(scope)) => scope.save_if_absent(machine_dir).unwrap_or(false),
        _ => false,
    }
}

/// Keep a second copy of the machine's choice in the shipper state database. The
/// file is what people and installers edit; the copy is what survives the file
/// being deleted, so "no file, but this machine has shipped" can be told apart
/// from a machine that shipped everything before scopes existed.
pub fn record_import_scope(conn: &rusqlite::Connection, scope: &ImportScope) {
    let result = serde_json::to_string(scope)
        .map_err(anyhow::Error::from)
        .and_then(|json| {
            conn.execute(
                "INSERT INTO import_scope_state (singleton_id, scope_json, recorded_at)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT(singleton_id) DO UPDATE SET
                     scope_json = excluded.scope_json,
                     recorded_at = excluded.recorded_at",
                rusqlite::params![json, chrono::Utc::now().to_rfc3339()],
            )
            .map_err(anyhow::Error::from)
        });
    if let Err(error) = result {
        tracing::warn!(error = %format!("{error:#}"), "Could not record the import scope in the state database");
    }
}

fn recorded_import_scope(conn: &rusqlite::Connection) -> Result<Option<ImportScope>> {
    // A database written by an engine that predates scopes has no such table.
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'import_scope_state')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    let json: Option<String> = conn
        .query_row(
            "SELECT scope_json FROM import_scope_state WHERE singleton_id = 1",
            [],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    json.map(|json| serde_json::from_str(&json).context("the recorded import scope is unreadable"))
        .transpose()
}

/// What this machine's state databases say about it.
struct MachineHistory {
    /// The scope recorded beside the shipper state, if a scope-era engine ran.
    recorded: Option<ImportScope>,
    /// Whether the shipper state has ever tracked a source.
    has_history: bool,
}

/// Ask the given connection and the machine's own database. An engine started
/// with a different `--db` (a scratch database beside a real machine directory)
/// must not make a machine that has shipped for months look new.
fn machine_history(
    machine_dir: &Path,
    conn: Option<&rusqlite::Connection>,
) -> Result<MachineHistory> {
    let mut history = MachineHistory {
        recorded: None,
        has_history: false,
    };
    if let Some(conn) = conn {
        history.recorded = recorded_import_scope(conn)?;
        history.has_history = state_has_shipped_history(conn)?;
    }
    if let Some(canonical) = open_canonical_state(machine_dir)? {
        if history.recorded.is_none() {
            history.recorded = recorded_import_scope(&canonical)?;
        }
        history.has_history = history.has_history || state_has_shipped_history(&canonical)?;
    }
    Ok(history)
}

/// Settle this machine's import scope at daemon start (and for one-shot
/// `ship`): honour a stored one, otherwise restore or write the first answer.
///
/// - A stored file wins, and is copied into the state database.
/// - No file but a recorded choice: the file was lost, not the choice. Restore it.
/// - No record and the machine already shipped history: it predates scopes and
///   keeps all of it (`legacy`). Silently narrowing it would strand history
///   half-shipped.
/// - No record, no history, connected to a Runtime Host: start from now on, so a
///   stranger's old transcripts are imported only once they say so.
/// - An engine run by hand with no machine state (explicit `--url`/`--token`, as
///   tests and benchmarks do) has no machine to protect and is unrestricted;
///   nothing is written.
pub fn resolve_import_scope(conn: &rusqlite::Connection) -> Result<ImportScope> {
    resolve_import_scope_in(&get_machine_dir()?, conn)
}

pub fn resolve_import_scope_in(
    machine_dir: &Path,
    conn: &rusqlite::Connection,
) -> Result<ImportScope> {
    let adopt = |scope: ImportScope| {
        record_import_scope(conn, &scope);
        remember_scope(machine_dir, &scope);
        scope
    };
    if let Some(scope) = ImportScope::load(machine_dir)? {
        return Ok(adopt(scope));
    }
    let history = machine_history(machine_dir, Some(conn))?;
    if let Some(recorded) = history.recorded {
        tracing::warn!(
            "The import scope file was missing; restored this machine's recorded choice: {}",
            recorded.describe()
        );
        recorded.save_if_absent(machine_dir)?;
        let scope = ImportScope::load(machine_dir)?.unwrap_or(recorded);
        return Ok(adopt(scope));
    }
    if !history.has_history && !machine_is_connected(machine_dir) {
        return Ok(ImportScope::all("unset"));
    }
    Ok(adopt(crate::import_scope::resolve_at_startup(
        machine_dir,
        history.has_history,
    )?))
}

/// What the engine would enforce for this machine, without changing anything:
/// `longhouse machine scope` shows it before anything has been chosen. The bool
/// says whether the scope is stored (a file exists) or would be decided on the
/// agent's first start.
pub fn preview_import_scope(machine_dir: &Path) -> Result<(ImportScope, bool)> {
    if let Some(scope) = ImportScope::load(machine_dir)? {
        return Ok((scope, true));
    }
    let history = machine_history(machine_dir, None)?;
    if let Some(recorded) = history.recorded {
        return Ok((recorded, false));
    }
    Ok(if history.has_history {
        (ImportScope::all("legacy"), false)
    } else if machine_is_connected(machine_dir) {
        (ImportScope::starting(chrono::Utc::now(), "default"), false)
    } else {
        (ImportScope::all("unset"), false)
    })
}

/// Whether this machine has been connected to a Runtime Host: the installer,
/// `longhouse auth` and Desktop setup all leave a stored address.
fn machine_is_connected(machine_dir: &Path) -> bool {
    let state = machine_dir.join("state.json");
    state.exists()
        && load_machine_state(&state)
            .ok()
            .and_then(|state| normalized_state_field(state.runtime_url))
            .is_some()
}

/// Whether the shipper state database has ever tracked a source. A table an
/// older engine's database never had holds no rows.
fn state_has_shipped_history(conn: &rusqlite::Connection) -> Result<bool> {
    for table in ["source_epoch_registry", "file_state"] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        // `table` is one of the two literals above, never input.
        if exists
            && conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
                [],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The database this machine's own service uses, read-only, if it exists. One
/// that exists but cannot be read is an error, not an answer: guessing
/// "history" would import a stranger's whole archive and guessing "none" would
/// narrow a machine that already shipped. The daemon refuses to start on an
/// unreadable state database anyway, so this only stops sooner and says why.
pub(crate) fn open_canonical_state(machine_dir: &Path) -> Result<Option<rusqlite::Connection>> {
    let Some(home) = machine_dir.parent() else {
        return Ok(None);
    };
    let path = home.join("agent").join("longhouse-shipper.db");
    if !path.is_file() {
        return Ok(None);
    }
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| {
                format!(
                    "open {} to see whether this machine has shipped before",
                    path.display()
                )
            })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(Some(conn))
}

#[cfg(test)]
mod import_scope_tests {
    use super::*;

    fn track_a_source(conn: &rusqlite::Connection) {
        conn.execute(
            "INSERT INTO file_state (path, provider, queued_offset, acked_offset, last_updated)
             VALUES ('/x.jsonl', 'claude', 10, 10, '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    }

    fn connect_machine(machine: &Path) {
        std::fs::create_dir_all(machine).unwrap();
        std::fs::write(
            machine.join("state.json"),
            "{\"runtime_url\":\"https://you.longhouse.ai\",\"machine_name\":\"laptop\"}",
        )
        .unwrap();
    }

    #[test]
    fn shipped_history_is_read_from_the_state_database() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        assert!(!state_has_shipped_history(&conn).unwrap());
        track_a_source(&conn);
        assert!(state_has_shipped_history(&conn).unwrap());
    }

    /// The promise to existing installs: a machine that already shipped history
    /// keeps all of it, and the answer is written down so an emptied database
    /// cannot narrow it later.
    #[test]
    fn a_machine_that_already_shipped_history_keeps_all_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        track_a_source(&conn);
        let scope = resolve_import_scope_in(&machine, &conn).unwrap();
        assert_eq!(scope.chosen_via, "legacy");
        assert!(scope.is_unrestricted());
        assert!(import_scope_in(&machine).is_unrestricted());
        assert_eq!(resolve_import_scope_in(&machine, &conn).unwrap(), scope);
    }

    /// An engine started with a scratch `--db` beside a real machine directory
    /// must not narrow the machine: the machine's own database decides.
    #[test]
    fn a_scratch_database_does_not_make_a_shipping_machine_look_new() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let real = crate::state::db::open_db(Some(&dir.path().join("agent/longhouse-shipper.db")))
            .unwrap();
        track_a_source(&real);
        drop(real);
        let scratch = crate::state::db::open_db(Some(&dir.path().join("scratch.db"))).unwrap();
        let scope = resolve_import_scope_in(&machine, &scratch).unwrap();
        assert_eq!(scope.chosen_via, "legacy");
        assert!(scope.is_unrestricted());
    }

    /// Neither guess is safe, so the machine's own unreadable database stops the
    /// resolution instead of importing a stranger's archive or narrowing a
    /// machine that already shipped.
    #[test]
    fn an_unreadable_machine_database_is_an_error_not_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        std::fs::write(
            dir.path().join("agent/longhouse-shipper.db"),
            "not a database at all",
        )
        .unwrap();
        let scratch = crate::state::db::open_db(Some(&dir.path().join("scratch.db"))).unwrap();
        assert!(resolve_import_scope_in(&machine, &scratch).is_err());
        assert!(!machine.join("import-scope.json").exists());
    }

    #[test]
    fn a_connected_machine_that_never_shipped_starts_from_now_and_the_engine_enforces_it() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        let scope = resolve_import_scope_in(&machine, &conn).unwrap();
        assert_eq!(scope.chosen_via, "default");
        assert!(!scope.is_unrestricted());
        assert_eq!(import_scope_in(&machine), scope);
        // Written down: a later start reads the same answer.
        assert_eq!(resolve_import_scope_in(&machine, &conn).unwrap(), scope);
    }

    /// Tests, benchmarks and hand runs pass `--url` and `--token` and have no
    /// machine state; there is no machine to protect and nothing is written.
    #[test]
    fn an_engine_run_by_hand_with_no_machine_state_stays_unrestricted_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        let scope = resolve_import_scope_in(&machine, &conn).unwrap();
        assert!(scope.is_unrestricted());
        assert!(!machine.join("import-scope.json").exists());
    }

    /// A from-now machine that has shipped its new sessions has history in its
    /// database. If its scope file is then lost, that history must not be read
    /// as "shipped everything before scopes existed".
    #[test]
    fn a_lost_scope_file_is_restored_from_the_state_database_not_read_as_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        let first = resolve_import_scope_in(&machine, &conn).unwrap();
        assert_eq!(first.chosen_via, "default");
        track_a_source(&conn); // a session the machine shipped after it started
        std::fs::remove_file(machine.join("import-scope.json")).unwrap();

        let again = resolve_import_scope_in(&machine, &conn).unwrap();
        assert_eq!(again, first, "the choice comes back, not `legacy`");
        assert!(again.since.is_some());
        assert!(machine.join("import-scope.json").exists());
    }

    /// The machine's own database answers even when the engine runs on another.
    #[test]
    fn the_recorded_choice_is_found_through_the_machines_own_database() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let real = crate::state::db::open_db(Some(&dir.path().join("agent/longhouse-shipper.db")))
            .unwrap();
        let recorded = crate::import_scope::ImportScope::starting(chrono::Utc::now(), "prompt");
        record_import_scope(&real, &recorded);
        track_a_source(&real);
        drop(real);
        let scratch = crate::state::db::open_db(Some(&dir.path().join("scratch.db"))).unwrap();
        assert_eq!(
            resolve_import_scope_in(&machine, &scratch).unwrap(),
            recorded
        );
    }

    #[test]
    fn a_daemon_that_loses_its_scope_file_keeps_enforcing_the_last_scope() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        let scope = resolve_import_scope_in(&machine, &conn).unwrap();
        std::fs::remove_file(machine.join("import-scope.json")).unwrap();
        // Not "no scope, import everything".
        assert_eq!(import_scope_in(&machine), scope);
        assert!(restore_lost_scope_file(&machine));
        assert!(machine.join("import-scope.json").exists());
        assert!(
            !restore_lost_scope_file(&machine),
            "nothing to restore twice"
        );
    }

    #[test]
    fn a_database_missing_the_tracking_tables_has_shipped_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bare = rusqlite::Connection::open(dir.path().join("bare.db")).unwrap();
        assert!(!state_has_shipped_history(&bare).unwrap());
        bare.execute_batch(
            "CREATE TABLE file_state (path TEXT); INSERT INTO file_state VALUES ('/x')",
        )
        .unwrap();
        assert!(state_has_shipped_history(&bare).unwrap());
    }

    #[test]
    fn a_machine_directory_that_cannot_be_resolved_closes_history() {
        let scope = import_scope_for(Err(anyhow::anyhow!("HOME not set")));
        assert!(!scope.is_unrestricted());
        assert_eq!(scope.chosen_via, "unresolved");
        // Fixed moment, not one that slides forward on every call.
        assert_eq!(
            import_scope_for(Err(anyhow::anyhow!("HOME not set"))).since,
            scope.since
        );
    }

    #[test]
    fn each_broken_machine_directory_is_closed_from_its_own_first_moment() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        for dir in [&one, &two] {
            std::fs::write(dir.path().join("import-scope.json"), "{oops").unwrap();
        }
        let first = import_scope_in(one.path());
        std::thread::sleep(std::time::Duration::from_millis(30));
        let second = import_scope_in(two.path());
        assert!(
            second.since > first.since,
            "the second machine does not borrow the first one's moment"
        );
        assert_eq!(import_scope_in(one.path()).since, first.since);
    }

    #[test]
    fn deleting_a_broken_scope_file_does_not_open_history() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(machine.join("import-scope.json"), "{oops").unwrap();
        let closed = import_scope_in(&machine);
        assert_eq!(closed.chosen_via, "invalid");
        std::fs::remove_file(machine.join("import-scope.json")).unwrap();
        assert_eq!(
            import_scope_in(&machine),
            closed,
            "still closed, not 'unset'"
        );
    }

    /// A process that never ran the daemon's first-run resolution (the Claude
    /// presence hook runs as its own process) reads "no file" the way the daemon
    /// would answer it, never as "import everything".
    #[test]
    fn a_process_that_never_resolved_does_not_read_a_missing_file_as_everything() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let scope = import_scope_in(&machine);
        assert!(!scope.is_unrestricted());
        assert_eq!(scope.chosen_via, "default");
        assert!(
            !machine.join("import-scope.json").exists(),
            "asking writes nothing; the daemon owns the first-run file"
        );
        // A fixed moment, not one that slides forward on every call.
        assert_eq!(import_scope_in(&machine).since, scope.since);
    }

    /// The promise to machines that already ship: for them a missing file still
    /// means "everything they always sent", whichever process asks.
    #[test]
    fn a_machine_that_shipped_before_scopes_stays_unrestricted_for_a_process_that_never_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let real = crate::state::db::open_db(Some(&dir.path().join("agent/longhouse-shipper.db")))
            .unwrap();
        track_a_source(&real);
        drop(real);
        let scope = import_scope_in(&machine);
        assert!(scope.is_unrestricted());
        assert_eq!(scope.chosen_via, "legacy");
        assert!(!machine.join("import-scope.json").exists());
    }

    #[test]
    fn a_recorded_choice_answers_for_a_process_that_never_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let real = crate::state::db::open_db(Some(&dir.path().join("agent/longhouse-shipper.db")))
            .unwrap();
        let recorded = crate::import_scope::ImportScope::starting(chrono::Utc::now(), "prompt");
        record_import_scope(&real, &recorded);
        track_a_source(&real);
        drop(real);
        // The file is gone but the choice was not: still "from now on".
        assert_eq!(import_scope_in(&machine), recorded);
    }

    #[test]
    fn a_hand_run_engine_with_no_machine_state_stays_unrestricted_for_every_reader() {
        let dir = tempfile::tempdir().unwrap();
        let scope = import_scope_in(&dir.path().join("machine"));
        assert!(scope.is_unrestricted());
        assert_eq!(scope.chosen_via, "unset");
    }

    /// Neither guess is safe, so history stays closed, and the question is asked
    /// again rather than remembered: a database that was unreadable once does not
    /// narrow a machine that already shipped, for ever.
    #[test]
    fn an_unreadable_machine_database_closes_history_until_it_can_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let state = dir.path().join("agent/longhouse-shipper.db");
        std::fs::write(&state, "not a database at all").unwrap();
        let closed = import_scope_in(&machine);
        assert!(!closed.is_unrestricted());
        assert_eq!(closed.chosen_via, "unreadable");

        std::fs::remove_file(&state).unwrap();
        let real = crate::state::db::open_db(Some(&state)).unwrap();
        track_a_source(&real);
        drop(real);
        assert_eq!(import_scope_in(&machine).chosen_via, "legacy");
    }

    #[test]
    fn a_database_from_an_engine_that_predates_scopes_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("old.db")).unwrap();
        conn.execute_batch("CREATE TABLE file_state (path TEXT)")
            .unwrap();
        assert!(recorded_import_scope(&conn).unwrap().is_none());
        let fresh = crate::state::db::open_db(Some(&dir.path().join("new.db"))).unwrap();
        assert!(recorded_import_scope(&fresh).unwrap().is_none());
        record_import_scope(&fresh, &crate::import_scope::ImportScope::all("cli"));
        assert!(recorded_import_scope(&fresh)
            .unwrap()
            .unwrap()
            .is_unrestricted());
    }

    #[test]
    fn preview_says_what_the_agent_would_settle_on_without_changing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        // Nothing connected: a hand-run engine is unrestricted.
        let (scope, stored) = preview_import_scope(&machine).unwrap();
        assert!(scope.is_unrestricted() && !stored);
        // Connected and never shipped: from now on.
        connect_machine(&machine);
        let (scope, stored) = preview_import_scope(&machine).unwrap();
        assert!(!scope.is_unrestricted() && !stored);
        // Already shipped before scopes: all of it.
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let real = crate::state::db::open_db(Some(&dir.path().join("agent/longhouse-shipper.db")))
            .unwrap();
        track_a_source(&real);
        let (scope, stored) = preview_import_scope(&machine).unwrap();
        assert!(scope.is_unrestricted() && !stored);
        assert_eq!(scope.chosen_via, "legacy");
        // A stored file is what is in force.
        crate::import_scope::ImportScope::starting(chrono::Utc::now(), "cli")
            .save(&machine)
            .unwrap();
        let (scope, stored) = preview_import_scope(&machine).unwrap();
        assert!(!scope.is_unrestricted() && stored);
        assert!(!machine.join("agent").exists(), "preview writes nothing");
    }

    #[test]
    fn an_explicit_choice_beats_the_first_run_default() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        connect_machine(&machine);
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        crate::import_scope::ImportScope::all("cli")
            .save(&machine)
            .unwrap();
        let scope = resolve_import_scope_in(&machine, &conn).unwrap();
        assert_eq!(scope.chosen_via, "cli");
        assert!(scope.is_unrestricted());
    }

    #[test]
    fn an_unreadable_scope_closes_history_instead_of_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("machine");
        std::fs::create_dir_all(&machine).unwrap();
        std::fs::write(machine.join("import-scope.json"), "{oops").unwrap();
        let scope = import_scope_in(&machine);
        assert!(!scope.is_unrestricted());
        assert_eq!(scope.chosen_via, "invalid");
        let conn = crate::state::db::open_db(Some(&dir.path().join("s.db"))).unwrap();
        assert!(resolve_import_scope_in(&machine, &conn).is_err());
    }
}
