//! What each provider CLI on this machine would run, read from the files the
//! CLI itself keeps: its configured default model and the models it offers.
//!
//! One reader per provider, all returning [`ProviderModels`]. Readers only
//! read files: no subprocess, no network. A missing or unreadable file means
//! "this provider reported nothing", never an error. The Runtime Host merges
//! this with Longhouse's own history into the launch picker.
//!
//! Two rules keep the picker honest:
//! - A row in `models` is an id the provider's launch path accepts as-is.
//! - `default` names what the CLI runs when Longhouse sends no model. Its
//!   `model` is set only when that name is itself a sendable id; otherwise the
//!   default is a label only (Antigravity stores a display name, Pi and OMP
//!   store provider-qualified names their launch paths take differently).

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// Enough for a full Codex menu and a long Cursor history; a cap keeps one
/// OpenCode account with every provider signed in from flooding the frame.
const MAX_MODELS: usize = 40;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ProviderModels {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<DefaultModel>,
    pub models: Vec<ModelChoice>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DefaultModel {
    /// The sendable id, when the CLI's config names one.
    pub model: Option<String>,
    /// What to show the reader; falls back to `model` on the server.
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelChoice {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl ProviderModels {
    fn is_empty(&self) -> bool {
        self.default.is_none() && self.models.is_empty()
    }

    /// Append a row unless its id is blank or already listed (case-insensitive).
    fn push(&mut self, model: &str, label: Option<&str>) {
        let model = model.trim();
        if model.is_empty() || self.models.len() >= MAX_MODELS {
            return;
        }
        if self
            .models
            .iter()
            .any(|row| row.model.eq_ignore_ascii_case(model))
        {
            return;
        }
        self.models.push(ModelChoice {
            model: model.to_string(),
            label: nonblank(label),
        });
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

/// Last result per provider, keyed by its input files' mtime and size: the
/// capabilities refresh runs every minute, and the OpenCode and Codex caches
/// are megabytes of JSON that rarely change.
static MEMO: Mutex<Option<HashMap<&'static str, (Fingerprint, ProviderModels)>>> = Mutex::new(None);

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
        let print = fingerprint(&(reader.inputs)(roots));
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

// --- Claude -----------------------------------------------------------------

/// Claude Code's stable aliases; each always resolves to the newest model of
/// that tier for the signed-in account, so they never go stale.
const CLAUDE_ALIASES: &[&str] = &["opus", "sonnet", "haiku"];

fn claude_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.claude.join("settings.json")]
}

fn read_claude(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let configured = read_json(&roots.claude.join("settings.json"))
        .and_then(|settings| string_at(&settings, &["model"]));
    if let Some(model) = configured {
        out.default = Some(DefaultModel {
            model: Some(model),
            label: None,
        });
    }
    for alias in CLAUDE_ALIASES {
        out.push(alias, None);
    }
    out
}

// --- Codex ------------------------------------------------------------------

fn codex_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![
        roots.codex.join("models_cache.json"),
        roots.codex.join("config.toml"),
    ]
}

/// `models_cache.json` is the account's model list Codex fetches for its own
/// `/model` menu, per client version; `visibility: "hide"` rows are ones the
/// menu leaves out.
fn read_codex(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    if let Some(model) = std::fs::read_to_string(roots.codex.join("config.toml"))
        .ok()
        .and_then(|text| toml_top_level_string(&text, "model"))
    {
        out.default = Some(DefaultModel {
            model: Some(model),
            label: None,
        });
    }
    let cache = read_json(&roots.codex.join("models_cache.json"));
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
    for row in rows {
        if let Some(slug) = row.get("slug").and_then(Value::as_str) {
            out.push(slug, row.get("display_name").and_then(Value::as_str));
        }
    }
    if let Some(default) = out.default.as_mut() {
        default.label = label_for(&out.models, default.model.as_deref());
    }
    out
}

// --- Cursor -----------------------------------------------------------------

fn cursor_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.cursor.join("cli-config.json")]
}

/// `cli-config.json` holds the model `/model` last chose (the CLI's default)
/// and the ids picked before it, newest first. Cursor keeps no full catalog on
/// disk; `default` in the history is the "let Cursor choose" entry.
fn read_cursor(roots: &Roots) -> ProviderModels {
    let mut out = ProviderModels::default();
    let Some(config) = read_json(&roots.cursor.join("cli-config.json")) else {
        return out;
    };
    let current = string_at(&config, &["model", "modelId"]);
    let current_label = string_at(&config, &["model", "displayName"]);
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
        });
    }
    out
}

// --- Antigravity ------------------------------------------------------------

fn antigravity_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.antigravity.join("settings.json")]
}

/// agy stores its default as a display name ("Gemini 4 Neon (High)"), not the
/// ACP model id, so it is a label only.
fn read_antigravity(roots: &Roots) -> ProviderModels {
    let label = read_json(&roots.antigravity.join("settings.json"))
        .and_then(|settings| string_at(&settings, &["model"]));
    ProviderModels {
        default: label.map(|label| DefaultModel {
            model: None,
            label: Some(label),
        }),
        models: Vec::new(),
    }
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
    let configs: Vec<Value> = opencode_config_paths(roots)
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str(&strip_json_comments(&text)).ok())
        .collect();
    let catalog = read_json(&roots.opencode_cache.join("models.json"));
    let catalog_name = |id: &str| -> Option<String> {
        let (provider, model) = id.split_once('/')?;
        string_at(catalog.as_ref()?, &[provider, "models", model, "name"])
    };

    let configured_default = configs
        .iter()
        .find_map(|config| string_at(config, &["model"]));
    if let Some(model) = configured_default.as_deref() {
        out.push(model, catalog_name(model).as_deref());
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
            out.push(&id, catalog_name(&id).as_deref());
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
        for (model, row) in rows.into_iter().take(12) {
            out.push(
                &format!("{provider}/{model}"),
                row.get("name").and_then(Value::as_str),
            );
        }
    }
    if let Some(model) = configured_default {
        out.default = Some(DefaultModel {
            label: catalog_name(&model),
            model: Some(model),
        });
    }
    out
}

// --- Pi and OMP -------------------------------------------------------------

fn pi_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.pi.join("settings.json")]
}

/// Pi takes its upstream provider separately from the model, so its default
/// (`defaultProvider` + `defaultModel`) is a label only.
fn read_pi(roots: &Roots) -> ProviderModels {
    let settings = read_json(&roots.pi.join("settings.json"));
    let model = settings
        .as_ref()
        .and_then(|s| string_at(s, &["defaultModel"]));
    let provider = settings
        .as_ref()
        .and_then(|s| string_at(s, &["defaultProvider"]));
    let label = match (model, provider) {
        (Some(model), Some(provider)) => Some(format!("{model} ({provider})")),
        (Some(model), None) => Some(model),
        _ => None,
    };
    ProviderModels {
        default: label.map(|label| DefaultModel {
            model: None,
            label: Some(label),
        }),
        models: Vec::new(),
    }
}

fn omp_inputs(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.omp.join("config.yml")]
}

/// OMP's default is the `default` model role in `config.yml`, written as
/// `provider/model[:thinking]`; shown as a label only.
fn read_omp(roots: &Roots) -> ProviderModels {
    let label = std::fs::read_to_string(roots.omp.join("config.yml"))
        .ok()
        .and_then(|text| yaml_nested_string(&text, "modelRoles", "default"));
    ProviderModels {
        default: label.map(|label| DefaultModel {
            model: None,
            label: Some(label),
        }),
        models: Vec::new(),
    }
}

// --- Helpers ----------------------------------------------------------------

fn nonblank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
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

/// `child` under the top-level mapping `parent` in block-style YAML.
fn yaml_nested_string(text: &str, parent: &str, child: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            inside = line.trim_end() == format!("{parent}:");
            continue;
        }
        if inside {
            if let Some((name, value)) = line.trim().split_once(':') {
                if name.trim() == child {
                    return unquote(value.split(" #").next().unwrap_or(value));
                }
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
        assert_eq!(
            snapshot["claude"],
            json!({"models": [{"model": "opus"}, {"model": "sonnet"}, {"model": "haiku"}]})
        );
    }

    #[test]
    fn claude_default_comes_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.claude.join("settings.json"),
            r#"{"model": "claude-opus-5-5", "env": {}}"#,
        );
        let models = read_claude(&r);
        assert_eq!(
            models.default.as_ref().unwrap().model.as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(ids(&models), vec!["opus", "sonnet", "haiku"]);
    }

    #[test]
    fn codex_lists_visible_cache_rows_in_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.codex.join("models_cache.json"),
            &json!({
                "client_version": "0.174.0",
                "models": [
                    {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1-Sol", "visibility": "list", "priority": 5},
                    {"slug": "gpt-reserve", "display_name": "Reserve", "visibility": "hide", "priority": 4},
                    {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2-Sol", "visibility": "list", "priority": 1},
                    {"slug": "gpt-5.6-luna", "display_name": "GPT-5.6-Luna", "visibility": "list", "priority": 11}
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
            vec!["gpt-6.2-sol", "gpt-6.1-sol", "gpt-5.6-luna"]
        );
        assert_eq!(
            models.default,
            Some(DefaultModel {
                model: Some("gpt-5.6-luna".into()),
                label: Some("GPT-5.6-Luna".into())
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
                label: Some("Kimi K3 Max".into())
            })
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
        assert_eq!(
            models.default,
            Some(DefaultModel {
                model: Some("go/b".into()),
                label: Some("B".into())
            })
        );
    }

    #[test]
    fn label_only_defaults_for_antigravity_pi_and_omp() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        write(
            r.antigravity.join("settings.json"),
            r#"{"model": "Gemini 4 Neon (High)"}"#,
        );
        write(
            r.pi.join("settings.json"),
            r#"{"defaultProvider": "openrouter", "defaultModel": "deepseek/deepseek-v4-flash"}"#,
        );
        write(
            r.omp.join("config.yml"),
            "# comment\nmodelRoles:\n  deepseek: opencode-go/x\n  default: cursor/gemini-4-neon:high\nretry:\n  default: nope\n",
        );
        let label = |models: ProviderModels| {
            let default = models.default.unwrap();
            assert_eq!(default.model, None);
            default.label.unwrap()
        };
        assert_eq!(label(read_antigravity(&r)), "Gemini 4 Neon (High)");
        assert_eq!(
            label(read_pi(&r)),
            "deepseek/deepseek-v4-flash (openrouter)"
        );
        assert_eq!(label(read_omp(&r)), "cursor/gemini-4-neon:high");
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
    fn real_machine_files_parse_when_present() {
        // Smoke check against this machine's own provider files; asserts only
        // that reading never panics and stays within the frame cap.
        let snapshot = snapshot(&Roots::from_env());
        for (_, models) in snapshot.as_object().unwrap() {
            assert!(models["models"].as_array().unwrap().len() <= MAX_MODELS);
        }
    }
}
