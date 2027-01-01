//! What each provider CLI on this machine would run, read from the files the
//! CLI itself keeps plus the Machine Agent's cached live catalog snapshots.
//!
//! One reader per provider, all returning [`ProviderModels`]. Readers only
//! read files: no subprocess, no network. Live CLI refreshes (`agy models`,
//! `cursor-agent models`, `omp models --json`, `pi --list-models`,
//! `opencode models --refresh`) run asynchronously in
//! [`crate::provider_models_refresh`] and atomically write
//! `provider-models-cache.json`, which these readers overlay onto the CLI's
//! own config files. A missing or unreadable file means "this provider
//! reported nothing", never an error. The Runtime Host merges this with
//! Longhouse's own history and user preferences into the launch picker.
//!
//! Two rules keep the picker honest:
//! - A row in `models` is an id the provider's launch path accepts as-is.
//! - `default` names what the CLI runs when Longhouse sends no model. Its
//!   `model` is set only when that name is itself a sendable id; otherwise the
//!   default is a label only (Antigravity stores a display name, Pi and OMP
//!   store provider-qualified names their launch paths take differently).

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// High enough for a full Cursor/Antigravity/Codex catalog and multi-upstream
/// OMP/OpenCode accounts without allowing an unbounded frame.
pub const MAX_MODELS: usize = 250;

/// How long a newly discovered model keeps its `first_seen_at` marker in cache.
const FIRST_SEEN_RETENTION_DAYS: i64 = 30;

/// Cap on Codex primary models when the provider does not emit explicit section labels.
const CODEX_PRIMARY_COUNT: usize = 4;

/// Cap on OpenCode models per configured upstream provider.
const OPENCODE_PER_PROVIDER_CAP: usize = 40;
const OPENCODE_PRIMARY_PER_PROVIDER: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderModels {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<DefaultModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelChoice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DefaultModel {
    /// The sendable id, when the CLI's config names one.
    pub model: Option<String>,
    /// What to show the reader; falls back to `model` on the server.
    pub label: Option<String>,
    /// Upstream billing/route provider (e.g. `cursor`, `amazon-bedrock`, `openrouter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_provider: Option<String>,
    /// Configured default reasoning/thinking effort, when the CLI's config names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Provider-supplied curation tier: `"primary"`, `"legacy"`, or `"deprecated"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Short provider description when the catalog includes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Minimum provider CLI version required for this model (e.g. Claude `min_claude_code_version`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cli_version: Option<String>,
    /// RFC3339 timestamp when this model first appeared after the machine's initial baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderModelsDiskCache {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub providers: HashMap<String, CachedProviderCatalog>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CachedProviderCatalog {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    #[serde(default)]
    pub known_ids: Vec<String>,
    #[serde(default)]
    pub first_seen: HashMap<String, String>,
    #[serde(default)]
    pub models: Vec<ModelChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_default: Option<ReportedDefault>,
}

/// The model id a CLI said it starts on, and the setting it said so under. The
/// id holds only while the setting is unchanged: a new setting is a new default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportedDefault {
    pub setting: Option<String>,
    pub model: String,
}

impl ProviderModels {
    fn is_empty(&self) -> bool {
        self.default.is_none()
            && self.models.is_empty()
            && self.cli_version.is_none()
            && self.fetched_at.is_none()
    }

    /// Append a row unless its id is blank or already listed (case-insensitive).
    fn push(&mut self, model: &str, label: Option<&str>) {
        self.push_full(model, label, None, None, None);
    }

    fn push_full(
        &mut self,
        model: &str,
        label: Option<&str>,
        upstream_provider: Option<&str>,
        efforts: Option<Vec<String>>,
        default_effort: Option<&str>,
    ) {
        self.push_choice(ModelChoice {
            model: model.to_string(),
            label: nonblank(label),
            upstream_provider: nonblank(upstream_provider),
            efforts,
            default_effort: nonblank(default_effort),
            tier: None,
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
    }

    fn push_choice(&mut self, mut choice: ModelChoice) {
        let trimmed = choice.model.trim();
        if trimmed.is_empty() || self.models.len() >= MAX_MODELS {
            return;
        }
        if self
            .models
            .iter()
            .any(|row| row.model.eq_ignore_ascii_case(trimmed))
        {
            return;
        }
        choice.model = trimmed.to_string();
        choice.label = nonblank(choice.label.as_deref());
        choice.upstream_provider = nonblank(choice.upstream_provider.as_deref());
        choice.efforts = choice.efforts.filter(|levels| !levels.is_empty());
        choice.default_effort = nonblank(choice.default_effort.as_deref());
        choice.tier = nonblank(choice.tier.as_deref());
        choice.description = truncate_description(choice.description.as_deref());
        choice.min_cli_version = nonblank(choice.min_cli_version.as_deref());
        choice.first_seen_at = nonblank(choice.first_seen_at.as_deref());
        self.models.push(choice);
    }
}

/// Where each provider keeps its files, resolved once from the environment.
#[derive(Debug, Clone)]
pub struct Roots {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub cursor: PathBuf,
    pub antigravity: PathBuf,
    pub opencode_config: PathBuf,
    pub opencode_data: PathBuf,
    pub opencode_state: PathBuf,
    pub opencode_cache: PathBuf,
    pub pi: PathBuf,
    pub omp: PathBuf,
    pub cache_path: PathBuf,
}

impl Roots {
    pub fn from_env() -> Self {
        let env = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = env("HOME").unwrap_or_else(|| PathBuf::from("/tmp"));
        let xdg = |name: &str, fallback: &[&str]| {
            env(name).unwrap_or_else(|| {
                fallback
                    .iter()
                    .fold(home.clone(), |path, part| path.join(part))
            })
        };
        let cache_path = crate::config::get_agent_dir()
            .unwrap_or_else(|_| home.join(".longhouse").join("agent"))
            .join("provider-models-cache.json");
        Self {
            claude: env("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            codex: env("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            cursor: home.join(".cursor"),
            antigravity: home.join(".gemini").join("antigravity-cli"),
            opencode_config: xdg("XDG_CONFIG_HOME", &[".config"]).join("opencode"),
            opencode_data: crate::opencode_db::opencode_data_dir(&home),
            opencode_state: xdg("XDG_STATE_HOME", &[".local", "state"]).join("opencode"),
            opencode_cache: xdg("XDG_CACHE_HOME", &[".cache"]).join("opencode"),
            pi: env("PI_CODING_AGENT_DIR").unwrap_or_else(|| home.join(".pi").join("agent")),
            omp: home.join(".omp").join("agent"),
            cache_path,
        }
    }
}

struct Reader {
    provider: &'static str,
    inputs: fn(&Roots) -> Vec<PathBuf>,
    read: fn(&Roots) -> ProviderModels,
}

const READERS: &[Reader] = &[
    Reader {
        provider: "claude",
        inputs: claude_inputs,
        read: read_claude,
    },
    Reader {
        provider: "codex",
        inputs: codex_inputs,
        read: read_codex,
    },
    Reader {
        provider: "cursor",
        inputs: cursor_inputs,
        read: read_cursor,
    },
    Reader {
        provider: "antigravity",
        inputs: antigravity_inputs,
        read: read_antigravity,
    },
    Reader {
        provider: "opencode",
        inputs: opencode_inputs,
        read: read_opencode,
    },
    Reader {
        provider: "pi",
        inputs: pi_inputs,
        read: read_pi,
    },
    Reader {
        provider: "omp",
        inputs: omp_inputs,
        read: read_omp,
    },
];

type Fingerprint = Vec<(PathBuf, Option<(SystemTime, u64)>)>;

/// What a fresh launch of `provider` on this machine would use when Longhouse
/// sends no explicit model or effort, read directly from the provider CLI's own
/// config files (`~/.claude/settings.json`, `~/.codex/config.toml`,
/// `~/.omp/agent/config.yml`, `~/.pi/agent/settings.json`).
pub fn configured_default(provider: &str) -> (Option<String>, Option<String>) {
    let roots = Roots::from_env();
    let Some(reader) = READERS.iter().find(|reader| reader.provider == provider) else {
        return (None, None);
    };
    let models = (reader.read)(&roots);
    match models.default {
        Some(default) => (default.model, default.effort),
        None => (None, None),
    }
}

/// Last result per provider, keyed by its input files' paths, mtime, and size:
/// the capabilities refresh runs every minute, and the OpenCode and Codex caches
/// are megabytes of JSON that rarely change. Bounded to `READERS.len()` entries.
static MEMO: Mutex<Option<HashMap<&'static str, (Fingerprint, ProviderModels)>>> = Mutex::new(None);
/// Serializes atomic read-modify-write updates to `provider-models-cache.json`.
static CACHE_WRITE_LOCK: Mutex<()> = Mutex::new(());

fn fingerprint(paths: &[PathBuf]) -> Fingerprint {
    paths
        .iter()
        .map(|path| {
            let stamp = std::fs::metadata(path)
                .ok()
                .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
            (path.clone(), stamp)
        })
        .collect()
}

/// Every provider with something to report, as the capabilities frame carries it.
pub fn snapshot(roots: &Roots) -> Value {
    let mut out = Map::new();
    let mut memo = MEMO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let memo = memo.get_or_insert_with(HashMap::new);
    for reader in READERS {
        let paths = (reader.inputs)(roots);
        let print = fingerprint(&paths);
        let models = match memo.get(reader.provider) {
            Some((seen, models)) if *seen == print => models.clone(),
            _ => {
                let models = (reader.read)(roots);
                memo.insert(reader.provider, (print, models.clone()));
                models
            }
        };
        if !models.is_empty() {
            out.insert(reader.provider.to_string(), json!(models));
        }
    }
    Value::Object(out)
}

/// Read the disk cache without panicking on missing or corrupt files.
pub fn read_disk_cache(cache_path: &Path) -> ProviderModelsDiskCache {
    std::fs::read(cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn cached_entry(roots: &Roots, provider: &str) -> Option<CachedProviderCatalog> {
    read_disk_cache(&roots.cache_path)
        .providers
        .remove(provider)
}

/// Atomically persist updated live catalog models and/or CLI version for one provider.
///
/// First-seen tracking: on the first catalog ever written for a provider,
/// `known_ids` is seeded as baseline with no `first_seen` timestamps so existing
/// models do not all appear as "New". Any model id that arrives on a later
/// update is stamped in `first_seen` and returned in `newly_discovered`.
pub fn update_cached_provider_catalog(
    cache_path: &Path,
    provider: &str,
    cli_version: Option<String>,
    models: Option<Vec<ModelChoice>>,
    reported_default: Option<ReportedDefault>,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<String>> {
    let _guard = CACHE_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut cache = read_disk_cache(cache_path);
    cache.schema_version = 1;
    let entry = cache.providers.entry(provider.to_string()).or_default();
    let now_iso = now.to_rfc3339();
    let mut newly_discovered = Vec::new();

    if let Some(version) = nonblank(cli_version.as_deref()) {
        entry.cli_version = Some(version);
    }
    if reported_default.is_some() {
        entry.reported_default = reported_default;
    }

    if let Some(mut incoming) = models {
        incoming.truncate(MAX_MODELS);
        let had_baseline = !entry.known_ids.is_empty();
        let mut known: HashSet<String> = entry
            .known_ids
            .iter()
            .map(|id| id.to_ascii_lowercase())
            .collect();

        // Prune expired first_seen timestamps so the cache stays compact.
        let cutoff = now - Duration::days(FIRST_SEEN_RETENTION_DAYS);
        entry.first_seen.retain(|_, ts| {
            DateTime::parse_from_rfc3339(ts)
                .map(|dt| dt.with_timezone(&Utc) >= cutoff)
                .unwrap_or(false)
        });

        for row in &mut incoming {
            let key = row.model.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if !known.contains(&key) {
                known.insert(key.clone());
                entry.known_ids.push(key.clone());
                if had_baseline {
                    entry.first_seen.insert(key.clone(), now_iso.clone());
                    newly_discovered.push(row.model.clone());
                }
            }
            if row.first_seen_at.is_none() {
                row.first_seen_at = entry.first_seen.get(&key).cloned();
            }
        }
        entry.fetched_at = Some(now_iso);
        entry.models = incoming;
    }

    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = cache_path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(&cache)?;
    std::fs::write(&tmp_path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, cache_path)?;

    // Invalidate memo so the very next snapshot() picks up the fresh cache.
    if let Ok(mut memo) = MEMO.lock() {
        if let Some(map) = memo.as_mut() {
            map.remove(provider);
        }
    }
    Ok(newly_discovered)
}

/// Passively capture Antigravity's live model catalog and default model id,
/// returned inside every `agy acp` `session/new` (or `session/resume`) response.
/// Costs zero extra subprocesses or network calls.
#[cfg_attr(test, allow(dead_code))] // Its caller is compiled out of the tests.
pub fn record_antigravity_acp_models(session_result: &Value) {
    let models = parse_antigravity_acp_models(session_result);
    if models.is_empty() {
        return;
    }
    let roots = Roots::from_env();
    let changed = update_cached_provider_catalog(
        &roots.cache_path,
        "antigravity",
        None,
        Some(models),
        parse_antigravity_acp_default(session_result, antigravity_model_setting(&roots)),
        Utc::now(),
    );
    if changed.is_ok() {
        crate::sign_in::readiness_refresh_now().notify_one();
    }
}

/// `currentModelId` is the configured default on resume too: agy 1.6.4 answers
/// with it even for a conversation that last ran on another model.
fn parse_antigravity_acp_default(
    session_result: &Value,
    setting: Option<String>,
) -> Option<ReportedDefault> {
    let model = string_at(session_result, &["models", "currentModelId"])?;
    Some(ReportedDefault { setting, model })
}

/// Extract sendable Antigravity models from an ACP `session/new` or `session/resume` payload.
pub fn parse_antigravity_acp_models(session_result: &Value) -> Vec<ModelChoice> {
    let Some(items) = session_result
        .get("models")
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(model_id) = item
            .get("modelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(model_id.to_ascii_lowercase()) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(ModelChoice {
            model: model_id.to_string(),
            label: name,
            upstream_provider: None,
            efforts: None,
            default_effort: None,
            tier: Some("primary".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
    }
    out
}

fn overlay_cached_models(out: &mut ProviderModels, cached: &CachedProviderCatalog) {
    if out.cli_version.is_none() {
        out.cli_version = cached.cli_version.clone();
    }
    if out.fetched_at.is_none() {
        out.fetched_at = cached.fetched_at.clone();
    }
    for row in &cached.models {
        let mut choice = row.clone();
        if choice.first_seen_at.is_none() {
            let key = choice.model.trim().to_ascii_lowercase();
            choice.first_seen_at = cached.first_seen.get(&key).cloned();
        }
        out.push_choice(choice);
    }
}

// --- Claude -----------------------------------------------------------------

/// Claude Code's stable aliases; each always resolves to the newest model of
/// that tier for the signed-in account, so they never go stale.
const CLAUDE_ALIASES: &[&str] = &["opus", "sonnet", "haiku"];
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub(crate) const OMP_EFFORTS: &[&str] = &[
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
];
pub(crate) const PI_EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Locate the freshest Claude Code model-catalog file (`*-cc.json`, excluding
/// `*.badges.json`) inside `~/.claude/cache/model-catalog/`.
fn latest_claude_catalog_path(claude_root: &Path) -> Option<PathBuf> {
    let dir = claude_root.join("cache").join("model-catalog");
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with("-cc.json") || name.ends_with(".badges.json") {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(cur, _)| modified > *cur) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

fn claude_inputs(roots: &Roots) -> Vec<PathBuf> {
    let mut paths = vec![roots.claude.join("settings.json"), roots.cache_path.clone()];
    if let Some(catalog) = latest_claude_catalog_path(&roots.claude) {
        paths.push(catalog);
    }
    paths
}

fn is_truthy_env(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn claude_upstream_route(settings: Option<&Value>) -> Option<&'static str> {
    let env = settings?.get("env")?.as_object()?;
    if env
        .get("CLAUDE_CODE_USE_BEDROCK")
        .is_some_and(is_truthy_env)
    {
        return Some("bedrock");
    }
    if env.get("CLAUDE_CODE_USE_VERTEX").is_some_and(is_truthy_env) {
        return Some("vertex");
    }
    if let Some(url) = env.get("ANTHROPIC_BASE_URL").and_then(Value::as_str) {
        let low = url.to_ascii_lowercase();
        if low.contains("bedrock") {
            return Some("bedrock");
        }
        if low.contains("aiplatform.googleapis.com") || low.contains("vertex") {
            return Some("vertex");
        }
    }
    None
}

fn read_claude(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let settings = read_json(&roots.claude.join("settings.json"));
    let configured = settings.as_ref().and_then(|s| string_at(s, &["model"]));
    let configured_effort = settings
        .as_ref()
        .and_then(|s| string_at(s, &["effortLevel"]).or_else(|| string_at(s, &["effort"])))
        .map(|value| value.to_ascii_lowercase());
    let upstream = claude_upstream_route(settings.as_ref());
    let cached = cached_entry(roots, "claude");
    if let Some(ref c) = cached {
        out.cli_version = c.cli_version.clone();
    }

    if configured.is_some() || configured_effort.is_some() || upstream.is_some() {
        out.default = Some(DefaultModel {
            model: configured.clone(),
            label: None,
            upstream_provider: upstream.map(str::to_string),
            effort: configured_effort.clone(),
        });
    }

    // Claude Code caches its live account catalog (including `section: main |
    // overflow | deprecated`, exact per-model effort levels, and
    // `min_claude_code_version`) under `~/.claude/cache/model-catalog/*-cc.json`.
    let catalog = latest_claude_catalog_path(&roots.claude).and_then(|p| read_json(&p));
    let mut loaded_catalog = false;
    if let Some(catalog) = catalog.as_ref() {
        if let Some(ms) = catalog.get("fetchedAt").and_then(Value::as_i64) {
            if let Some(dt) = DateTime::from_timestamp_millis(ms) {
                out.fetched_at = Some(dt.to_rfc3339());
            }
        }
        if let Some(models) = catalog
            .get("catalog")
            .and_then(|c| c.get("config"))
            .and_then(|c| c.get("models"))
            .and_then(Value::as_array)
        {
            if upstream.is_some() {
                // Bedrock / Vertex routes rely on Claude Code's alias resolution
                // for regional inference profiles, so keep aliases first.
                let efforts: Vec<String> =
                    CLAUDE_EFFORTS.iter().map(|s| (*s).to_string()).collect();
                for alias in CLAUDE_ALIASES {
                    out.push_choice(ModelChoice {
                        model: (*alias).to_string(),
                        label: None,
                        upstream_provider: upstream.map(str::to_string),
                        efforts: Some(efforts.clone()),
                        default_effort: configured_effort.clone(),
                        tier: Some("primary".to_string()),
                        description: None,
                        min_cli_version: None,
                        first_seen_at: None,
                    });
                }
            }
            for row in models {
                let Some(id) = row
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                loaded_catalog = true;
                let section = row
                    .get("section")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let tier = match section.as_deref() {
                    Some("main") => Some("primary".to_string()),
                    Some("deprecated") => Some("deprecated".to_string()),
                    Some("overflow") => Some("legacy".to_string()),
                    _ => Some("legacy".to_string()),
                };
                let runtime = row.get("runtime");
                let efforts: Option<Vec<String>> = runtime
                    .and_then(|rt| rt.get("effort_levels"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty());
                let default_effort = runtime
                    .and_then(|rt| rt.get("default_effort"))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .or_else(|| configured_effort.clone());
                let first_seen_at = cached
                    .as_ref()
                    .and_then(|c| c.first_seen.get(&id.to_ascii_lowercase()).cloned());
                out.push_choice(ModelChoice {
                    model: id.to_string(),
                    label: nonblank(row.get("name").and_then(Value::as_str)),
                    upstream_provider: upstream.map(str::to_string),
                    efforts,
                    default_effort,
                    tier,
                    description: nonblank(row.get("description").and_then(Value::as_str)),
                    min_cli_version: nonblank(
                        row.get("min_claude_code_version").and_then(Value::as_str),
                    ),
                    first_seen_at,
                });
            }
        }
    }

    if !loaded_catalog {
        let efforts: Vec<String> = CLAUDE_EFFORTS.iter().map(|s| (*s).to_string()).collect();
        for alias in CLAUDE_ALIASES {
            out.push_full(
                alias,
                None,
                upstream,
                Some(efforts.clone()),
                configured_effort.as_deref(),
            );
        }
    }

    if let Some(default) = out.default.as_mut() {
        if default.label.is_none() {
            default.label = label_for(&out.models, default.model.as_deref());
        }
    }
    out
}

// --- Codex ------------------------------------------------------------------

fn codex_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![
        roots.codex.join("models_cache.json"),
        roots.codex.join("config.toml"),
        roots.cache_path.clone(),
    ]
}

fn codex_row_efforts(row: &Value) -> Option<Vec<String>> {
    let items = row
        .get("supported_reasoning_levels")
        .or_else(|| row.get("reasoning_levels"))
        .and_then(Value::as_array)?;
    let mut levels = Vec::new();
    for item in items {
        let raw = item
            .as_str()
            .or_else(|| item.get("effort").and_then(Value::as_str))
            .or_else(|| item.get("level").and_then(Value::as_str));
        if let Some(level) = nonblank(raw).map(|s| s.to_ascii_lowercase()) {
            if !levels.iter().any(|existing| existing == &level) {
                levels.push(level);
            }
        }
    }
    if levels.is_empty() {
        None
    } else {
        Some(levels)
    }
}

/// Infer Codex's configured non-default upstream route from `config.toml`
/// (`model_provider = "azure"` or `[model_providers.<name>] base_url = ...`).
fn codex_upstream_route(toml_text: &str) -> Option<String> {
    let provider_name = toml_top_level_string(toml_text, "model_provider")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let section_name = provider_name.as_deref().unwrap_or("openai");
    let section = format!("[model_providers.{section_name}]");
    if let Some(base_url) = toml_section_string(toml_text, &section, "base_url") {
        let low = base_url.to_ascii_lowercase();
        if low.contains("openrouter.ai") {
            return Some("openrouter".to_string());
        }
        if low.contains("openai.azure.com") || low.contains(".azure.com") {
            return Some("azure".to_string());
        }
        if low.contains("11434") || low.contains("ollama") {
            return Some("ollama".to_string());
        }
    }
    match provider_name.as_deref() {
        None | Some("openai") => None,
        Some(other) => Some(other.to_string()),
    }
}

/// `models_cache.json` is the account's model list Codex fetches for its own
/// `/model` menu, per client version; `visibility: "hide"` rows are ones the
/// menu leaves out.
fn read_codex(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let cached = cached_entry(roots, "codex");
    if let Some(ref c) = cached {
        out.cli_version = c.cli_version.clone();
    }
    let toml_text = std::fs::read_to_string(roots.codex.join("config.toml")).ok();
    let configured_model = toml_text
        .as_deref()
        .and_then(|text| toml_top_level_string(text, "model"));
    let configured_effort = toml_text
        .as_deref()
        .and_then(|text| toml_top_level_string(text, "model_reasoning_effort"))
        .map(|value| value.to_ascii_lowercase());
    let configured_upstream = toml_text.as_deref().and_then(codex_upstream_route);
    if configured_model.is_some() || configured_effort.is_some() || configured_upstream.is_some() {
        out.default = Some(DefaultModel {
            model: configured_model,
            label: None,
            upstream_provider: configured_upstream.clone(),
            effort: configured_effort,
        });
    }
    let cache = read_json(&roots.codex.join("models_cache.json"));
    if let Some(cache_val) = cache.as_ref() {
        if out.cli_version.is_none() {
            out.cli_version = string_at(cache_val, &["client_version"]);
        }
        out.fetched_at = string_at(cache_val, &["fetched_at"]);
    }
    let mut rows: Vec<&Value> = cache
        .as_ref()
        .and_then(|cache| cache.get("models"))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().collect())
        .unwrap_or_default();
    rows.retain(|row| row.get("visibility").and_then(Value::as_str) != Some("hide"));
    rows.sort_by_key(|row| {
        row.get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    let mut primary_assigned = 0usize;
    for row in rows {
        if let Some(slug) = row.get("slug").and_then(Value::as_str) {
            let efforts = codex_row_efforts(row);
            let default_effort = row
                .get("default_reasoning_level")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            let upgrade = row.get("upgrade").filter(|v| !v.is_null());
            let has_retirement = upgrade
                .and_then(|u| u.get("retirement_at"))
                .and_then(Value::as_str)
                .is_some();
            let tier = if has_retirement {
                Some("deprecated".to_string())
            } else if upgrade.is_none() && primary_assigned < CODEX_PRIMARY_COUNT {
                primary_assigned += 1;
                Some("primary".to_string())
            } else {
                Some("legacy".to_string())
            };
            let first_seen_at = cached
                .as_ref()
                .and_then(|c| c.first_seen.get(&slug.to_ascii_lowercase()).cloned());
            out.push_choice(ModelChoice {
                model: slug.to_string(),
                label: nonblank(row.get("display_name").and_then(Value::as_str)),
                upstream_provider: configured_upstream.clone(),
                efforts,
                default_effort,
                tier,
                description: nonblank(row.get("description").and_then(Value::as_str)),
                min_cli_version: None,
                first_seen_at,
            });
        }
    }
    if let Some(default) = out.default.as_mut() {
        default.label = label_for(&out.models, default.model.as_deref());
    }
    out
}

// --- Cursor -----------------------------------------------------------------

fn cursor_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![
        roots.cursor.join("cli-config.json"),
        roots.cache_path.clone(),
    ]
}

/// `cli-config.json` holds the model `/model` last chose (the CLI's default)
/// and the ids picked before it, newest first. Live `cursor-agent models`
/// results cached in `provider-models-cache.json` extend it with the full
/// account catalog.
fn read_cursor(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let config = read_json(&roots.cursor.join("cli-config.json"));
    if let Some(config) = config.as_ref() {
        let current = string_at(config, &["model", "modelId"]);
        let current_label = string_at(config, &["model", "displayName"]);
        if let Some(model) = current.as_deref() {
            out.push(model, current_label.as_deref());
        }
        for id in config
            .get("modelSelectionHistory")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| *id != "default")
        {
            out.push(id, None);
        }
        if current.is_some() {
            out.default = Some(DefaultModel {
                model: current,
                label: current_label,
                upstream_provider: None,
                effort: None,
            });
        }
    }
    if let Some(cached) = cached_entry(roots, "cursor") {
        overlay_cached_models(&mut out, &cached);
    }
    out
}

// --- Antigravity ------------------------------------------------------------

fn antigravity_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![
        roots.antigravity.join("settings.json"),
        roots.cache_path.clone(),
    ]
}

fn parse_parenthesized_effort(label: &str) -> Option<String> {
    let trimmed = label.trim();
    let inner = trimmed.strip_suffix(')')?.rsplit_once('(')?.1.trim();
    let lowered = inner.to_ascii_lowercase();
    match lowered.as_str() {
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => Some(lowered),
        _ => None,
    }
}

/// agy stores its default as a display name ("Gemini 4 Neon (High)").
fn antigravity_model_setting(roots: &Roots) -> Option<String> {
    read_json(&roots.antigravity.join("settings.json"))
        .and_then(|settings| string_at(&settings, &["model"]))
}

/// The default's id comes from agy itself (`ReportedDefault`), because agy
/// renames models without rewriting the saved setting. Until agy has reported
/// one for this setting, only a listed model of exactly that name will do.
/// Live sendable models come from `agy models` and the same ACP capture.
fn read_antigravity(roots: &Roots) -> ProviderModels {
    let setting = antigravity_model_setting(roots);
    let mut out = ProviderModels::default();
    let mut reported = None;
    if let Some(cached) = cached_entry(roots, "antigravity") {
        overlay_cached_models(&mut out, &cached);
        reported = cached.reported_default;
    }
    let model = reported
        .filter(|reported| reported.setting == setting)
        .map(|reported| reported.model)
        .or_else(|| {
            out.models
                .iter()
                .find(|row| row.label.is_some() && row.label == setting)
                .map(|row| row.model.clone())
        });
    if let Some(label) = label_for(&out.models, model.as_deref()).or(setting) {
        out.default = Some(DefaultModel {
            model,
            effort: parse_parenthesized_effort(&label),
            label: Some(label),
            upstream_provider: None,
        });
    }
    out
}

// --- OpenCode ---------------------------------------------------------------

fn opencode_config_paths(roots: &Roots) -> Vec<PathBuf> {
    ["opencode.json", "opencode.jsonc", "config.json"]
        .iter()
        .map(|name| roots.opencode_config.join(name))
        .collect()
}

fn opencode_inputs(roots: &Roots) -> Vec<PathBuf> {
    let mut paths = opencode_config_paths(roots);
    paths.extend([
        roots.opencode_state.join("model.json"),
        roots.opencode_data.join("auth.json"),
        roots.opencode_cache.join("models.json"),
        roots.cache_path.clone(),
    ]);
    paths
}

/// OpenCode ids are `provider/model`. Rows are the user's favorites and recent
/// picks (`state/model.json`, what its TUI lists first), then the newest
/// models of each provider the user signed in to or configured, from the
/// models.dev catalog OpenCode caches. The full catalog spans hundreds of
/// providers, so an unconfigured provider never appears.
fn read_opencode(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let cached = cached_entry(roots, "opencode");
    if let Some(ref c) = cached {
        out.cli_version = c.cli_version.clone();
    }
    let configs: Vec<Value> = opencode_config_paths(roots)
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str(&strip_json_comments(&text)).ok())
        .collect();
    let catalog_path = roots.opencode_cache.join("models.json");
    if let Ok(meta) = std::fs::metadata(&catalog_path) {
        if let Ok(modified) = meta.modified() {
            let dt: DateTime<Utc> = modified.into();
            out.fetched_at = Some(dt.to_rfc3339());
        }
    }
    let catalog = read_json(&catalog_path);
    let catalog_name = |id: &str| -> Option<String> {
        let (provider, model) = id.split_once('/')?;
        string_at(catalog.as_ref()?, &[provider, "models", model, "name"])
    };
    let configured_variants = |id: &str| -> Option<Vec<String>> {
        let (provider, model) = id.split_once('/')?;
        for config in &configs {
            if let Some(variants) = config
                .get("provider")
                .and_then(|v| v.get(provider))
                .and_then(|v| v.get("models"))
                .and_then(|v| v.get(model))
                .and_then(|v| v.get("variants"))
                .and_then(Value::as_object)
            {
                let mut keys: Vec<String> = variants.keys().cloned().collect();
                keys.sort();
                if !keys.is_empty() {
                    return Some(keys);
                }
            }
        }
        None
    };

    let configured_default = configs
        .iter()
        .find_map(|config| string_at(config, &["model"]));
    if let Some(model) = configured_default.as_deref() {
        let upstream = model.split_once('/').map(|(p, _)| p);
        out.push_choice(ModelChoice {
            model: model.to_string(),
            label: catalog_name(model),
            upstream_provider: upstream.map(str::to_string),
            efforts: configured_variants(model),
            default_effort: None,
            tier: Some("primary".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
    }
    let state = read_json(&roots.opencode_state.join("model.json"));
    for key in ["favorite", "recent"] {
        for entry in state
            .as_ref()
            .and_then(|s| s.get(key))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(provider), Some(model)) = (
                entry.get("providerID").and_then(Value::as_str),
                entry.get("modelID").and_then(Value::as_str),
            ) else {
                continue;
            };
            let id = format!("{provider}/{model}");
            out.push_choice(ModelChoice {
                model: id.clone(),
                label: catalog_name(&id),
                upstream_provider: Some(provider.to_string()),
                efforts: configured_variants(&id),
                default_effort: None,
                tier: Some("primary".to_string()),
                description: None,
                min_cli_version: None,
                first_seen_at: None,
            });
        }
    }

    let mut providers: Vec<String> = read_json(&roots.opencode_data.join("auth.json"))
        .and_then(|auth| auth.as_object().map(|auth| auth.keys().cloned().collect()))
        .unwrap_or_default();
    for config in &configs {
        if let Some(custom) = config.get("provider").and_then(Value::as_object) {
            providers.extend(custom.keys().cloned());
        }
    }
    let mut seen = HashSet::new();
    providers.retain(|provider| seen.insert(provider.clone()));
    for provider in providers {
        let Some(models) = catalog
            .as_ref()
            .and_then(|catalog| catalog.get(&provider))
            .and_then(|entry| entry.get("models"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let mut rows: Vec<(&String, &Value)> = models
            .iter()
            .filter(|(_, row)| row.get("status").and_then(Value::as_str) != Some("deprecated"))
            .collect();
        rows.sort_by(|a, b| {
            let date = |row: &Value| {
                row.get("release_date")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            date(b.1).cmp(&date(a.1)).then_with(|| a.0.cmp(b.0))
        });
        for (idx, (model, row)) in rows.into_iter().take(OPENCODE_PER_PROVIDER_CAP).enumerate() {
            let id = format!("{provider}/{model}");
            let tier = if idx < OPENCODE_PRIMARY_PER_PROVIDER {
                Some("primary".to_string())
            } else {
                Some("legacy".to_string())
            };
            let first_seen_at = cached
                .as_ref()
                .and_then(|c| c.first_seen.get(&id.to_ascii_lowercase()).cloned());
            out.push_choice(ModelChoice {
                model: id.clone(),
                label: nonblank(row.get("name").and_then(Value::as_str)),
                upstream_provider: Some(provider.clone()),
                efforts: configured_variants(&id),
                default_effort: None,
                tier,
                description: None,
                min_cli_version: None,
                first_seen_at,
            });
        }
    }
    if let Some(model) = configured_default {
        let upstream = model.split_once('/').map(|(p, _)| p.to_string());
        out.default = Some(DefaultModel {
            label: catalog_name(&model),
            model: Some(model),
            upstream_provider: upstream,
            effort: None,
        });
    }
    out
}

// --- Pi and OMP -------------------------------------------------------------

fn pi_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.pi.join("settings.json"), roots.cache_path.clone()]
}

/// Pi stores `defaultProvider`, `defaultModel`, and `defaultThinkingLevel` in
/// `settings.json`. Console launch (`pi_print`) splits `provider/model` back
/// into `--provider` and `--model`. Cached `pi --list-models` rows extend it
/// with every available model on the machine.
fn read_pi(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let settings = read_json(&roots.pi.join("settings.json"));
    let model = settings
        .as_ref()
        .and_then(|s| string_at(s, &["defaultModel"]));
    let provider = settings
        .as_ref()
        .and_then(|s| string_at(s, &["defaultProvider"]));
    let thinking = settings
        .as_ref()
        .and_then(|s| string_at(s, &["defaultThinkingLevel"]))
        .map(|s| s.to_ascii_lowercase());
    let pi_efforts: Vec<String> = PI_EFFORTS.iter().map(|s| (*s).to_string()).collect();
    if let Some(model) = model {
        let combined = match provider.as_deref() {
            Some(p) if !model.starts_with(&format!("{p}/")) => format!("{p}/{model}"),
            _ => model.clone(),
        };
        out.push_choice(ModelChoice {
            model: combined.clone(),
            label: None,
            upstream_provider: provider.clone(),
            efforts: Some(pi_efforts),
            default_effort: thinking.clone(),
            tier: Some("primary".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        out.default = Some(DefaultModel {
            model: Some(combined),
            label: None,
            upstream_provider: provider,
            effort: thinking,
        });
    } else if thinking.is_some() || provider.is_some() {
        out.default = Some(DefaultModel {
            model: None,
            label: None,
            upstream_provider: provider,
            effort: thinking,
        });
    }
    if let Some(cached) = cached_entry(roots, "pi") {
        overlay_cached_models(&mut out, &cached);
    }
    out
}

fn omp_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.omp.join("config.yml"), roots.cache_path.clone()]
}

/// Split an OMP role spec like `cursor/gemini-4-neon:high` into
/// `(wire_model, upstream_provider, effort)`.
fn split_omp_model_spec(raw: &str) -> (String, Option<String>, Option<String>) {
    let trimmed = raw.trim();
    let (base, effort) = match trimmed.rsplit_once(':') {
        Some((prefix, suffix))
            if matches!(
                suffix.to_ascii_lowercase().as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "auto"
            ) =>
        {
            (prefix.trim(), Some(suffix.to_ascii_lowercase()))
        }
        _ => (trimmed, None),
    };
    let upstream = base
        .split_once('/')
        .map(|(p, _)| p.trim().to_string())
        .filter(|p| !p.is_empty());
    (base.to_string(), upstream, effort)
}

/// All `child: value` entries under a top-level YAML mapping, preserving order.
fn yaml_nested_entries(text: &str, parent: &str) -> Vec<(String, String)> {
    let mut inside = false;
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            let header = line.split(" #").next().unwrap_or(line).trim_end();
            inside = header == format!("{parent}:");
            continue;
        }
        if inside {
            if let Some((name, value)) = line.trim().split_once(':') {
                if let Some(val) = unquote(value.split(" #").next().unwrap_or(value)) {
                    entries.push((name.trim().to_string(), val));
                }
            }
        }
    }
    entries
}

/// OMP's roles in `config.yml` are written as `provider/model[:thinking]`.
/// Emit `default` as a structured `DefaultModel`, list every configured role
/// model as `primary`, and overlay the cached live `omp models --json` catalog.
fn read_omp(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    if let Ok(text) = std::fs::read_to_string(roots.omp.join("config.yml")) {
        let entries = yaml_nested_entries(&text, "modelRoles");
        let omp_efforts: Vec<String> = OMP_EFFORTS.iter().map(|s| (*s).to_string()).collect();
        if let Some((_, raw_default)) = entries.iter().find(|(k, _)| k == "default") {
            let (wire_model, upstream, effort) = split_omp_model_spec(raw_default);
            if !wire_model.is_empty() {
                out.push_choice(ModelChoice {
                    model: wire_model.clone(),
                    label: None,
                    upstream_provider: upstream.clone(),
                    efforts: Some(omp_efforts.clone()),
                    default_effort: effort.clone(),
                    tier: Some("primary".to_string()),
                    description: None,
                    min_cli_version: None,
                    first_seen_at: None,
                });
                out.default = Some(DefaultModel {
                    model: Some(wire_model),
                    label: None,
                    upstream_provider: upstream,
                    effort,
                });
            }
        }
        for (role, raw_value) in entries {
            if role == "default" {
                continue;
            }
            let (wire_model, upstream, effort) = split_omp_model_spec(&raw_value);
            if !wire_model.is_empty() {
                out.push_choice(ModelChoice {
                    model: wire_model,
                    label: None,
                    upstream_provider: upstream,
                    efforts: Some(omp_efforts.clone()),
                    default_effort: effort,
                    tier: Some("primary".to_string()),
                    description: None,
                    min_cli_version: None,
                    first_seen_at: None,
                });
            }
        }
    }
    if let Some(cached) = cached_entry(roots, "omp") {
        overlay_cached_models(&mut out, &cached);
    }
    out
}

// --- Helpers ----------------------------------------------------------------

fn nonblank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn truncate_description(value: Option<&str>) -> Option<String> {
    let cleaned: String = value?.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= 140 {
        return Some(cleaned);
    }
    let truncated: String = cleaned.chars().take(139).collect();
    Some(format!("{}…", truncated.trim_end()))
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn string_at(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(key)?;
    }
    nonblank(current.as_str())
}

fn label_for(models: &[ModelChoice], model: Option<&str>) -> Option<String> {
    let model = model?;
    models
        .iter()
        .find(|row| row.model.eq_ignore_ascii_case(model))
        .and_then(|row| row.label.clone())
}

fn unquote(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let inner = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            raw.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(raw);
    nonblank(Some(inner))
}

/// A top-level `key = "value"` from TOML, before the first table header.
fn toml_top_level_string(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            return None;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            let value = value.split(" #").next().unwrap_or(value);
            return unquote(value);
        }
    }
    None
}

/// A `key = "value"` inside a specific TOML `[section]` header.
fn toml_section_string(text: &str, section_header: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = line.split(" #").next().unwrap_or(line).trim();
            inside = header.eq_ignore_ascii_case(section_header);
            continue;
        }
        if inside {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            if name.trim() == key {
                let value = value.split(" #").next().unwrap_or(value);
                return unquote(value);
            }
        }
    }
    None
}

/// JSONC to JSON: drop `//` and `/* */` comments outside strings.
fn strip_json_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(base: &Path) -> Roots {
        Roots {
            claude: base.join("claude"),
            codex: base.join("codex"),
            cursor: base.join("cursor"),
            antigravity: base.join("agy"),
            opencode_config: base.join("oc-config"),
            opencode_data: base.join("oc-data"),
            opencode_state: base.join("oc-state"),
            opencode_cache: base.join("oc-cache"),
            pi: base.join("pi"),
            omp: base.join("omp"),
            cache_path: base.join("provider-models-cache.json"),
        }
    }

    fn write(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn ids(models: &ProviderModels) -> Vec<&str> {
        models.models.iter().map(|row| row.model.as_str()).collect()
    }

    #[test]
    fn nothing_on_disk_reports_only_claudes_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = snapshot(&roots(dir.path()));
        let providers: Vec<&String> = snapshot.as_object().unwrap().keys().collect();
        assert_eq!(providers, vec!["claude"]);
        let models = snapshot["claude"]["models"].as_array().unwrap();
        let names: Vec<&str> = models
            .iter()
            .map(|row| row["model"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["opus", "sonnet", "haiku"]);
        assert_eq!(
            models[0]["efforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert!(models[0].get("default_effort").is_none());
    }

    #[test]
    fn claude_default_comes_from_settings_and_reads_live_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.claude.join("settings.json"),
            r#"{"model": "claude-opus-5-5", "effortLevel": "xhigh", "env": {}}"#,
        );
        write(
            r.claude
                .join("cache")
                .join("model-catalog")
                .join("acct-cc.json"),
            &json!({
                "version": 2,
                "fetchedAt": 1797697954685i64,
                "catalog": {
                    "config": {
                        "models": [
                            {
                                "id": "claude-opus-5-5",
                                "name": "Opus 5.5",
                                "description": "For complex work",
                                "section": "main",
                                "min_claude_code_version": "2.1.280",
                                "runtime": {
                                    "effort_levels": ["low", "medium", "high", "xhigh", "max"],
                                    "default_effort": "medium"
                                }
                            },
                            {
                                "id": "claude-fable-5-2",
                                "name": "Fable 5.2",
                                "section": "main",
                                "min_claude_code_version": "2.1.290",
                                "runtime": {
                                    "effort_levels": ["low", "medium", "high", "xhigh", "max"],
                                    "default_effort": "medium"
                                }
                            },
                            {
                                "id": "claude-opus-4-6",
                                "name": "Opus 4.6",
                                "section": "overflow",
                                "runtime": {"effort_levels": ["low", "medium", "high"], "default_effort": "high"}
                            },
                            {
                                "id": "claude-sonnet-4-6",
                                "name": "Sonnet 4.6",
                                "section": "deprecated"
                            }
                        ]
                    }
                }
            })
            .to_string(),
        );
        let models = read_claude(&r);
        let default = models.default.as_ref().unwrap();
        assert_eq!(default.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(default.label.as_deref(), Some("Opus 5.5"));
        assert_eq!(default.effort.as_deref(), Some("xhigh"));
        assert_eq!(
            ids(&models),
            vec![
                "claude-opus-5-5",
                "claude-fable-5-2",
                "claude-opus-4-6",
                "claude-sonnet-4-6"
            ]
        );
        assert_eq!(models.models[0].tier.as_deref(), Some("primary"));
        assert_eq!(models.models[1].min_cli_version.as_deref(), Some("2.1.290"));
        assert_eq!(models.models[2].tier.as_deref(), Some("legacy"));
        assert_eq!(models.models[3].tier.as_deref(), Some("deprecated"));
        assert!(models.fetched_at.is_some());
    }

    #[test]
    fn codex_lists_visible_cache_rows_in_priority_order_with_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.codex.join("models_cache.json"),
            &json!({
                "client_version": "0.179.0",
                "fetched_at": "2026-12-19T16:29:37Z",
                "models": [
                    {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1-Sol", "visibility": "list", "priority": 5},
                    {"slug": "gpt-reserve", "display_name": "Reserve", "visibility": "hide", "priority": 4},
                    {
                        "slug": "gpt-6.3-astra",
                        "display_name": "GPT-6.3-Astra",
                        "description": "Most capable model",
                        "visibility": "list",
                        "priority": 1,
                        "default_reasoning_level": "medium",
                        "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "xhigh"}]
                    },
                    {
                        "slug": "gpt-5.6-luna",
                        "display_name": "GPT-5.6-Luna",
                        "visibility": "list",
                        "priority": 12,
                        "upgrade": {"model": "gpt-6.3-astra", "retirement_at": "2026-12-23T20:00:00Z"}
                    }
                ]
            })
            .to_string(),
        );
        write(
            r.codex.join("config.toml"),
            "model = 'gpt-5.6-luna'\nmodel_reasoning_effort = 'xhigh'\n[profiles.x]\nmodel = 'other'\n",
        );
        let models = read_codex(&r);
        assert_eq!(
            ids(&models),
            vec!["gpt-6.3-astra", "gpt-6.1-sol", "gpt-5.6-luna"]
        );
        assert_eq!(models.cli_version.as_deref(), Some("0.179.0"));
        assert_eq!(models.models[0].tier.as_deref(), Some("primary"));
        assert_eq!(models.models[2].tier.as_deref(), Some("deprecated"));
        assert_eq!(
            models.models[0].efforts.as_deref(),
            Some(
                [
                    "low".to_string(),
                    "medium".to_string(),
                    "high".to_string(),
                    "xhigh".to_string()
                ]
                .as_slice()
            )
        );
        assert_eq!(models.models[0].default_effort.as_deref(), Some("medium"));
        assert_eq!(
            models.default,
            Some(DefaultModel {
                model: Some("gpt-5.6-luna".into()),
                label: Some("GPT-5.6-Luna".into()),
                upstream_provider: None,
                effort: Some("xhigh".into()),
            })
        );
    }

    #[test]
    fn codex_with_a_corrupt_cache_reports_only_its_default() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(r.codex.join("models_cache.json"), "{not json");
        write(
            r.codex.join("config.toml"),
            "[profiles.x]\nmodel = 'other'\n",
        );
        assert!(read_codex(&r).is_empty());
    }

    #[test]
    fn cursor_lists_current_model_then_history() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.cursor.join("cli-config.json"),
            &json!({
                "model": {"modelId": "kimi-k3", "displayName": "Kimi K3 Max"},
                "modelSelectionHistory": ["kimi-k3", "grok-4.7", "default", "composer-2.5"]
            })
            .to_string(),
        );
        let models = read_cursor(&r);
        assert_eq!(ids(&models), vec!["kimi-k3", "grok-4.7", "composer-2.5"]);
        assert_eq!(models.models[0].label.as_deref(), Some("Kimi K3 Max"));
        assert_eq!(
            models.default,
            Some(DefaultModel {
                model: Some("kimi-k3".into()),
                label: Some("Kimi K3 Max".into()),
                upstream_provider: None,
                effort: None,
            })
        );
    }

    #[test]
    fn disk_cache_tracks_newly_discovered_models_after_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        let t0 = DateTime::parse_from_rfc3339("2026-12-18T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let initial = vec![ModelChoice {
            model: "gemini-4-neon-high".into(),
            label: Some("Gemini Neon (High)".into()),
            upstream_provider: None,
            efforts: None,
            default_effort: None,
            tier: Some("primary".into()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        }];
        let added0 = update_cached_provider_catalog(
            &r.cache_path,
            "antigravity",
            Some("1.6.0".into()),
            Some(initial.clone()),
            None,
            t0,
        )
        .unwrap();
        assert!(
            added0.is_empty(),
            "baseline seed must not badge every existing model as new"
        );

        let mut next = initial;
        next.push(ModelChoice {
            model: "gemini-helium-high".into(),
            label: Some("Gemini Helium (High)".into()),
            upstream_provider: None,
            efforts: None,
            default_effort: None,
            tier: Some("primary".into()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        let added1 = update_cached_provider_catalog(
            &r.cache_path,
            "antigravity",
            Some("1.6.1".into()),
            Some(next),
            None,
            t1,
        )
        .unwrap();
        assert_eq!(added1, vec!["gemini-helium-high"]);

        let agy = read_antigravity(&r);
        assert_eq!(agy.cli_version.as_deref(), Some("1.6.1"));
        assert_eq!(ids(&agy), vec!["gemini-4-neon-high", "gemini-helium-high"]);
        assert!(agy.models[0].first_seen_at.is_none());
        assert_eq!(
            agy.models[1].first_seen_at.as_deref(),
            Some("2026-12-19T12:00:00+00:00")
        );
    }

    #[test]
    fn opencode_lists_picks_then_signed_in_providers_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.opencode_config.join("opencode.jsonc"),
            "{\n  // the default\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"model\": \"go/b\" /* pinned */\n}\n",
        );
        write(
            r.opencode_state.join("model.json"),
            &json!({"recent": [{"providerID": "openrouter", "modelID": "z-ai/glm-5.2"}], "favorite": []}).to_string(),
        );
        write(
            r.opencode_data.join("auth.json"),
            &json!({"go": {"type": "api"}}).to_string(),
        );
        write(
            r.opencode_cache.join("models.json"),
            &json!({
                "go": {"models": {
                    "a": {"name": "A", "release_date": "2026-10-01"},
                    "b": {"name": "B", "release_date": "2026-11-01"},
                    "c": {"name": "C", "release_date": "2026-12-01", "status": "deprecated"}
                }},
                "unconfigured": {"models": {"x": {"name": "X", "release_date": "2026-12-05"}}}
            })
            .to_string(),
        );
        let models = read_opencode(&r);
        assert_eq!(
            ids(&models),
            vec!["go/b", "openrouter/z-ai/glm-5.2", "go/a"]
        );
        assert_eq!(models.models[0].label.as_deref(), Some("B"));
        assert_eq!(models.models[0].upstream_provider.as_deref(), Some("go"));
        assert_eq!(
            models.default,
            Some(DefaultModel {
                model: Some("go/b".into()),
                label: Some("B".into()),
                upstream_provider: Some("go".into()),
                effort: None,
            })
        );
    }

    #[test]
    fn structured_defaults_for_antigravity_pi_and_omp() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.antigravity.join("settings.json"),
            r#"{"model": "Gemini 4 Neon (High)"}"#,
        );
        write(
            r.pi.join("settings.json"),
            r#"{"defaultProvider": "openrouter", "defaultModel": "deepseek/deepseek-v4-flash", "defaultThinkingLevel": "high"}"#,
        );
        write(
            r.omp.join("config.yml"),
            "# comment\nmodelRoles:\n  deepseek: opencode-go/x\n  default: cursor/gemini-4-neon:high\nretry:\n  default: nope\n",
        );
        let agy = read_antigravity(&r);
        let agy_def = agy.default.unwrap();
        assert_eq!(agy_def.model, None);
        assert_eq!(agy_def.label.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(agy_def.effort.as_deref(), Some("high"));

        let pi = read_pi(&r);
        let pi_def = pi.default.as_ref().unwrap();
        assert_eq!(
            pi_def.model.as_deref(),
            Some("openrouter/deepseek/deepseek-v4-flash")
        );
        assert_eq!(pi_def.upstream_provider.as_deref(), Some("openrouter"));
        assert_eq!(pi_def.effort.as_deref(), Some("high"));
        assert_eq!(ids(&pi), vec!["openrouter/deepseek/deepseek-v4-flash"]);

        let omp = read_omp(&r);
        let omp_def = omp.default.as_ref().unwrap();
        assert_eq!(omp_def.model.as_deref(), Some("cursor/gemini-4-neon"));
        assert_eq!(omp_def.upstream_provider.as_deref(), Some("cursor"));
        assert_eq!(omp_def.effort.as_deref(), Some("high"));
        assert_eq!(ids(&omp), vec!["cursor/gemini-4-neon", "opencode-go/x"]);
    }

    #[test]
    fn snapshot_rereads_a_provider_only_when_its_files_change() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        let config = r.cursor.join("cli-config.json");
        write(config.clone(), r#"{"model": {"modelId": "one"}}"#);
        assert_eq!(snapshot(&r)["cursor"]["default"]["model"], "one");
        write(
            config,
            r#"{"model": {"modelId": "three"}, "modelSelectionHistory": ["two"]}"#,
        );
        let after = snapshot(&r);
        assert_eq!(after["cursor"]["default"]["model"], "three");
        assert_eq!(
            after["cursor"]["models"],
            json!([{"model": "three"}, {"model": "two"}])
        );
    }

    #[test]
    fn claude_and_codex_non_default_routes_and_omp_inline_comment() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.claude.join("settings.json"),
            r#"{"model": "us.anthropic.claude-opus-5-5", "env": {"CLAUDE_CODE_USE_BEDROCK": "1"}}"#,
        );
        let claude = read_claude(&r);
        assert_eq!(
            claude
                .default
                .as_ref()
                .and_then(|d| d.upstream_provider.as_deref()),
            Some("bedrock")
        );
        assert_eq!(
            claude.models[0].upstream_provider.as_deref(),
            Some("bedrock")
        );
        assert!(claude.models[0].default_effort.is_none());

        write(
            r.codex.join("config.toml"),
            "model = 'gpt-6.2-sol'\nmodel_provider = 'my_or'\n[model_providers.my_or]\nbase_url = 'https://openrouter.ai/api/v1'\n",
        );
        write(
            r.codex.join("models_cache.json"),
            &json!({"models": [{"slug": "gpt-6.2-sol", "visibility": "list", "priority": 1}]})
                .to_string(),
        );
        let codex = read_codex(&r);
        assert_eq!(
            codex
                .default
                .as_ref()
                .and_then(|d| d.upstream_provider.as_deref()),
            Some("openrouter")
        );
        assert_eq!(
            codex.models[0].upstream_provider.as_deref(),
            Some("openrouter")
        );

        write(
            r.omp.join("config.yml"),
            "modelRoles: # configured roles\n  default: cursor/gemini-4-neon:high\n",
        );
        let omp = read_omp(&r);
        assert_eq!(ids(&omp), vec!["cursor/gemini-4-neon"]);

        // Two distinct Roots in the same process never leak memoized entries.
        let dir2 = tempfile::tempdir().unwrap();
        let r2 = roots(dir2.path());
        write(
            r2.cursor.join("cli-config.json"),
            r#"{"model": {"modelId": "other-root-model"}}"#,
        );
        write(
            r.cursor.join("cli-config.json"),
            r#"{"model": {"modelId": "first-root-model"}}"#,
        );
        assert_eq!(
            snapshot(&r)["cursor"]["default"]["model"],
            "first-root-model"
        );
        assert_eq!(
            snapshot(&r2)["cursor"]["default"]["model"],
            "other-root-model"
        );
        assert_eq!(
            snapshot(&r)["cursor"]["default"]["model"],
            "first-root-model"
        );
    }

    #[test]
    fn parses_antigravity_acp_session_models_payload() {
        let payload = json!({
            "sessionId": "2f765b05-fdbd-4c1b-9b78-3a912dd3663e",
            "models": {
                "availableModels": [
                    {"modelId": "gemini-4-neon-high", "name": "Gemini Neon (High)"},
                    {"modelId": "gemini-helium-high", "name": "Gemini Helium (High)"}
                ]
            }
        });
        let parsed = parse_antigravity_acp_models(&payload);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].model, "gemini-helium-high");
        assert_eq!(parsed[1].label.as_deref(), Some("Gemini Helium (High)"));
        assert_eq!(parsed[1].tier.as_deref(), Some("primary"));
    }

    #[test]
    fn antigravity_default_keeps_its_id_when_agy_renames_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        let settings = r.antigravity.join("settings.json");
        let default = |r: &Roots| read_antigravity(r).default.unwrap();
        let record = |name: &str| {
            let session = json!({"models": {
                "currentModelId": "gemini-4-neon-high",
                "availableModels": [
                    {"modelId": "gemini-4-neon-high", "name": name},
                    {"modelId": "gemini-helium-low", "name": "Gemini Helium (Low)"}
                ]
            }});
            update_cached_provider_catalog(
                &r.cache_path,
                "antigravity",
                None,
                Some(parse_antigravity_acp_models(&session)),
                parse_antigravity_acp_default(&session, antigravity_model_setting(&r)),
                Utc::now(),
            )
            .unwrap();
        };

        write(settings.clone(), r#"{"model": "Gemini 4 Neon (High)"}"#);
        record("Gemini Neon (High)");
        let renamed = default(&r);
        assert_eq!(renamed.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(renamed.label.as_deref(), Some("Gemini Neon (High)"));
        assert_eq!(renamed.effort.as_deref(), Some("high"));

        // A catalog refresh (`agy models`) names no default and must not drop it.
        update_cached_provider_catalog(&r.cache_path, "antigravity", None, None, None, Utc::now())
            .unwrap();
        assert_eq!(default(&r).model.as_deref(), Some("gemini-4-neon-high"));

        // A new setting retires the reported id at once.
        write(settings.clone(), r#"{"model": "Gemini Helium (Low)"}"#);
        assert_eq!(default(&r).model.as_deref(), Some("gemini-helium-low"));
        write(settings, r#"{"model": "Gemini Unlisted (High)"}"#);
        let unlisted = default(&r);
        assert_eq!(unlisted.model, None);
        assert_eq!(unlisted.label.as_deref(), Some("Gemini Unlisted (High)"));
    }

    #[test]
    fn real_machine_files_parse_when_present() {
        // Smoke check against this machine's own provider files; asserts only
        // that reading never panics and stays within the frame cap.
        let snapshot = snapshot(&Roots::from_env());
        for (_, models) in snapshot.as_object().unwrap() {
            assert!(models["models"].as_array().unwrap().len() <= MAX_MODELS);
        }
    }
}
