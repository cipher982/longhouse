//! Live provider model catalog refresh and isolated custom-model validation.
//!
//! Runs outside the control-channel hello path so reconnects stay instant.
//! - Refresh calls each provider's native read-only list command (`agy models`,
//!   `cursor-agent models`, `omp models --json`, `pi --list-models`,
//!   `opencode models --refresh`) plus `--version`, writes
//!   `provider-models-cache.json`, and wakes `readiness_refresh_now`.
//! - Probe validates a custom model id on this machine in total isolation
//!   (no Longhouse session, no transcript written to any watched provider root)
//!   and classifies the exact provider answer (verified, rejected + suggestions,
//!   CLI update needed, auth needed, quota, or error).

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};

use crate::provider_models::{
    read_disk_cache, snapshot, update_cached_provider_catalog, ModelChoice, Roots, MAX_MODELS,
    PI_EFFORTS,
};

const VERSION_TIMEOUT: Duration = Duration::from_secs(4);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);
const BACKGROUND_REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const BACKGROUND_STARTUP_DELAY: Duration = Duration::from_secs(5);

const ALL_PROVIDERS: &[&str] = &[
    "antigravity",
    "claude",
    "codex",
    "cursor",
    "omp",
    "opencode",
    "pi",
];

#[derive(Debug, Clone, Serialize)]
pub struct RefreshResult {
    pub refreshed_providers: Vec<String>,
    pub newly_discovered: Vec<String>,
    pub errors: Vec<ProviderRefreshError>,
    pub provider_models: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderRefreshError {
    pub provider: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeModelResult {
    pub ok: bool,
    pub status: String,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub suggested_models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_models: Option<Value>,
}

fn binary_for_provider(provider: &str) -> Option<OsString> {
    let (env_key, default_bin) = match provider {
        "claude" => ("LONGHOUSE_CLAUDE_BIN", "claude"),
        "codex" => ("LONGHOUSE_CODEX_BIN", "codex"),
        "antigravity" => ("LONGHOUSE_ANTIGRAVITY_BIN", "agy"),
        "cursor" => ("LONGHOUSE_CURSOR_BIN", "cursor-agent"),
        "opencode" => ("LONGHOUSE_OPENCODE_BIN", "opencode"),
        "pi" => ("LONGHOUSE_PI_BIN", "pi"),
        "omp" => ("LONGHOUSE_OMP_BIN", "omp"),
        _ => return None,
    };
    let candidate = std::env::var_os(env_key)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsString::from(default_bin));
    // A `cursor-agent` that Grok Build replaced lists Grok's models, not Cursor's.
    if provider == "cursor"
        && crate::cursor_helm_launcher::grok_build_behind_cursor_bin(&candidate.to_string_lossy())
            .is_some()
    {
        return None;
    }
    if command_exists_in_path(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn command_exists_in_path(binary: &OsString) -> bool {
    let path = Path::new(binary);
    if path.components().count() > 1 {
        return path.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(binary).is_file())
}

/// Remove ANSI CSI/OSC escape sequences and keep the final segment after `\r`
/// on each line (CLIs like `agy models` draw a spinner using `\r` before output).
pub fn sanitize_cli_output(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' || (next == '\x1b' && chars.peek() == Some(&'\\')) {
                            if next == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        cleaned.push(c);
    }
    cleaned
        .lines()
        .map(|line| line.rsplit('\r').next().unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract a clean version token from `--version` stdout/stderr.
pub fn parse_cli_version(output: &str) -> Option<String> {
    let cleaned = sanitize_cli_output(output);
    for token in cleaned.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',') {
        let trimmed = token.trim().trim_start_matches('v');
        // Handle `omp/19.8.4`
        let candidate = trimmed
            .rsplit_once('/')
            .map(|(_, right)| right)
            .unwrap_or(trimmed);
        let mut parts = candidate.split('.');
        let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !a.is_empty()
            && a.chars().all(|ch| ch.is_ascii_digit())
            && !b.is_empty()
            && b.chars().all(|ch| ch.is_ascii_digit())
            && c.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Parse `agy models` output:
/// `gemini-helium-high            Gemini Helium (High)`
pub fn parse_agy_models_output(raw: &str) -> Vec<ModelChoice> {
    let cleaned = sanitize_cli_output(raw);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Fetching ")
            || trimmed.starts_with("Available ")
            || trimmed.starts_with("Usage:")
        {
            continue;
        }
        let mut split = trimmed.splitn(2, char::is_whitespace);
        let Some(model_id) = split.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !model_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
            || !model_id.contains('-')
        {
            continue;
        }
        if !seen.insert(model_id.to_ascii_lowercase()) {
            continue;
        }
        let label = split
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(ModelChoice {
            model: model_id.to_string(),
            label,
            upstream_provider: None,
            efforts: None,
            default_effort: None,
            tier: Some("primary".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        if out.len() >= MAX_MODELS {
            break;
        }
    }
    out
}

/// Parse `cursor-agent models` output:
/// `claude-opus-5-5-high - Claude Opus 5.5 1M High`
pub fn parse_cursor_models_output(raw: &str) -> Vec<ModelChoice> {
    let cleaned = sanitize_cli_output(raw);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Available models")
            || trimmed.starts_with("Tip:")
        {
            continue;
        }
        let Some((id_raw, label_raw)) = trimmed.split_once(" - ") else {
            continue;
        };
        let model_id = id_raw.trim();
        if model_id.is_empty()
            || model_id.contains(char::is_whitespace)
            || !seen.insert(model_id.to_ascii_lowercase())
        {
            continue;
        }
        let label = label_raw
            .trim()
            .trim_end_matches("(default)")
            .trim_end_matches("(current)")
            .trim();
        out.push(ModelChoice {
            model: model_id.to_string(),
            label: if label.is_empty() {
                None
            } else {
                Some(label.to_string())
            },
            upstream_provider: None,
            efforts: None,
            default_effort: None,
            tier: Some("primary".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        if out.len() >= MAX_MODELS {
            break;
        }
    }
    out
}

/// Parse `omp models --json` output:
/// `{"models": [{"provider": "openai", "kind": "chat", "selector": "openai/...", "name": "...", "thinking": [...]}]}`
pub fn parse_omp_models_json(raw: &str) -> Vec<ModelChoice> {
    let Ok(parsed) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let Some(items) = parsed.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("chat");
        if kind != "chat" {
            continue;
        }
        let provider = item
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let selector = item
            .get("selector")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let id = item.get("id").and_then(Value::as_str)?.trim();
                if id.is_empty() {
                    return None;
                }
                Some(match provider {
                    Some(p) if !id.starts_with(&format!("{p}/")) => format!("{p}/{id}"),
                    _ => id.to_string(),
                })
            });
        let Some(model) = selector else {
            continue;
        };
        if !seen.insert(model.to_ascii_lowercase()) {
            continue;
        }
        let label = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let efforts = item
            .get("thinking")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        out.push(ModelChoice {
            model,
            label,
            upstream_provider: provider.map(str::to_string),
            efforts,
            default_effort: None,
            tier: Some("legacy".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        if out.len() >= MAX_MODELS {
            break;
        }
    }
    out
}

/// Parse `pi --list-models` tabular output:
/// `provider     model           context  max-out  thinking  images`
/// `opencode-go  kimi-k3         1.0M     1.0M     yes       yes`
pub fn parse_pi_models_output(raw: &str) -> Vec<ModelChoice> {
    let cleaned = sanitize_cli_output(raw);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let pi_efforts: Vec<String> = PI_EFFORTS.iter().map(|s| (*s).to_string()).collect();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        if cols[0].eq_ignore_ascii_case("provider") && cols[1].eq_ignore_ascii_case("model") {
            continue;
        }
        if cols[0].starts_with('-') || cols[0].starts_with('─') {
            continue;
        }
        let provider = cols[0];
        let model_id = cols[1];
        let full_id = if model_id.starts_with(&format!("{provider}/")) {
            model_id.to_string()
        } else {
            format!("{provider}/{model_id}")
        };
        if !seen.insert(full_id.to_ascii_lowercase()) {
            continue;
        }
        let supports_thinking = cols
            .get(4)
            .is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true"));
        out.push(ModelChoice {
            model: full_id,
            label: Some(model_id.to_string()),
            upstream_provider: Some(provider.to_string()),
            efforts: supports_thinking.then(|| pi_efforts.clone()),
            default_effort: None,
            tier: Some("legacy".to_string()),
            description: None,
            min_cli_version: None,
            first_seen_at: None,
        });
        if out.len() >= MAX_MODELS {
            break;
        }
    }
    out
}

async fn run_cli_capture(
    binary: &OsString,
    args: &[&str],
    timeout: Duration,
    extra_env: &[(&str, &str)],
    cwd: Option<&Path>,
) -> Result<(i32, String, String), String> {
    // no managed identity: read-only model catalog refresh or isolated model
    // probe; intentionally strips managed-session env vars so it never creates
    // or binds a Longhouse session.
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Strip managed-session variables so probes and refreshes never look like
    // active managed sessions or attach coordination headers.
    for key in [
        "LONGHOUSE_MANAGED_SESSION_ID",
        "LONGHOUSE_RUN_ID",
        "LONGHOUSE_COORDINATION_TOKEN",
        "LONGHOUSE_MANAGED_PROVIDER",
    ] {
        cmd.env_remove(key);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {}: {err}", binary.to_string_lossy()))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|err| format!("failed waiting for {}: {err}", binary.to_string_lossy()))?;
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    Ok((code, stdout, stderr))
}

async fn probe_cli_version(binary: &OsString) -> Option<String> {
    let (_, stdout, stderr) = run_cli_capture(binary, &["--version"], VERSION_TIMEOUT, &[], None)
        .await
        .ok()?;
    parse_cli_version(&stdout).or_else(|| parse_cli_version(&stderr))
}

/// Refresh one provider's cached live catalog and CLI version on this machine.
pub async fn refresh_single_provider(
    provider: &str,
    force: bool,
    roots: &Roots,
) -> Result<Vec<String>, String> {
    let Some(binary) = binary_for_provider(provider) else {
        return Err(format!("{provider} CLI is not installed on this machine"));
    };
    let cli_version = probe_cli_version(&binary).await;
    let now = Utc::now();

    let models: Option<Vec<ModelChoice>> = match provider {
        "antigravity" => {
            let (code, stdout, stderr) =
                run_cli_capture(&binary, &["models"], REFRESH_TIMEOUT, &[], None).await?;
            let parsed = parse_agy_models_output(&stdout);
            if code != 0 && parsed.is_empty() {
                return Err(first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("agy models exited with status {code}")));
            }
            Some(parsed)
        }
        "cursor" => {
            let (code, stdout, stderr) =
                run_cli_capture(&binary, &["models"], REFRESH_TIMEOUT, &[], None).await?;
            let parsed = parse_cursor_models_output(&stdout);
            if code != 0 && parsed.is_empty() {
                return Err(first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("cursor-agent models exited with status {code}")));
            }
            Some(parsed)
        }
        "omp" => {
            if force {
                let _ =
                    run_cli_capture(&binary, &["models", "refresh"], REFRESH_TIMEOUT, &[], None)
                        .await;
            }
            let (code, stdout, stderr) = run_cli_capture(
                &binary,
                &["models", "--json", "--no-extensions"],
                REFRESH_TIMEOUT,
                &[],
                None,
            )
            .await?;
            let parsed = parse_omp_models_json(&stdout);
            if code != 0 && parsed.is_empty() {
                return Err(first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("omp models --json exited with status {code}")));
            }
            Some(parsed)
        }
        "pi" => {
            let (code, stdout, stderr) =
                run_cli_capture(&binary, &["--list-models"], REFRESH_TIMEOUT, &[], None).await?;
            let parsed = parse_pi_models_output(&stdout);
            if code != 0 && parsed.is_empty() {
                return Err(first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("pi --list-models exited with status {code}")));
            }
            Some(parsed)
        }
        "opencode" => {
            // `opencode models --refresh` updates `~/.cache/opencode/models.json`
            // directly, which `provider_models::read_opencode` reads.
            let (code, stdout, stderr) = run_cli_capture(
                &binary,
                &["models", "--refresh"],
                REFRESH_TIMEOUT,
                &[],
                None,
            )
            .await?;
            if code != 0 {
                return Err(first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("opencode models --refresh exited with {code}")));
            }
            None
        }
        "claude" | "codex" => {
            // Claude (`~/.claude/cache/model-catalog/*-cc.json`) and Codex
            // (`~/.codex/models_cache.json`) keep authoritative disk caches;
            // persist fresh CLI version so `min_cli_version` checks stay current.
            None
        }
        other => return Err(format!("unsupported provider: {other}")),
    };

    let newly_discovered =
        update_cached_provider_catalog(&roots.cache_path, provider, cli_version, models, now)
            .map_err(|err| format!("writing model cache failed: {err}"))?;
    crate::sign_in::readiness_refresh_now().notify_one();
    Ok(newly_discovered)
}

/// Refresh one provider or all installed providers, returning the updated full snapshot.
pub async fn refresh_models_command(provider: Option<&str>, force: bool) -> RefreshResult {
    let roots = Roots::from_env();
    let targets: Vec<&str> = match provider.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => vec![p],
        None => ALL_PROVIDERS
            .iter()
            .copied()
            .filter(|p| binary_for_provider(p).is_some())
            .collect(),
    };

    let futs = targets.iter().map(|&p| {
        let roots = roots.clone();
        async move {
            (
                p.to_string(),
                refresh_single_provider(p, force, &roots).await,
            )
        }
    });
    let results = futures_util::future::join_all(futs).await;

    let mut refreshed_providers = Vec::new();
    let mut newly_discovered = Vec::new();
    let mut errors = Vec::new();
    for (prov, outcome) in results {
        match outcome {
            Ok(added) => {
                refreshed_providers.push(prov);
                newly_discovered.extend(added);
            }
            Err(message) => {
                errors.push(ProviderRefreshError {
                    provider: prov,
                    message,
                });
            }
        }
    }

    let provider_models = tokio::task::spawn_blocking(move || snapshot(&roots))
        .await
        .unwrap_or_else(|_| json!({}));

    RefreshResult {
        refreshed_providers,
        newly_discovered,
        errors,
        provider_models,
    }
}

fn background_refresh_providers() -> Vec<&'static str> {
    // On macOS, avoid spawning Keychain-backed CLIs (cursor-agent, claude)
    // automatically in the background; Claude already writes its own disk
    // catalog, and explicit user Refresh still refreshes any provider on demand.
    if cfg!(target_os = "macos") {
        vec!["antigravity", "codex", "omp", "opencode", "pi"]
    } else {
        ALL_PROVIDERS.to_vec()
    }
}

fn cache_needs_background_refresh(roots: &Roots, providers: &[&str]) -> bool {
    let cache = read_disk_cache(&roots.cache_path);
    let stale_cutoff = Utc::now() - chrono::Duration::hours(6);
    for provider in providers {
        if binary_for_provider(provider).is_none() {
            continue;
        }
        let Some(entry) = cache.providers.get(*provider) else {
            return true;
        };
        if entry.cli_version.is_none() {
            return true;
        }
        if matches!(*provider, "antigravity" | "cursor" | "omp" | "pi") {
            let fresh = entry
                .fetched_at
                .as_deref()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .is_some_and(|dt| dt.with_timezone(&Utc) >= stale_cutoff);
            if !fresh {
                return true;
            }
        }
    }
    false
}

/// Spawn a low-priority background loop that keeps `provider-models-cache.json`
/// fresh without ever blocking the control channel hello handshake.
pub fn spawn_background_refresh_loop() {
    if cfg!(test) || std::env::var_os("LONGHOUSE_DISABLE_AUTO_MODEL_REFRESH").is_some() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(BACKGROUND_STARTUP_DELAY).await;
        loop {
            let roots = Roots::from_env();
            let candidates = background_refresh_providers();
            if cache_needs_background_refresh(&roots, &candidates) {
                let installed: Vec<&str> = candidates
                    .into_iter()
                    .filter(|p| binary_for_provider(p).is_some())
                    .collect();
                let futs = installed.into_iter().map(|p| {
                    let roots = roots.clone();
                    async move {
                        let _ = refresh_single_provider(p, false, &roots).await;
                    }
                });
                futures_util::future::join_all(futs).await;
            }
            tokio::time::sleep(BACKGROUND_REFRESH_INTERVAL).await;
        }
    });
}

// --- Isolated custom-model probe --------------------------------------------

fn normalize_model_key(text: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.trim().to_ascii_lowercase().chars() {
        let mapped = match ch {
            '.' | '_' | '/' | ' ' | ':' => '-',
            other => other,
        };
        if mapped == '-' {
            if !out.is_empty() && !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else {
            out.push(mapped);
            last_dash = false;
        }
    }
    out.trim_matches('-').to_string()
}

/// Suggest up to 3 close model IDs from `available` (handles cases like
/// `gemini-4-helium` -> `gemini-helium-high`, or `claude-opus-5.5` -> `claude-opus-5-5`).
pub fn suggest_close_models(query: &str, available: &[ModelChoice]) -> Vec<String> {
    let needle = normalize_model_key(query);
    if needle.is_empty() || available.is_empty() {
        return Vec::new();
    }
    let needle_tokens: Vec<&str> = needle.split('-').filter(|t| !t.is_empty()).collect();
    let mut scored: Vec<(i32, &str)> = Vec::new();
    for choice in available {
        let cand_norm = normalize_model_key(&choice.model);
        let label_norm = choice
            .label
            .as_deref()
            .map(normalize_model_key)
            .unwrap_or_default();
        if cand_norm == needle || label_norm == needle {
            scored.push((1000, &choice.model));
            continue;
        }
        let mut score = 0i32;
        if cand_norm.contains(&needle) || needle.contains(&cand_norm) {
            score += 400;
        }
        let cand_tokens: HashSet<&str> =
            cand_norm.split('-').chain(label_norm.split('-')).collect();
        let mut overlap = 0i32;
        for tok in &needle_tokens {
            if tok.len() >= 2 && cand_tokens.contains(tok) {
                // Non-numeric family words (e.g. "helium", "astra", "fable")
                // carry much more signal than version digits like "4" or "5".
                let weight = if tok.chars().all(|c| c.is_ascii_digit()) {
                    15
                } else {
                    80
                };
                overlap += weight;
            }
        }
        score += overlap;
        if score >= 80 {
            // Prefer standard default effort variants (`-high`, `-medium`) over
            // `-low` when base-model similarity ties (otherwise `-low` wins on
            // string length alone).
            if cand_norm.ends_with("-high") {
                score += 4;
            } else if cand_norm.ends_with("-medium") {
                score += 3;
            } else if cand_norm.ends_with("-xhigh") {
                score += 2;
            } else if cand_norm.ends_with("-low") {
                score += 1;
            }
            scored.push((score, &choice.model));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
    let mut out = Vec::new();
    let mut seen_bases = HashSet::new();
    for (_, id) in scored {
        let base = strip_effort_suffix(id).to_ascii_lowercase();
        if seen_bases.insert(base) {
            out.push(id.to_string());
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

fn strip_effort_suffix(id: &str) -> &str {
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
        if let Some(base) = id.strip_suffix(suffix) {
            if !base.is_empty() {
                return base;
            }
        }
    }
    id
}

fn first_error_line(stderr: &str, stdout: &str) -> Option<String> {
    let combined = format!(
        "{}\n{}",
        sanitize_cli_output(stderr),
        sanitize_cli_output(stdout)
    );
    for line in combined.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<Value>(t) {
                for key in ["result", "error", "message"] {
                    if let Some(s) = val
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(s.to_string());
                    }
                    if let Some(s) = val
                        .get(key)
                        .and_then(|o| o.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(s.to_string());
                    }
                }
            }
        }
        return Some(t.chars().take(280).collect());
    }
    None
}

fn classify_probe_error(detail: &str) -> (&'static str, &'static str) {
    let low = detail.to_ascii_lowercase();
    if low.contains("please update")
        || low.contains("update required")
        || low.contains("upgrade required")
        || low.contains("update your cli")
        || low.contains("minimum version")
        || low.contains("requires version")
        || low.contains("requires claude code")
        || low.contains("outdated client")
        || low.contains("unsupported client version")
    {
        return (
            "update_required",
            "Provider CLI on this machine needs an update for this model",
        );
    }
    if low.contains("unauthorized")
        || low.contains("not logged in")
        || low.contains("authentication")
        || low.contains("invalid api key")
        || low.contains("invalid_api_key")
        || low.contains("401")
        || low.contains("403")
        || low.contains("token expired")
        || low.contains("sign in")
    {
        return ("auth_required", "Sign-in is required on this machine");
    }
    if low.contains("quota")
        || low.contains("credit balance")
        || low.contains("usage limit")
        || low.contains("402")
    {
        return ("quota_exceeded", "Account quota or credit limit reached");
    }
    if low.contains("unknown model")
        || low.contains("model_not_found")
        || low.contains("model not found")
        || low.contains("invalid model")
        || low.contains("no such model")
        || low.contains("does not exist")
        || low.contains("not available")
        || low.contains("404")
    {
        return ("rejected", "Model was rejected by the provider");
    }
    ("error", "Probe failed")
}

/// Build a minimal Codex `config.toml` that preserves upstream `model_provider`
/// routing while stripping `[mcp_servers.*]` so an ephemeral probe starts fast.
fn strip_codex_mcp_sections(toml_text: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in toml_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let lower = trimmed.to_ascii_lowercase();
            skipping = lower.starts_with("[mcp_servers")
                || lower.starts_with("[projects")
                || lower.starts_with("[tui");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

struct TempProbeDir(std::path::PathBuf);

impl TempProbeDir {
    fn create() -> std::io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("longhouse-model-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Validate a custom model id on this machine without polluting any watched
/// transcript directory or creating a Longhouse session.
pub async fn probe_model_command(
    provider: &str,
    model: &str,
    effort: Option<&str>,
) -> ProbeModelResult {
    let started = Instant::now();
    let model = model.trim();
    if model.is_empty() {
        return ProbeModelResult {
            ok: false,
            status: "rejected".into(),
            latency_ms: 0,
            resolved_model: None,
            message: "Enter a model id to test".into(),
            detail: None,
            suggested_models: Vec::new(),
            provider_models: None,
        };
    }
    let roots = Roots::from_env();
    let Some(binary) = binary_for_provider(provider) else {
        return ProbeModelResult {
            ok: false,
            status: "error".into(),
            latency_ms: started.elapsed().as_millis() as u64,
            resolved_model: None,
            message: format!("{provider} CLI is not installed on this machine"),
            detail: None,
            suggested_models: Vec::new(),
            provider_models: None,
        };
    };

    // For Antigravity and Cursor, query the provider's live server model list:
    // zero tokens spent, zero conversation/chat rows created, authoritative.
    if matches!(provider, "antigravity" | "cursor") {
        let refresh = refresh_single_provider(provider, true, &roots).await;
        let latency_ms = started.elapsed().as_millis() as u64;
        let snapshot_val = {
            let r = roots.clone();
            tokio::task::spawn_blocking(move || snapshot(&r))
                .await
                .unwrap_or_else(|_| json!({}))
        };
        if let Err(err) = refresh {
            let (status, headline) = classify_probe_error(&err);
            return ProbeModelResult {
                ok: false,
                status: status.into(),
                latency_ms,
                resolved_model: None,
                message: headline.into(),
                detail: Some(err),
                suggested_models: Vec::new(),
                provider_models: Some(snapshot_val),
            };
        }
        let live_models: Vec<ModelChoice> = read_disk_cache(&roots.cache_path)
            .providers
            .remove(provider)
            .map(|c| c.models)
            .unwrap_or_default();
        if let Some(exact) = live_models
            .iter()
            .find(|m| m.model.eq_ignore_ascii_case(model))
        {
            return ProbeModelResult {
                ok: true,
                status: "verified".into(),
                latency_ms,
                resolved_model: Some(exact.model.clone()),
                message: format!("Available on {provider} ({} ms)", latency_ms),
                detail: exact.label.clone(),
                suggested_models: Vec::new(),
                provider_models: Some(snapshot_val),
            };
        }
        // Match base name without effort suffix (e.g. `gemini-helium` -> `gemini-helium-high`).
        let preferred_suffix = effort
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        let base_matches: Vec<&ModelChoice> = live_models
            .iter()
            .filter(|m| strip_effort_suffix(&m.model).eq_ignore_ascii_case(model))
            .collect();
        if !base_matches.is_empty() {
            let chosen = preferred_suffix
                .as_deref()
                .and_then(|eff| {
                    base_matches
                        .iter()
                        .find(|m| m.model.to_ascii_lowercase().ends_with(&format!("-{eff}")))
                })
                .or_else(|| {
                    base_matches
                        .iter()
                        .find(|m| m.model.to_ascii_lowercase().ends_with("-high"))
                })
                .copied()
                .unwrap_or(base_matches[0]);
            return ProbeModelResult {
                ok: true,
                status: "verified".into(),
                latency_ms,
                resolved_model: Some(chosen.model.clone()),
                message: format!("Available as {}", chosen.model),
                detail: chosen.label.clone(),
                suggested_models: Vec::new(),
                provider_models: Some(snapshot_val),
            };
        }
        let suggested = suggest_close_models(model, &live_models);
        let msg = if suggested.is_empty() {
            format!("Not in {provider}'s live model list")
        } else {
            format!("Unknown model ID: {model}. Did you mean {}?", suggested[0])
        };
        return ProbeModelResult {
            ok: false,
            status: "rejected".into(),
            latency_ms,
            resolved_model: None,
            message: msg,
            detail: Some(format!(
                "Checked {} live models from {provider}",
                live_models.len()
            )),
            suggested_models: suggested,
            provider_models: Some(snapshot_val),
        };
    }

    // For Claude, Codex, Pi, OMP, and OpenCode, run a minimal isolated
    // one-shot turn that never writes to any watched transcript root.
    let tmp = match TempProbeDir::create() {
        Ok(dir) => dir,
        Err(err) => {
            return ProbeModelResult {
                ok: false,
                status: "error".into(),
                latency_ms: started.elapsed().as_millis() as u64,
                resolved_model: None,
                message: "Could not prepare isolated probe workspace".into(),
                detail: Some(err.to_string()),
                suggested_models: Vec::new(),
                provider_models: None,
            };
        }
    };

    let run = match provider {
        "claude" => {
            let mut args: Vec<String> = vec![
                "-p".into(),
                "--model".into(),
                model.into(),
                "--no-session-persistence".into(),
                "--strict-mcp-config".into(),
                "--disable-slash-commands".into(),
                "--output-format".into(),
                "json".into(),
                "--tools".into(),
                "".into(),
            ];
            if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--effort".into());
                args.push(eff.into());
            }
            args.push("Reply with OK".into());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cli_capture(&binary, &refs, PROBE_TIMEOUT, &[], Some(tmp.path())).await
        }
        "codex" => {
            let isolated_home = tmp.path().join("codex-home");
            let _ = std::fs::create_dir_all(&isolated_home);
            #[cfg(unix)]
            {
                let auth_src = roots.codex.join("auth.json");
                if auth_src.exists() {
                    let _ = std::os::unix::fs::symlink(&auth_src, isolated_home.join("auth.json"));
                }
            }
            if let Ok(cfg) = std::fs::read_to_string(roots.codex.join("config.toml")) {
                let _ = std::fs::write(
                    isolated_home.join("config.toml"),
                    strip_codex_mcp_sections(&cfg),
                );
            }
            let mut args: Vec<String> = vec![
                "exec".into(),
                "--ephemeral".into(),
                "--model".into(),
                model.into(),
                "--sandbox".into(),
                "read-only".into(),
                "--skip-git-repo-check".into(),
                "--json".into(),
            ];
            if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("-c".into());
                args.push(format!("model_reasoning_effort=\"{eff}\""));
            }
            args.push("Reply with OK".into());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let home_str = isolated_home.to_string_lossy().to_string();
            run_cli_capture(
                &binary,
                &refs,
                PROBE_TIMEOUT,
                &[("CODEX_HOME", home_str.as_str())],
                Some(tmp.path()),
            )
            .await
        }
        "pi" => {
            let mut args: Vec<String> = vec![
                "-p".into(),
                "--no-session".into(),
                "--no-tools".into(),
                "--no-extensions".into(),
                "--model".into(),
                model.into(),
            ];
            args.push("Reply with OK".into());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cli_capture(&binary, &refs, PROBE_TIMEOUT, &[], Some(tmp.path())).await
        }
        "omp" => {
            let model_spec = match effort.map(str::trim).filter(|s| !s.is_empty()) {
                Some(eff) => format!("{model}:{eff}"),
                None => model.to_string(),
            };
            let args: Vec<String> = vec![
                "-p".into(),
                "--no-session".into(),
                "--no-tools".into(),
                "--no-extensions".into(),
                "--no-skills".into(),
                "--no-rules".into(),
                "--no-context-files".into(),
                "--no-title".into(),
                "--model".into(),
                model_spec,
                "Reply with OK".into(),
            ];
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cli_capture(&binary, &refs, PROBE_TIMEOUT, &[], Some(tmp.path())).await
        }
        "opencode" => {
            let xdg_data = tmp.path().join("xdg-data");
            let oc_data = xdg_data.join("opencode");
            let _ = std::fs::create_dir_all(&oc_data);
            #[cfg(unix)]
            {
                let auth_src = roots.opencode_data.join("auth.json");
                if auth_src.exists() {
                    let _ = std::os::unix::fs::symlink(&auth_src, oc_data.join("auth.json"));
                }
            }
            let mut args: Vec<String> = vec![
                "run".into(),
                "--model".into(),
                model.into(),
                "--format".into(),
                "json".into(),
                "--pure".into(),
            ];
            if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--variant".into());
                args.push(eff.into());
            }
            args.push("Reply with OK".into());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let xdg_str = xdg_data.to_string_lossy().to_string();
            run_cli_capture(
                &binary,
                &refs,
                PROBE_TIMEOUT,
                &[("XDG_DATA_HOME", xdg_str.as_str())],
                Some(tmp.path()),
            )
            .await
        }
        other => {
            return ProbeModelResult {
                ok: false,
                status: "unsupported".into(),
                latency_ms: started.elapsed().as_millis() as u64,
                resolved_model: None,
                message: format!("Model probing is not supported for {other}"),
                detail: None,
                suggested_models: Vec::new(),
                provider_models: None,
            };
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    let current_snap = {
        let r = roots.clone();
        tokio::task::spawn_blocking(move || snapshot(&r))
            .await
            .unwrap_or_else(|_| json!({}))
    };
    let available: Vec<ModelChoice> = current_snap
        .get(provider)
        .and_then(|p| p.get("models"))
        .and_then(|m| serde_json::from_value(m.clone()).ok())
        .unwrap_or_default();

    match run {
        Ok((code, stdout, stderr)) => {
            let claude_json_error = provider == "claude"
                && serde_json::from_str::<Value>(stdout.trim())
                    .ok()
                    .is_some_and(|v| v.get("is_error").and_then(Value::as_bool) == Some(true));
            if code == 0 && !claude_json_error {
                ProbeModelResult {
                    ok: true,
                    status: "verified".into(),
                    latency_ms,
                    resolved_model: Some(model.to_string()),
                    message: format!("Verified in {:.1}s", (latency_ms as f64) / 1000.0),
                    detail: None,
                    suggested_models: Vec::new(),
                    provider_models: None,
                }
            } else {
                let detail = first_error_line(&stderr, &stdout)
                    .unwrap_or_else(|| format!("{provider} exited with status {code}"));
                let (status, headline) = classify_probe_error(&detail);
                let suggested = if status == "rejected" {
                    suggest_close_models(model, &available)
                } else {
                    Vec::new()
                };
                ProbeModelResult {
                    ok: false,
                    status: status.into(),
                    latency_ms,
                    resolved_model: None,
                    message: headline.into(),
                    detail: Some(detail),
                    suggested_models: suggested,
                    provider_models: None,
                }
            }
        }
        Err(err) => ProbeModelResult {
            ok: false,
            status: "error".into(),
            latency_ms,
            resolved_model: None,
            message: err,
            detail: None,
            suggested_models: Vec::new(),
            provider_models: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_with_spinner_carriage_returns() {
        let sample = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-4-neon-high            Gemini Neon (High)\ngemini-helium-high            Gemini Helium (High)\ngemini-helium-xhigh           Gemini Helium (XHigh)\nclaude-opus-5-5-high          Claude Opus 5.5 (High)\n";
        let models = parse_agy_models_output(sample);
        assert_eq!(models.len(), 4);
        assert_eq!(models[0].model, "gemini-4-neon-high");
        assert_eq!(models[0].label.as_deref(), Some("Gemini Neon (High)"));
        assert_eq!(models[1].model, "gemini-helium-high");
        assert_eq!(models[1].label.as_deref(), Some("Gemini Helium (High)"));
        assert_eq!(models[1].tier.as_deref(), Some("primary"));
    }

    #[test]
    fn parses_cursor_models_output() {
        let sample = "Available models\n\nauto - Auto (default)\nclaude-opus-5-5-high - Claude Opus 5.5 1M High\ncomposer-2.5 - Composer 2.5\n";
        let models = parse_cursor_models_output(sample);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].model, "auto");
        assert_eq!(models[0].label.as_deref(), Some("Auto"));
        assert_eq!(models[1].model, "claude-opus-5-5-high");
        assert_eq!(models[1].label.as_deref(), Some("Claude Opus 5.5 1M High"));
    }

    #[test]
    fn parses_omp_models_json() {
        let sample = json!({
            "models": [
                {
                    "provider": "openai",
                    "kind": "chat",
                    "id": "gpt-6.3-astra",
                    "selector": "openai/gpt-6.3-astra",
                    "name": "GPT-6.3 Astra",
                    "thinking": ["low", "medium", "high", "xhigh"]
                },
                {
                    "provider": "openai",
                    "kind": "embedding",
                    "id": "text-embedding-3-large"
                }
            ]
        })
        .to_string();
        let models = parse_omp_models_json(&sample);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "openai/gpt-6.3-astra");
        assert_eq!(models[0].upstream_provider.as_deref(), Some("openai"));
        assert_eq!(
            models[0].efforts.as_deref(),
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
    }

    #[test]
    fn parses_pi_list_models_table() {
        let sample = "provider     model             context  max-out  thinking  images\nopencode-go  kimi-k3           1.0M     1.0M     yes       yes\nopencode-go  beam-contributor  1.0M     131.1K   no        no\n";
        let models = parse_pi_models_output(sample);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model, "opencode-go/kimi-k3");
        assert!(models[0].efforts.is_some());
        assert_eq!(models[1].model, "opencode-go/beam-contributor");
        assert!(models[1].efforts.is_none());
    }

    #[test]
    fn parses_cli_versions_across_all_formats() {
        assert_eq!(
            parse_cli_version("2.1.353 (Claude Code)").as_deref(),
            Some("2.1.353")
        );
        assert_eq!(
            parse_cli_version("codex-cli 0.179.0").as_deref(),
            Some("0.179.0")
        );
        assert_eq!(parse_cli_version("1.6.1").as_deref(), Some("1.6.1"));
        assert_eq!(parse_cli_version("omp/19.8.4").as_deref(), Some("19.8.4"));
        assert_eq!(
            parse_cli_version("2026.12.15-99da7c2").as_deref(),
            Some("2026.12.15-99da7c2")
        );
    }

    #[test]
    fn suggests_gemini_helium_for_gemini_4_helium() {
        let available = parse_agy_models_output(
            "gemini-4-neon-high  Gemini Neon (High)\ngemini-helium-high  Gemini Helium (High)\ngemini-helium-xhigh  Gemini Helium (XHigh)\ngemini-4-hydrogen-high  Gemini Hydrogen (High)\n",
        );
        let suggested = suggest_close_models("gemini-4-helium", &available);
        assert_eq!(
            suggested.first().map(String::as_str),
            Some("gemini-helium-high")
        );
    }

    #[test]
    fn strips_codex_mcp_sections_preserving_provider() {
        let cfg = "model = 'gpt-6.3-astra'\nmodel_provider = 'openrouter'\n[model_providers.openrouter]\nbase_url = 'https://openrouter.ai/api/v1'\n[mcp_servers.trove]\ncommand = 'trove'\n[projects.\"/tmp\"]\ntrust_level = 'trusted'\n";
        let stripped = strip_codex_mcp_sections(cfg);
        assert!(stripped.contains("model_provider = 'openrouter'"));
        assert!(stripped.contains("https://openrouter.ai/api/v1"));
        assert!(!stripped.contains("trove"));
        assert!(!stripped.contains("trust_level"));
    }
}
