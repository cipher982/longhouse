//! Health, liveness, readiness, DB, and served-read probe endpoints for `longhouse-runtime`.
//!
//! Parity with `server/zerg/routers/health.py` and `server/zerg/build_info.py`:
//! - `GET/HEAD /api/livez` -> `200 {"status": "ok"}`
//! - `GET/HEAD /api/readyz` -> catalogd `ping.v2` compatibility + `RuntimeAdmission::is_open()` (`200` / `503`)
//! - `GET/HEAD /api/health` -> `status`, `message`, `build`, `runtime`, `frontend_assets` (+ trusted `checks`)
//! - `GET /api/health/served` -> consistency check + real `session.timeline.list.v2` + `session.detail.v2` read (`200` / `503`, 5s TTL cache)
//! - `GET /api/health/db` -> catalogd ping + SQLite health summary (`200` / `503`)

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{ConnectInfo, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use longhouse_catalog_core::{CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, RwLock};

use crate::AppState;

const CATALOG_HEALTH_TIMEOUT: Duration = Duration::from_millis(250);
const CATALOG_SERVED_TIMEOUT: Duration = Duration::from_secs(5);
const SERVED_HEALTH_TTL: Duration = Duration::from_secs(5);
const TITLE_HEALTH_TTL: Duration = Duration::from_secs(120);

const ALLOWED_CHANNELS: &[&str] = &["dev", "main", "release"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    pub version: String,
    pub commit: String,
    pub commit_short: String,
    pub dirty: bool,
    pub built_at: String,
    pub channel: String,
}

#[derive(Debug, Deserialize)]
struct BuildInfoFile {
    version: Option<String>,
    commit: Option<String>,
    commit_short: Option<String>,
    dirty: Option<bool>,
    built_at: Option<String>,
    channel: Option<String>,
}

struct CachedServedHealth {
    fetched_at: Instant,
    status: StatusCode,
    body: Value,
}

struct CachedTitleHealth {
    fetched_at: Instant,
    value: Value,
}

#[derive(Default)]
pub struct HealthCaches {
    served: Mutex<Option<CachedServedHealth>>,
    title: RwLock<Option<CachedTitleHealth>>,
}

static BUILD_INFO_CACHE: OnceLock<BuildInfo> = OnceLock::new();

fn env_is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn non_empty_trimmed(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn short_commit(commit: &str) -> String {
    commit.chars().take(8).collect()
}

fn normalize_channel(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|c| ALLOWED_CHANNELS.contains(c))
        .unwrap_or("dev")
        .to_string()
}

fn default_build_info() -> BuildInfo {
    BuildInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: "unknown".to_string(),
        commit_short: "unknown".to_string(),
        dirty: false,
        built_at: "unknown".to_string(),
        channel: "dev".to_string(),
    }
}

fn parse_build_info_json(raw: &str) -> Option<BuildInfo> {
    let parsed: BuildInfoFile = serde_json::from_str(raw).ok()?;
    let version = non_empty_trimmed(parsed.version)?;
    let commit = non_empty_trimmed(parsed.commit).unwrap_or_else(|| "unknown".to_string());
    let commit_short =
        non_empty_trimmed(parsed.commit_short).unwrap_or_else(|| short_commit(&commit));
    let built_at = non_empty_trimmed(parsed.built_at).unwrap_or_else(|| "unknown".to_string());
    let channel = normalize_channel(parsed.channel.as_deref());
    Some(BuildInfo {
        version,
        commit,
        commit_short,
        dirty: parsed.dirty.unwrap_or(false),
        built_at,
        channel,
    })
}

/// Resolve build identity with deterministic precedence:
/// 1. Explicit `LONGHOUSE_BUILD_*` environment variables (when version or commit is set)
/// 2. First valid JSON file among `candidate_paths` (`build-info.json` / `build_identity.json`)
/// 3. Safe compile-time defaults (`CARGO_PKG_VERSION`, `channel = "dev"`)
pub fn load_build_info_from<F>(mut env_lookup: F, candidate_paths: &[PathBuf]) -> BuildInfo
where
    F: FnMut(&str) -> Option<String>,
{
    let env_version = non_empty_trimmed(env_lookup("LONGHOUSE_BUILD_VERSION"));
    let env_commit = non_empty_trimmed(env_lookup("LONGHOUSE_BUILD_COMMIT"));

    if env_version.is_some() || env_commit.is_some() {
        let version = env_version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let commit = env_commit.unwrap_or_else(|| "unknown".to_string());
        let commit_short = non_empty_trimmed(env_lookup("LONGHOUSE_BUILD_COMMIT_SHORT"))
            .unwrap_or_else(|| short_commit(&commit));
        let dirty = env_lookup("LONGHOUSE_BUILD_DIRTY")
            .as_deref()
            .is_some_and(env_is_truthy);
        let built_at = non_empty_trimmed(
            env_lookup("LONGHOUSE_BUILD_BUILT_AT").or_else(|| env_lookup("LONGHOUSE_BUILT_AT")),
        )
        .unwrap_or_else(|| "unknown".to_string());
        let channel = normalize_channel(env_lookup("LONGHOUSE_BUILD_CHANNEL").as_deref());
        return BuildInfo {
            version,
            commit,
            commit_short,
            dirty,
            built_at,
            channel,
        };
    }

    for path in candidate_paths {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Some(info) = parse_build_info_json(&raw) {
                return info;
            }
        }
    }

    default_build_info()
}

fn default_build_info_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("build-info.json"));
            paths.push(dir.join("build_identity.json"));
        }
    }
    if let Some(dist_dir) = resolve_frontend_dist_dir() {
        paths.push(dist_dir.join("build-info.json"));
        paths.push(dist_dir.join("build_identity.json"));
    }
    paths.push(PathBuf::from("/app/zerg/build_identity.json"));
    paths.push(PathBuf::from("server/zerg/build_identity.json"));
    paths
}

/// Process-cached build identity matching `zerg/build_info.py`.
pub fn load_build_info() -> &'static BuildInfo {
    BUILD_INFO_CACHE.get_or_init(|| {
        let candidates = default_build_info_candidates();
        load_build_info_from(|key| std::env::var(key).ok(), &candidates)
    })
}

/// Locate `FRONTEND_DIST_DIR` if present on disk with an `index.html`.
pub fn resolve_frontend_dist_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(raw) = std::env::var("FRONTEND_DIST_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(PathBuf::from("/app/web/dist"));
    candidates.push(PathBuf::from("web/dist"));

    candidates
        .into_iter()
        .find(|dir| dir.is_dir() && dir.join("index.html").is_file())
}

/// Parse `<script type="module" src="/assets/...">` and `<link rel="stylesheet" href="/assets/...">`
/// from a built `index.html`, mirroring `server/zerg/frontend_pages.py:frontend_assets`.
pub fn extract_frontend_assets(index_html: &str) -> Option<Vec<String>> {
    let mut assets = BTreeSet::new();
    let bytes = index_html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let Some(rel_end) = index_html[start..].find('>') else {
            break;
        };
        let tag_body = &index_html[start..start + rel_end];
        i = start + rel_end + 1;

        let trimmed = tag_body.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('!') {
            continue;
        }

        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = trimmed[..name_end].to_ascii_lowercase();
        if tag_name != "script" && tag_name != "link" {
            continue;
        }

        let attrs = parse_html_attributes(&trimmed[name_end..]);
        let path = if tag_name == "script" {
            let is_module = attrs
                .iter()
                .any(|(k, v)| k == "type" && v.eq_ignore_ascii_case("module"));
            if is_module {
                attrs
                    .iter()
                    .find(|(k, _)| k == "src")
                    .map(|(_, v)| v.as_str())
            } else {
                None
            }
        } else {
            let is_stylesheet = attrs
                .iter()
                .any(|(k, v)| k == "rel" && v.eq_ignore_ascii_case("stylesheet"));
            if is_stylesheet {
                attrs
                    .iter()
                    .find(|(k, _)| k == "href")
                    .map(|(_, v)| v.as_str())
            } else {
                None
            }
        };

        if let Some(asset_path) = path {
            if asset_path.starts_with("/assets/") {
                assets.insert(asset_path.to_string());
            }
        }
    }

    if assets.is_empty() {
        None
    } else {
        Some(assets.into_iter().collect())
    }
}

fn parse_html_attributes(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = input[key_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            if !key.is_empty() {
                out.push((key, String::new()));
            }
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let v = input[val_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
                i += 1;
            }
            input[val_start..i].to_string()
        };
        if !key.is_empty() {
            out.push((key, val));
        }
    }

    out
}

const MAX_FRONTEND_ASSET_CACHE_ENTRIES: usize = 16;

#[derive(Clone)]
struct CachedFrontendAssets {
    mtime: SystemTime,
    len: u64,
    assets: Vec<String>,
}

static FRONTEND_ASSETS_CACHE: OnceLock<std::sync::Mutex<HashMap<PathBuf, CachedFrontendAssets>>> =
    OnceLock::new();

/// Scan `<dist_dir>/index.html` for Vite `/assets/` entry points, caching healthy
/// results keyed by `(dist_dir, index.html mtime, index.html len)`.
///
/// Missing, empty, or unreadable results are never cached so recovery is noticed immediately.
pub fn scan_frontend_assets(dist_dir: Option<&Path>) -> Option<Vec<String>> {
    let dir = dist_dir?;
    let index_path = dir.join("index.html");
    let meta = std::fs::metadata(&index_path).ok()?;
    let mtime = meta.modified().ok();
    let len = meta.len();

    let cache = FRONTEND_ASSETS_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Some(mtime) = mtime {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(dir) {
            if entry.mtime == mtime && entry.len == len {
                return Some(entry.assets.clone());
            }
        }
    }

    let html = std::fs::read_to_string(&index_path).ok()?;
    let Some(assets) = extract_frontend_assets(&html) else {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(dir);
        return None;
    };

    if let Some(mtime) = mtime {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(dir) && guard.len() >= MAX_FRONTEND_ASSET_CACHE_ENTRIES {
            if let Some(evict_key) = guard.keys().next().cloned() {
                guard.remove(&evict_key);
            }
        }
        guard.insert(
            dir.to_path_buf(),
            CachedFrontendAssets {
                mtime,
                len,
                assets: assets.clone(),
            },
        );
    }

    Some(assets)
}

/// Matches `server/zerg/catalogd/schema.py:catalogd_ping_is_compatible` plus writability check.
pub fn catalogd_ping_is_compatible(ping: &Value) -> bool {
    let ready = ping.get("ready").and_then(Value::as_bool) == Some(true);
    let version_ok =
        ping.get("schema_version").and_then(Value::as_i64) == Some(CATALOG_SCHEMA_VERSION);
    let generation_ok =
        ping.get("schema_generation").and_then(Value::as_str) == Some(CATALOG_SCHEMA_GENERATION);
    let not_readonly_role = ping.get("role").and_then(Value::as_str) != Some("reader");
    let writable_ok = ping.get("writable").and_then(Value::as_bool) != Some(false);
    ready && version_ok && generation_ok && not_readonly_role && writable_ok
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let ha = Sha256::digest(a);
    let hb = Sha256::digest(b);
    let mut diff = 0u8;
    for (x, y) in ha.iter().zip(hb.iter()) {
        diff |= x ^ y;
    }
    diff == 0 && a.len() == b.len()
}

/// Mirrors `server/zerg/routers/health.py:_request_is_trusted` for operator-only health details.
///
/// Requires either a valid `X-Internal-Token` or a real loopback TCP peer (not a spoofable
/// `Host` header) with no proxy forwarding headers when no public origin is configured.
pub fn is_trusted_health_request_with(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    internal_api_secret: Option<&str>,
    public_origin_configured: bool,
) -> bool {
    if let (Some(presented), Some(expected)) = (
        headers
            .get("x-internal-token")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty()),
        internal_api_secret.filter(|s| !s.is_empty()),
    ) {
        if constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }

    if !public_origin_configured {
        let forwarded = headers.contains_key("x-forwarded-for")
            || headers.contains_key("x-forwarded-host")
            || headers.contains_key("x-real-ip")
            || headers.contains_key("forwarded");
        if !forwarded && peer_addr.is_some_and(|addr| addr.ip().is_loopback()) {
            return true;
        }
    }

    false
}

#[allow(dead_code)]
pub fn is_trusted_health_request(headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> bool {
    let secret = std::env::var("INTERNAL_API_SECRET").ok();
    let public_origin = ["PUBLIC_SITE_URL", "APP_PUBLIC_URL", "PUBLIC_API_URL"]
        .iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
        });
    is_trusted_health_request_with(headers, peer_addr, secret.as_deref(), public_origin)
}

fn evaluate_readyz(admission_open: bool, ping: Result<&Value, ()>) -> (StatusCode, Value) {
    if !admission_open {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "status": "unhealthy",
                "reason": "runtime_draining",
            }),
        );
    }
    match ping {
        Ok(body) if catalogd_ping_is_compatible(body) => (StatusCode::OK, json!({"status": "ok"})),
        Ok(_) | Err(()) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "status": "unhealthy",
                "reason": "catalog_unavailable",
            }),
        ),
    }
}

fn evaluate_health_db(ping: Result<&Value, ()>, trusted: bool, mode: &str) -> (StatusCode, Value) {
    match ping {
        Ok(body) if catalogd_ping_is_compatible(body) => {
            if trusted {
                (
                    StatusCode::OK,
                    json!({
                        "status": "ready",
                        "catalog": body,
                        "sqlite": {
                            "mode": mode,
                            "schema_version": body.get("schema_version"),
                            "schema_generation": body.get("schema_generation"),
                            "commit_seq": body.get("commit_seq"),
                            "writer_admission": body.get("writer_admission"),
                        },
                    }),
                )
            } else {
                (StatusCode::OK, json!({"status": "ready"}))
            }
        }
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "status": "error",
                "detail": "Catalog connection failed",
            }),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_health_response(
    ping: Result<&Value, &str>,
    title_health: Option<&Value>,
    runtime_epoch: &str,
    admission: &str,
    build: &BuildInfo,
    frontend_assets: Option<Vec<String>>,
    catalog_mode: &str,
    search_mode: &str,
    connected_machines: usize,
    trusted: bool,
) -> (StatusCode, Value) {
    let mut status = "healthy";
    let mut message = "Longhouse API is running";
    let mut reasons: Vec<&'static str> = Vec::new();
    let mut critical_failure = false;

    let catalogd_check = match ping {
        Ok(ping_body) => {
            let compatible = catalogd_ping_is_compatible(ping_body);
            if !compatible {
                status = "unhealthy";
                message = "Catalog service is incompatible";
                reasons.push("catalogd");
            }
            json!({
                "status": if compatible { "pass" } else { "fail" },
                "ready": ping_body.get("ready").and_then(Value::as_bool).unwrap_or(false),
                "schema_version": ping_body.get("schema_version"),
                "schema_generation": ping_body.get("schema_generation"),
                "commit_seq": ping_body.get("commit_seq"),
                "pid": ping_body.get("pid"),
                "writer_admission": ping_body.get("writer_admission"),
            })
        }
        Err(err_name) => {
            status = "unhealthy";
            message = "Catalog service is unavailable";
            critical_failure = true;
            reasons.push("catalogd");
            json!({
                "status": "fail",
                "error": err_name,
            })
        }
    };

    let session_titles_check = match title_health {
        Some(val) if val.get("status").and_then(Value::as_str) == Some("degraded") => {
            reasons.push("session_titles");
            if status == "healthy" {
                status = "degraded";
                message = "Session title generation dependency is degraded";
            }
            json!({
                "status": "warn",
                "detail": val,
            })
        }
        Some(val) if val.get("error").is_some() => json!({
            "status": "warn",
            "error": val.get("error"),
        }),
        Some(val) => json!({
            "status": "pass",
            "detail": val,
        }),
        None => json!({
            "status": "skip",
            "reason": "unavailable",
        }),
    };

    let runtime_obj = json!({
        "epoch": runtime_epoch,
        "admission": admission,
    });
    let build_obj = serde_json::to_value(build).unwrap_or_else(|_| json!({}));

    let body = if trusted {
        let mut obj = json!({
            "status": status,
            "message": message,
            "build": build_obj,
            "runtime": runtime_obj,
            "frontend_assets": frontend_assets,
            "checks": {
                "catalogd": catalogd_check,
                "database": {
                    "status": if critical_failure { "fail" } else { "pass" },
                    "connection": "catalogd",
                    "mode": catalog_mode,
                },
                "search": {
                    "status": "pass",
                    "mode": search_mode,
                },
                "control_channel": {
                    "status": "pass",
                    "connected_machines": connected_machines,
                },
                "session_titles": session_titles_check,
                "write_serializer": { "status": "retired" },
                "live_write_serializer": { "status": "retired", "owner": "catalogd" },
            },
        });
        if status != "healthy" {
            obj["reasons"] = json!(reasons);
        }
        obj
    } else {
        let mut obj = json!({
            "status": status,
            "message": if status == "healthy" { "Longhouse API is running" } else { "degraded" },
            "build": build_obj,
            "runtime": runtime_obj,
            "frontend_assets": frontend_assets,
        });
        if status != "healthy" {
            obj["reasons"] = json!(reasons);
        }
        obj
    };

    let code = if critical_failure {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (code, body)
}

async fn cached_title_health(state: &AppState) -> Value {
    let cache = &state.health_caches.title;
    {
        let guard = cache.read().await;
        if let Some(entry) = guard.as_ref() {
            if entry.fetched_at.elapsed() < TITLE_HEALTH_TTL {
                return entry.value.clone();
            }
        }
    }
    match tokio::time::timeout(
        CATALOG_HEALTH_TIMEOUT,
        state
            .catalog
            .call("storage.session.title.dependency.health.v2", json!({})),
    )
    .await
    {
        Ok(Ok(val)) => {
            let mut guard = cache.write().await;
            *guard = Some(CachedTitleHealth {
                fetched_at: Instant::now(),
                value: val.clone(),
            });
            val
        }
        Ok(Err(err)) => json!({"error": err.code}),
        Err(_) => json!({"error": "timeout"}),
    }
}

/// `GET/HEAD /api/livez` -> `200 {"status": "ok"}` (matches `health.py`).
pub async fn livez_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"status": "ok"})))
}

/// `GET/HEAD /api/readyz` -> checks `RuntimeAdmission::is_open()` + compatible catalogd `ping.v2`.
pub async fn readyz_handler(State(state): State<AppState>) -> impl IntoResponse {
    if !state.admission.is_open() {
        let (code, body) = evaluate_readyz(false, Err(()));
        return (code, Json(body));
    }

    let ping = tokio::time::timeout(
        CATALOG_HEALTH_TIMEOUT,
        state.catalog.call("ping.v2", json!({})),
    )
    .await;
    let (code, body) = match ping {
        Ok(Ok(val)) => evaluate_readyz(true, Ok(&val)),
        _ => evaluate_readyz(true, Err(())),
    };
    (code, Json(body))
}

/// `GET/HEAD /api/health` -> matches `server/zerg/routers/health.py` JSON contract.
pub async fn health_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    let peer_addr = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| *addr);
    let trusted = is_trusted_health_request_with(
        &headers,
        peer_addr,
        state.internal_api_secret.as_deref(),
        state.public_origin_configured,
    );
    let ping_res = tokio::time::timeout(
        CATALOG_HEALTH_TIMEOUT,
        state.catalog.call("ping.v2", json!({})),
    )
    .await;

    let title_health = if matches!(ping_res, Ok(Ok(_))) {
        Some(cached_title_health(&state).await)
    } else {
        None
    };

    let connected_machines = state.control_registry.connected_count().await;
    let build = &state.host.build_info;
    let assets = scan_frontend_assets(state.host.frontend_dist_dir.as_deref());

    let (code, body) = match ping_res {
        Ok(Ok(ref val)) => evaluate_health_response(
            Ok(val),
            title_health.as_ref(),
            &state.admission.runtime_epoch,
            state.admission.admission_str(),
            build,
            assets,
            state.catalog.mode_label(),
            state.search.mode_label(),
            connected_machines,
            trusted,
        ),
        Ok(Err(ref err)) => evaluate_health_response(
            Err(&err.code),
            None,
            &state.admission.runtime_epoch,
            state.admission.admission_str(),
            build,
            assets,
            state.catalog.mode_label(),
            state.search.mode_label(),
            connected_machines,
            trusted,
        ),
        Err(_) => evaluate_health_response(
            Err("timeout"),
            None,
            &state.admission.runtime_epoch,
            state.admission.admission_str(),
            build,
            assets,
            state.catalog.mode_label(),
            state.search.mode_label(),
            connected_machines,
            trusted,
        ),
    };

    (code, Json(body)).into_response()
}

/// `GET /api/health/served` -> verifies catalog consistency + real timeline & session detail reads.
///
/// Serialized per `AppState` and cached for 5 seconds so rapid deployment probes cannot load the tenant.
pub async fn health_served_handler(State(state): State<AppState>) -> Response {
    let mut guard = state.health_caches.served.lock().await;
    if let Some(cached) = guard.as_ref() {
        if cached.fetched_at.elapsed() < SERVED_HEALTH_TTL {
            return (cached.status, Json(cached.body.clone())).into_response();
        }
    }

    let started = Instant::now();
    let probe = async {
        let snapshot = state
            .catalog
            .call(
                "deployment.read_consistency.v2",
                json!({"observed_at": Utc::now().to_rfc3339()}),
            )
            .await
            .map_err(|_| "CatalogUnavailable")?;

        if !catalogd_ping_is_compatible(&snapshot) {
            return Err("CatalogIncompatible");
        }

        let probe_owner = snapshot
            .pointer("/probe_session/owner_id")
            .and_then(Value::as_i64);
        let owner_id = probe_owner.unwrap_or(state.auth.default_owner_id);

        // Execute a real served timeline page read through catalogd.
        let timeline = state
            .catalog
            .call(
                "session.timeline.list.v2",
                json!({
                    "project": Value::Null,
                    "provider": Value::Null,
                    "environment": Value::Null,
                    "include_test": false,
                    "hide_autonomous": true,
                    "include_automation": false,
                    "include_hidden": false,
                    "device_id": Value::Null,
                    "days_back": state.default_list_days_back,
                    "limit": 20,
                    "offset": 0,
                    "owner_id": owner_id,
                    "include_state_heads": true,
                }),
            )
            .await
            .map_err(|_| "TimelineReadFailed")?;

        let rows = timeline
            .get("rows")
            .and_then(Value::as_array)
            .ok_or("TimelineMalformed")?;

        // When the timeline has a card, open its session detail too (matching served_reads.py).
        if let Some(first_sid) = rows
            .first()
            .and_then(|r| r.pointer("/catalog/session_id").or_else(|| r.get("session_id")))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let detail = state
                .catalog
                .call(
                    "session.detail.v2",
                    json!({
                        "session_id": first_sid,
                        "owner_id": owner_id,
                    }),
                )
                .await
                .map_err(|_| "SessionDetailReadFailed")?;
            if detail.is_null() {
                return Err("SessionDetailNotFound");
            }
        }
        Ok(())
    };

    let result = match tokio::time::timeout(CATALOG_SERVED_TIMEOUT, probe).await {
        Ok(res) => res,
        Err(_) => Err("ServedProbeTimeout"),
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (status, body) = match result {
        Ok(()) => (
            StatusCode::OK,
            json!({
                "status": "pass",
                "elapsed_ms": elapsed_ms,
            }),
        ),
        Err(err_name) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "status": "fail",
                "error": err_name,
                "elapsed_ms": elapsed_ms,
            }),
        ),
    };

    *guard = Some(CachedServedHealth {
        fetched_at: Instant::now(),
        status,
        body: body.clone(),
    });
    (status, Json(body)).into_response()
}

/// `GET /api/health/db` -> catalogd compatibility ping + SQLite health summary.
pub async fn health_db_handler(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response {
    let peer_addr = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| *addr);
    let trusted = is_trusted_health_request_with(
        &headers,
        peer_addr,
        state.internal_api_secret.as_deref(),
        state.public_origin_configured,
    );
    let ping = tokio::time::timeout(
        CATALOG_HEALTH_TIMEOUT,
        state.catalog.call("ping.v2", json!({})),
    )
    .await;

    let (code, body) = match ping {
        Ok(Ok(ref val)) => evaluate_health_db(Ok(val), trusted, state.catalog.mode_label()),
        _ => evaluate_health_db(Err(()), trusted, state.catalog.mode_label()),
    };
    (code, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{HeaderValue, Method, Request};
    use axum::routing::get;
    use axum::Router;
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn compatible_ping() -> Value {
        json!({
            "ready": true,
            "schema_version": CATALOG_SCHEMA_VERSION,
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "commit_seq": "42",
            "pid": 1234,
            "writer_admission": { "queue_depth": 0 },
        })
    }

    #[tokio::test]
    async fn livez_responds_200_ok_for_get_and_head() {
        let app = Router::new().route("/api/livez", get(livez_handler));

        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/livez")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let body = to_bytes(get_resp.into_body(), 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed, json!({"status": "ok"}));

        let head_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/api/livez")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        let head_body = to_bytes(head_resp.into_body(), 1024).await.unwrap();
        assert!(head_body.is_empty());
    }

    #[test]
    fn catalogd_ping_compatibility_checks_schema_and_writability() {
        let ok = compatible_ping();
        assert!(catalogd_ping_is_compatible(&ok));

        let mut bad_ready = ok.clone();
        bad_ready["ready"] = json!(false);
        assert!(!catalogd_ping_is_compatible(&bad_ready));

        let mut bad_version = ok.clone();
        bad_version["schema_version"] = json!(CATALOG_SCHEMA_VERSION + 1);
        assert!(!catalogd_ping_is_compatible(&bad_version));

        let mut bad_gen = ok.clone();
        bad_gen["schema_generation"] = json!("deadbeef");
        assert!(!catalogd_ping_is_compatible(&bad_gen));

        let mut reader_role = ok.clone();
        reader_role["role"] = json!("reader");
        assert!(!catalogd_ping_is_compatible(&reader_role));

        let mut not_writable = ok;
        not_writable["writable"] = json!(false);
        assert!(!catalogd_ping_is_compatible(&not_writable));
    }

    #[test]
    fn readyz_evaluation_covers_open_draining_incompatible_and_unavailable() {
        let ping = compatible_ping();
        let (code, body) = evaluate_readyz(true, Ok(&ping));
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body, json!({"status": "ok"}));

        let (code, body) = evaluate_readyz(false, Ok(&ping));
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "runtime_draining");

        let mut bad = ping;
        bad["schema_version"] = json!(999);
        let (code, body) = evaluate_readyz(true, Ok(&bad));
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "catalog_unavailable");

        let (code, body) = evaluate_readyz(true, Err(()));
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "catalog_unavailable");
    }

    #[test]
    fn build_info_prefers_env_then_json_file_then_defaults() {
        let mut env_map = HashMap::new();
        env_map.insert("LONGHOUSE_BUILD_VERSION", "0.2.0".to_string());
        env_map.insert(
            "LONGHOUSE_BUILD_COMMIT",
            "abcdef1234567890abcdef1234567890abcdef12".to_string(),
        );
        env_map.insert("LONGHOUSE_BUILD_DIRTY", "true".to_string());
        env_map.insert(
            "LONGHOUSE_BUILD_BUILT_AT",
            "2026-12-14T16:00:00Z".to_string(),
        );
        env_map.insert("LONGHOUSE_BUILD_CHANNEL", "main".to_string());

        let from_env = load_build_info_from(|k| env_map.get(k).cloned(), &[]);
        assert_eq!(from_env.version, "0.2.0");
        assert_eq!(from_env.commit_short, "abcdef12");
        assert!(from_env.dirty);
        assert_eq!(from_env.channel, "main");
        assert_eq!(from_env.built_at, "2026-12-14T16:00:00Z");

        let tmp_dir = std::env::temp_dir().join(format!(
            "longhouse-health-build-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let json_path = tmp_dir.join("build-info.json");
        std::fs::write(
            &json_path,
            r#"{"version":"0.3.1","commit":"112233445566","commit_short":"11223344","dirty":false,"built_at":"2026-12-14T12:00:00Z","channel":"release"}"#,
        )
        .unwrap();

        let from_file = load_build_info_from(|_| None, &[json_path]);
        assert_eq!(from_file.version, "0.3.1");
        assert_eq!(from_file.commit_short, "11223344");
        assert!(!from_file.dirty);
        assert_eq!(from_file.channel, "release");

        let fallback = load_build_info_from(|_| None, &[tmp_dir.join("missing.json")]);
        assert_eq!(fallback.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(fallback.channel, "dev");
        assert_eq!(fallback.commit, "unknown");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn extract_frontend_assets_matches_python_html_parser_rules() {
        let html = r#"
<!doctype html>
<html>
  <head>
    <script src="/config.js"></script>
    <script crossorigin type="module" src="/assets/index-ABC123.js"></script>
    <link rel='stylesheet' crossorigin href='/assets/index-XYZ789.css' />
    <link rel="icon" href="/assets/favicon.ico" />
    <link rel="stylesheet" href="https://cdn.example.com/app.css" />
    <script type="module" src="/assets/index-ABC123.js"></script>
  </head>
</html>
"#;
        assert_eq!(
            extract_frontend_assets(html),
            Some(vec![
                "/assets/index-ABC123.js".to_string(),
                "/assets/index-XYZ789.css".to_string(),
            ])
        );
        assert_eq!(extract_frontend_assets("<html><body>none</body></html>"), None);
    }

    #[test]
    fn scan_frontend_assets_caches_healthy_result_and_invalidates_on_mtime_change() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "longhouse-health-assets-cache-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let index_path = tmp_dir.join("index.html");

        let html_v1 = r#"<!doctype html><html><head><script type="module" src="/assets/app-1111.js"></script></head></html>"#;
        let html_v2 = r#"<!doctype html><html><head><script type="module" src="/assets/app-2222.js"></script></head></html>"#;
        let html_v3 = r#"<!doctype html><html><head><script type="module" src="/assets/app-3333.js"></script></head></html>"#;
        assert_eq!(html_v1.len(), html_v2.len());

        std::fs::write(&index_path, html_v1).unwrap();
        let orig_mtime = std::fs::metadata(&index_path).unwrap().modified().unwrap();

        assert_eq!(
            scan_frontend_assets(Some(&tmp_dir)),
            Some(vec!["/assets/app-1111.js".to_string()])
        );

        // Overwrite with same length AND restore exact mtime -> cache hit skips disk read.
        std::fs::write(&index_path, html_v2).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&index_path)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        assert_eq!(
            scan_frontend_assets(Some(&tmp_dir)),
            Some(vec!["/assets/app-1111.js".to_string()])
        );

        // Advance mtime with identical file length -> cache invalidates and re-scans.
        std::fs::File::options()
            .write(true)
            .open(&index_path)
            .unwrap()
            .set_modified(orig_mtime + Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            scan_frontend_assets(Some(&tmp_dir)),
            Some(vec!["/assets/app-2222.js".to_string()])
        );

        // Unhealthy/empty scan is never cached so recovery is noticed immediately.
        std::fs::write(&index_path, "<html><body>empty</body></html>").unwrap();
        assert_eq!(scan_frontend_assets(Some(&tmp_dir)), None);
        std::fs::write(&index_path, html_v3).unwrap();
        assert_eq!(
            scan_frontend_assets(Some(&tmp_dir)),
            Some(vec!["/assets/app-3333.js".to_string()])
        );

        if let Some(cache) = FRONTEND_ASSETS_CACHE.get() {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tmp_dir);
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn health_response_matches_contract_for_trusted_and_public_callers() {
        let ping = compatible_ping();
        let build = default_build_info();

        let (code, public_body) = evaluate_health_response(
            Ok(&ping),
            Some(&json!({"status": "ok"})),
            "epoch123",
            "open",
            &build,
            Some(vec!["/assets/main.js".to_string()]),
            "inprocess",
            "inprocess",
            2,
            false,
        );
        assert_eq!(code, StatusCode::OK);
        assert_eq!(public_body["status"], "healthy");
        assert_eq!(public_body["runtime"]["epoch"], "epoch123");
        assert_eq!(public_body["runtime"]["admission"], "open");
        assert_eq!(public_body["build"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(public_body["frontend_assets"], json!(["/assets/main.js"]));
        assert!(public_body.get("checks").is_none());

        let (code, trusted_body) = evaluate_health_response(
            Ok(&ping),
            Some(&json!({"status": "ok"})),
            "epoch123",
            "open",
            &build,
            None,
            "inprocess",
            "disabled",
            3,
            true,
        );
        assert_eq!(code, StatusCode::OK);
        assert_eq!(trusted_body["checks"]["catalogd"]["status"], "pass");
        assert_eq!(trusted_body["checks"]["control_channel"]["connected_machines"], 3);

        let (code, failed_body) = evaluate_health_response(
            Err("catalog_unavailable"),
            None,
            "epoch123",
            "open",
            &build,
            None,
            "uds",
            "disabled",
            0,
            false,
        );
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(failed_body["status"], "unhealthy");
        assert_eq!(failed_body["reasons"], json!(["catalogd"]));
    }

    #[test]
    fn health_db_hides_catalog_details_from_untrusted_callers() {
        let ping = compatible_ping();

        let (code, untrusted) = evaluate_health_db(Ok(&ping), false, "inprocess");
        assert_eq!(code, StatusCode::OK);
        assert_eq!(untrusted, json!({"status": "ready"}));

        let (code, trusted) = evaluate_health_db(Ok(&ping), true, "inprocess");
        assert_eq!(code, StatusCode::OK);
        assert_eq!(trusted["status"], "ready");
        assert_eq!(trusted["catalog"]["schema_version"], CATALOG_SCHEMA_VERSION);
        assert_eq!(trusted["sqlite"]["mode"], "inprocess");

        let (code, failed) = evaluate_health_db(Err(()), true, "inprocess");
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(failed["status"], "error");
    }

    #[test]
    fn trust_gate_matches_internal_token_and_direct_loopback_peer_only() {
        let loopback: SocketAddr = "127.0.0.1:43210".parse().unwrap();
        let remote: SocketAddr = "203.0.113.10:43210".parse().unwrap();

        let mut h = HeaderMap::new();
        // Spoofing Host: localhost from a remote peer must NOT be trusted.
        h.insert("host", HeaderValue::from_static("127.0.0.1:8088"));
        assert!(!is_trusted_health_request_with(&h, Some(remote), None, false));
        assert!(!is_trusted_health_request_with(&h, None, None, false));

        // Direct loopback peer with no public origin and no forwarding headers is trusted.
        assert!(is_trusted_health_request_with(&h, Some(loopback), None, false));
        assert!(!is_trusted_health_request_with(&h, Some(loopback), None, true));

        // Forwarding headers (including x-real-ip) revoke loopback trust.
        let mut h_real_ip = h.clone();
        h_real_ip.insert("x-real-ip", HeaderValue::from_static("1.2.3.4"));
        assert!(!is_trusted_health_request_with(&h_real_ip, Some(loopback), None, false));

        h.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        assert!(!is_trusted_health_request_with(&h, Some(loopback), None, false));

        h.insert("x-internal-token", HeaderValue::from_static("s3cr3t"));
        assert!(is_trusted_health_request_with(&h, Some(remote), Some("s3cr3t"), true));
        assert!(!is_trusted_health_request_with(&h, Some(remote), Some("other"), true));
    }
}
