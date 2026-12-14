//! Frontend, static asset, runtime config, short-link, and SPA fallback routes
//! for `longhouse-runtime`.
//!
//! Parity with `server/zerg/main.py`, `server/zerg/frontend_pages.py`,
//! `server/zerg/services/public_downloads.py`, and
//! `server/zerg/middleware/no_cache_static.py`:
//! - `GET /config.js` -> runtime `window.*` JS payload with XSS-safe JSON encoding
//! - `GET/HEAD /robots.txt` and `GET/HEAD /sitemap.xml` -> Runtime Host noindex vs demo site
//! - `GET /download/macos` -> streams latest macOS desktop release with candidate fallback
//! - `GET /s/{prefix}` and `GET /s/{prefix}/preview` -> owner-scoped short session link & metadata
//! - `GET/HEAD /assets/{*path}`, `/static/avatars/{*path}`, `/static/{*path}`, `/frontend-static/{*path}`
//! - `GET/HEAD /` and `spa_fallback_handler` -> prerendered pages / app shell / strict API & asset 404s

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    ETAG, IF_NONE_MATCH, LAST_MODIFIED, LOCATION,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::TryStreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::agent_auth::resolve_device_token_raw;
use crate::auth::{authenticate_headers, AuthConfig, AuthOutcome};
use crate::routes_health::resolve_frontend_dist_dir;
use crate::{proxy_fallback, AppState};

const PRERENDER_DIR_NAME: &str = "_prerender";
const APP_SHELL_TITLE: &str = "Longhouse";

const CACHE_CONTROL_NO_STORE: &str = "no-store, no-cache, must-revalidate";
const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";
const CACHE_CONTROL_STATIC: &str = "public, max-age=86400, stale-while-revalidate=604800";
const CACHE_CONTROL_ROBOTS: &str = "public, max-age=3600";

const SHORT_LINK_MIN_PREFIX: usize = 8;
const SHORT_LINK_MAX_PREFIX: usize = 36;

const MACOS_DOWNLOAD_BASE_URL: &str =
    "https://github.com/cipher982/longhouse/releases/latest/download";
const PUBLIC_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Dev,
    Demo,
    Production,
}

impl AppMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Demo => "demo",
            Self::Production => "production",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontendConfig {
    pub app_mode: AppMode,
    pub demo_mode: bool,
    pub app_public_url: Option<String>,
    pub public_site_url: Option<String>,
    pub control_plane_url: Option<String>,
    pub google_client_id: Option<String>,
    pub single_tenant: bool,
    pub embeddings_available: bool,
    pub umami_website_id: Option<String>,
    pub umami_script_src: Option<String>,
    pub umami_domains: Option<String>,
    pub umami_tag: String,
}

fn env_is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn non_empty_opt(raw: Option<String>) -> Option<String> {
    raw.filter(|s| !s.is_empty())
}

fn env_or_fallback<F>(lookup: &mut F, primary: &str, fallback: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    // Preserve explicit empty-string overrides on the primary var (matching
    // `zerg.config._env_or_fallback`).
    match lookup(primary) {
        Some(val) => Some(val),
        None => lookup(fallback),
    }
}

impl FrontendConfig {
    pub fn from_lookup<F>(
        mut lookup: F,
        auth_disabled_override: bool,
        control_plane_override: bool,
    ) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let explicit_mode = lookup("APP_MODE")
            .map(|s| s.trim().to_ascii_lowercase())
            .and_then(|m| match m.as_str() {
                "dev" => Some(AppMode::Dev),
                "demo" => Some(AppMode::Demo),
                "production" => Some(AppMode::Production),
                _ => None,
            });
        let demo_env = lookup("DEMO_MODE").as_deref().is_some_and(env_is_truthy);
        let auth_disabled_env = lookup("AUTH_DISABLED")
            .as_deref()
            .is_some_and(env_is_truthy);
        let testing_env = lookup("TESTING").as_deref().is_some_and(env_is_truthy);

        let app_mode = explicit_mode.unwrap_or_else(|| {
            if demo_env {
                AppMode::Demo
            } else if auth_disabled_override || auth_disabled_env || testing_env {
                AppMode::Dev
            } else {
                AppMode::Production
            }
        });
        let demo_mode = demo_env || app_mode == AppMode::Demo;

        let single_tenant = match lookup("SINGLE_TENANT") {
            Some(raw) => env_is_truthy(&raw),
            None => true,
        };

        let raw_app_public = non_empty_opt(lookup("APP_PUBLIC_URL"));
        let raw_public_site = non_empty_opt(lookup("PUBLIC_SITE_URL"));
        let app_public_url = raw_app_public.clone().or_else(|| raw_public_site.clone());
        let public_site_url = raw_public_site.or(raw_app_public);

        let control_plane_url = non_empty_opt(lookup("CONTROL_PLANE_URL")).or_else(|| {
            if control_plane_override {
                Some("configured".to_string())
            } else {
                None
            }
        });
        let google_client_id = non_empty_opt(lookup("GOOGLE_CLIENT_ID"));

        let umami_website_id =
            env_or_fallback(&mut lookup, "UMAMI_WEBSITE_ID", "VITE_UMAMI_WEBSITE_ID");
        let umami_script_src =
            env_or_fallback(&mut lookup, "UMAMI_SCRIPT_SRC", "VITE_UMAMI_SCRIPT_SRC");
        let umami_domains = env_or_fallback(&mut lookup, "UMAMI_DOMAINS", "VITE_UMAMI_DOMAINS");
        let umami_tag = env_or_fallback(&mut lookup, "UMAMI_TAG", "VITE_UMAMI_TAG")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "prod".to_string());

        Self {
            app_mode,
            demo_mode,
            app_public_url,
            public_site_url,
            control_plane_url,
            google_client_id,
            single_tenant,
            embeddings_available: true,
            umami_website_id,
            umami_script_src,
            umami_domains,
            umami_tag,
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok(), false, false)
    }

    pub fn from_env_with_auth(auth: &AuthConfig) -> Self {
        Self::from_lookup(
            |k| std::env::var(k).ok(),
            auth.auth_disabled,
            auth.control_plane_auth,
        )
    }
}

/// Extract `scheme://netloc` (origin) and `netloc` from an HTTP(S) URL without extra deps.
fn extract_url_netloc(url: &str) -> Option<&str> {
    let (_scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    if netloc.is_empty() {
        None
    } else {
        Some(netloc)
    }
}

fn extract_http_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end];
    if netloc.is_empty() {
        return None;
    }
    Some(format!("{scheme_lc}://{netloc}"))
}

/// Serialize a JSON value so it is safe inside any JavaScript / `<script>` context:
/// escapes `<`, `>`, `&`, U+2028, and U+2029 so `</script>`, `<!--`, and line-separator
/// breakout attacks are impossible while preserving identical JS runtime values.
pub fn json_for_js_literal(value: &Value) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render the exact `/config.js` payload matching `server/zerg/main.py:serve_config_js`.
pub fn render_config_js(cfg: &FrontendConfig) -> String {
    let base_url = cfg
        .app_public_url
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| cfg.public_site_url.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or("");
    let ws_host = if !base_url.is_empty() {
        let ws_scheme = if base_url.starts_with("https") {
            "wss"
        } else {
            "ws"
        };
        extract_url_netloc(base_url)
            .map(|netloc| format!("{ws_scheme}://{netloc}"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let google_client_id = if cfg
        .control_plane_url
        .as_deref()
        .is_some_and(|s| !s.is_empty())
    {
        ""
    } else {
        cfg.google_client_id.as_deref().unwrap_or("")
    };

    let entries: [(&str, Value); 10] = [
        ("API_BASE_URL", json!("/api")),
        ("WS_BASE_URL", json!(ws_host)),
        ("__APP_MODE__", json!(cfg.app_mode.as_str())),
        ("__GOOGLE_CLIENT_ID__", json!(google_client_id)),
        ("__SINGLE_TENANT__", json!(cfg.single_tenant)),
        ("__EMBEDDINGS_AVAILABLE__", json!(cfg.embeddings_available)),
        (
            "__UMAMI_WEBSITE_ID__",
            json!(cfg.umami_website_id.as_deref().unwrap_or("")),
        ),
        (
            "__UMAMI_SCRIPT_SRC__",
            json!(cfg.umami_script_src.as_deref().unwrap_or("")),
        ),
        (
            "__UMAMI_DOMAINS__",
            json!(cfg.umami_domains.as_deref().unwrap_or("")),
        ),
        ("__UMAMI_TAG__", json!(cfg.umami_tag)),
    ];

    let mut js = String::with_capacity(512);
    for (key, value) in entries {
        js.push_str("window.");
        js.push_str(key);
        js.push('=');
        js.push_str(&json_for_js_literal(&value));
        js.push_str(";\n");
    }
    js
}

/// `GET /config.js` -> dynamic runtime configuration script for the SPA.
pub async fn config_js_handler(State(state): State<AppState>) -> Response {
    let cfg = FrontendConfig::from_env_with_auth(&state.auth);
    config_js_response(&cfg)
}

fn config_js_response(cfg: &FrontendConfig) -> Response {
    let body = render_config_js(cfg);
    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        )
        .header(
            CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_NO_STORE),
        )
        .header(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        )
        .header(CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ---------------------------------------------------------------------------
// robots.txt & sitemap.xml
// ---------------------------------------------------------------------------

async fn robots_txt_response(
    method: &Method,
    headers: &HeaderMap,
    cfg: &FrontendConfig,
    dist_dir: Option<&Path>,
) -> Response {
    if !cfg.demo_mode {
        let body = "User-agent: *\nDisallow: /\n";
        let resp_body = if *method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(body)
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )
            .header(
                CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL_ROBOTS),
            )
            .header(
                HeaderName::from_static("x-robots-tag"),
                HeaderValue::from_static("noindex, nofollow"),
            )
            .header(
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            )
            .header(CONTENT_LENGTH, body.len())
            .body(resp_body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    if let Some(dir) = dist_dir {
        if let Ok(resolved) = resolve_safe_static_path(dir, "robots.txt") {
            return serve_resolved_file(resolved, CACHE_CONTROL_STATIC, method, headers).await;
        }
    }

    let mut body = String::from("User-agent: *\nAllow: /\n");
    if let Some(origin) = cfg
        .public_site_url
        .as_deref()
        .or(cfg.app_public_url.as_deref())
        .and_then(extract_http_origin)
    {
        body.push_str(&format!("\nSitemap: {origin}/sitemap.xml\n"));
    }
    let len = body.len();
    let resp_body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )
        .header(
            CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL_ROBOTS),
        )
        .header(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        )
        .header(CONTENT_LENGTH, len)
        .body(resp_body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn sitemap_xml_response(
    method: &Method,
    headers: &HeaderMap,
    cfg: &FrontendConfig,
    dist_dir: Option<&Path>,
) -> Response {
    if cfg.demo_mode {
        if let Some(dir) = dist_dir {
            if let Ok(resolved) = resolve_safe_static_path(dir, "sitemap.xml") {
                return serve_resolved_file(resolved, CACHE_CONTROL_STATIC, method, headers).await;
            }
        }
    }

    let body = "Not found\n";
    let resp_body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )
        .header(CONTENT_LENGTH, body.len())
        .body(resp_body)
        .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response())
}

/// `GET/HEAD /robots.txt` -> Runtime Host disallows indexing; demo site serves public `robots.txt`.
pub async fn robots_txt_handler(method: Method, headers: HeaderMap) -> Response {
    let cfg = FrontendConfig::from_env();
    let dist_dir = resolve_frontend_dist_dir();
    robots_txt_response(&method, &headers, &cfg, dist_dir.as_deref()).await
}

/// `GET/HEAD /sitemap.xml` -> 404 on Runtime Hosts; serves `dist/sitemap.xml` on demo site.
pub async fn sitemap_xml_handler(method: Method, headers: HeaderMap) -> Response {
    let cfg = FrontendConfig::from_env();
    let dist_dir = resolve_frontend_dist_dir();
    sitemap_xml_response(&method, &headers, &cfg, dist_dir.as_deref()).await
}

// ---------------------------------------------------------------------------
// Public macOS desktop download proxy (/download/macos)
// ---------------------------------------------------------------------------

struct MacosDownloadCandidate {
    asset_name: &'static str,
    filename: &'static str,
    media_type: &'static str,
}

const MACOS_DOWNLOAD_CANDIDATES: &[MacosDownloadCandidate] = &[
    MacosDownloadCandidate {
        asset_name: "Longhouse-macos-arm64.dmg",
        filename: "Longhouse-macos-arm64.dmg",
        media_type: "application/x-apple-diskimage",
    },
    MacosDownloadCandidate {
        asset_name: "Longhouse-macos-arm64.zip",
        filename: "Longhouse-macos-arm64.zip",
        media_type: "application/zip",
    },
    MacosDownloadCandidate {
        asset_name: "longhouse-local-health-app-darwin-arm64.zip",
        filename: "Longhouse-macos-arm64.zip",
        media_type: "application/zip",
    },
];

fn download_http_client() -> Result<&'static reqwest::Client, reqwest::Error> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(PUBLIC_DOWNLOAD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(_) => reqwest::Client::builder().build().map(|_| unreachable!()),
    }
}

async fn download_macos_from_base_url(client: &reqwest::Client, base_url: &str) -> Response {
    let trimmed_base = base_url.trim_end_matches('/');
    for candidate in MACOS_DOWNLOAD_CANDIDATES {
        let url = format!("{trimmed_base}/{}", candidate.asset_name);
        let upstream = match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(_) | Err(_) => continue,
        };

        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, HeaderValue::from_static(candidate.media_type))
            .header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
            .header(
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", candidate.filename),
            );

        for name in [CONTENT_LENGTH, ETAG, LAST_MODIFIED] {
            if let Some(val) = upstream.headers().get(&name) {
                builder = builder.header(name, val.clone());
            }
        }

        let stream = upstream.bytes_stream().map_err(std::io::Error::other);
        return builder
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "code": "download_unavailable",
                "message": "macOS download is temporarily unavailable",
            }
        })),
    )
        .into_response()
}

/// `GET /download/macos` -> streams the latest macOS desktop bundle from GitHub Releases,
/// falling back from DMG to canonical ZIP to legacy ZIP (exact parity with `public_downloads.py`).
pub async fn download_macos_handler() -> Response {
    let Ok(client) = download_http_client() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": {
                    "code": "download_unavailable",
                    "message": "macOS download is temporarily unavailable",
                }
            })),
        )
            .into_response();
    };
    download_macos_from_base_url(client, MACOS_DOWNLOAD_BASE_URL).await
}

// ---------------------------------------------------------------------------
// Short session links (/s/{prefix} and /s/{prefix}/preview)
// ---------------------------------------------------------------------------

enum BrowserAuthResult {
    Owner(i64),
    DelegateToUpstream,
    Http(StatusCode, Value),
}

async fn authorize_browser(headers: &HeaderMap, state: &AppState) -> BrowserAuthResult {
    match authenticate_headers(headers, &state.auth) {
        AuthOutcome::Authenticated { owner_id } => BrowserAuthResult::Owner(owner_id),
        AuthOutcome::DeviceToken(raw_token) => {
            match resolve_device_token_raw(&raw_token, state).await {
                Ok(principal) => BrowserAuthResult::Owner(principal.owner_id),
                Err((code, body)) => BrowserAuthResult::Http(code, body),
            }
        }
        AuthOutcome::DelegateToUpstream => {
            if state.upstream.is_some() {
                BrowserAuthResult::DelegateToUpstream
            } else {
                BrowserAuthResult::Http(
                    StatusCode::UNAUTHORIZED,
                    json!({"detail": "Browser session authentication required"}),
                )
            }
        }
        AuthOutcome::Unauthorized(reason) => BrowserAuthResult::Http(
            StatusCode::UNAUTHORIZED,
            json!({"detail": format!("Not authenticated ({reason})")}),
        ),
    }
}

fn clean_short_prefix(prefix: &str) -> Option<String> {
    let cleaned = prefix.trim().to_ascii_lowercase();
    if cleaned.len() < SHORT_LINK_MIN_PREFIX || cleaned.len() > SHORT_LINK_MAX_PREFIX {
        return None;
    }
    if cleaned
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
    {
        Some(cleaned)
    } else {
        None
    }
}

fn is_safe_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 64
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn redirect_302(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header(LOCATION, location)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::FOUND.into_response())
}

/// `GET /s/{prefix}` -> resolves an 8+ hex char session prefix to `/timeline/{session_id}`,
/// falling back to `/timeline` on missing, invalid, or ambiguous prefixes.
pub async fn short_session_link_handler(
    State(state): State<AppState>,
    AxumPath(prefix): AxumPath<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };

    let Some(cleaned) = clean_short_prefix(&prefix) else {
        return redirect_302("/timeline");
    };

    let resolution = match state
        .catalog
        .call(
            "session.prefix.resolve.v2",
            json!({
                "prefix": cleaned,
                "owner_id": owner_id,
            }),
        )
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": format!("Catalog read unavailable: {err}")})),
            )
                .into_response();
        }
    };

    if resolution.get("status").and_then(Value::as_str) == Some("unique") {
        if let Some(session_id) = resolution
            .pointer("/session/session_id")
            .and_then(Value::as_str)
            .filter(|sid| is_safe_session_id(sid))
        {
            return redirect_302(&format!("/timeline/{session_id}"));
        }
    }

    redirect_302("/timeline")
}

/// `GET /s/{prefix}/preview` -> owner-scoped safe metadata JSON for a short session link.
///
/// Emits only `session_id`, `provider`, `device_name`, `started_at`, `ended_at`, and
/// `owner_display_name` (never `owner_email_local`, `project`, `cwd`, or transcript fields).
pub async fn short_session_link_preview_handler(
    State(state): State<AppState>,
    AxumPath(prefix): AxumPath<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };

    let Some(cleaned) = clean_short_prefix(&prefix) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Session not found"})),
        )
            .into_response();
    };

    let resolution = match state
        .catalog
        .call(
            "session.prefix.resolve.v2",
            json!({
                "prefix": cleaned,
                "owner_id": owner_id,
            }),
        )
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": format!("Catalog read unavailable: {err}")})),
            )
                .into_response();
        }
    };

    if resolution.get("status").and_then(Value::as_str) != Some("unique") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Session not found"})),
        )
            .into_response();
    }

    let payload = json!({
        "session_id": resolution.pointer("/session/session_id").cloned().unwrap_or(Value::Null),
        "provider": resolution.pointer("/session/provider").cloned().unwrap_or(Value::Null),
        "device_name": resolution.pointer("/session/device_name").cloned().unwrap_or(Value::Null),
        "started_at": resolution.pointer("/session/started_at").cloned().unwrap_or(Value::Null),
        "ended_at": resolution.pointer("/session/ended_at").cloned().unwrap_or(Value::Null),
        "owner_display_name": resolution.pointer("/owner/display_name").cloned().unwrap_or(Value::Null),
    });

    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    resp
}

// ---------------------------------------------------------------------------
// Static file serving, path security, MIME types, ETag / If-None-Match
// ---------------------------------------------------------------------------

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a single path segment for defense-in-depth traversal validation.
fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn validate_relative_segments(raw_rel_path: &str) -> Result<Vec<&str>, StatusCode> {
    if raw_rel_path.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    if raw_rel_path.starts_with('/')
        || raw_rel_path.contains('\0')
        || raw_rel_path.contains('\\')
        || raw_rel_path.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(StatusCode::FORBIDDEN);
    }

    let mut segments = Vec::new();
    for seg in raw_rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(StatusCode::FORBIDDEN);
        }
        // Also reject percent-encoded traversal (`%2e%2e`, `%2f`, `%5c`, `%00`)
        // in case a caller passes an un-decoded relative path.
        let decoded = percent_decode_bytes(seg);
        if decoded == b"."
            || decoded == b".."
            || decoded
                .iter()
                .any(|&b| b == 0 || b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        segments.push(seg);
    }

    for comp in Path::new(raw_rel_path).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(StatusCode::FORBIDDEN);
        }
    }

    Ok(segments)
}

/// Strictly resolve `raw_rel_path` under `root`, rejecting traversal (`..`, `%2e%2e`),
/// null bytes, absolute paths, and symlink escapes outside `canonicalize(root)`.
pub fn resolve_safe_static_path(root: &Path, raw_rel_path: &str) -> Result<PathBuf, StatusCode> {
    let segments = validate_relative_segments(raw_rel_path)?;

    let canonical_root = std::fs::canonicalize(root).map_err(|_| StatusCode::NOT_FOUND)?;
    let mut candidate = canonical_root.clone();
    for seg in segments {
        candidate.push(seg);
    }

    let canonical_file = std::fs::canonicalize(&candidate).map_err(|_| StatusCode::NOT_FOUND)?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err(StatusCode::FORBIDDEN);
    }
    if !canonical_file.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(canonical_file)
}

/// Accurate MIME type mapping for frontend and static assets.
pub fn content_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("json" | "webmanifest" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("xml") => "application/xml; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Compute a deterministic strong quoted ETag (`"<32-hex>"`) from response bytes.
pub fn compute_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(34);
    out.push('"');
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out.push('"');
    out
}

/// RFC 9110 weak-comparison matching for `If-None-Match`.
pub fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let target = etag.strip_prefix("W/").unwrap_or(etag);
    for raw_hdr in headers.get_all(IF_NONE_MATCH) {
        let Ok(raw) = raw_hdr.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed == "*" {
                return true;
            }
            let candidate = trimmed.strip_prefix("W/").unwrap_or(trimmed);
            if candidate == target {
                return true;
            }
        }
    }
    false
}

const HTML_CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self' ws: wss: https:; frame-ancestors 'none'; base-uri 'self'; object-src 'none'";

fn apply_html_security_headers(
    mut builder: axum::http::response::Builder,
    content_type: &str,
) -> axum::http::response::Builder {
    if content_type.starts_with("text/html") {
        builder = builder
            .header(
                HeaderName::from_static("x-frame-options"),
                HeaderValue::from_static("DENY"),
            )
            .header(
                HeaderName::from_static("referrer-policy"),
                HeaderValue::from_static("strict-origin-when-cross-origin"),
            )
            .header(
                HeaderName::from_static("permissions-policy"),
                HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
            )
            .header(
                HeaderName::from_static("content-security-policy"),
                HeaderValue::from_static(HTML_CONTENT_SECURITY_POLICY),
            );
    }
    builder
}

fn build_bytes_response(
    bytes: Vec<u8>,
    content_type: &'static str,
    cache_control: &'static str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let etag = compute_etag(&bytes);
    if if_none_match_matches(headers, &etag) {
        let builder = apply_html_security_headers(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(ETAG, etag)
                .header(CACHE_CONTROL, HeaderValue::from_static(cache_control))
                .header(
                    HeaderName::from_static("x-content-type-options"),
                    HeaderValue::from_static("nosniff"),
                ),
            content_type,
        );
        return builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
    }

    let len = bytes.len();
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };

    apply_html_security_headers(
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, HeaderValue::from_static(content_type))
            .header(CACHE_CONTROL, HeaderValue::from_static(cache_control))
            .header(ETAG, etag)
            .header(
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            )
            .header(CONTENT_LENGTH, len),
        content_type,
    )
    .body(body)
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_resolved_file(
    path: PathBuf,
    cache_control: &'static str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let content_type = content_type_for_path(&path);
    let read_res = tokio::task::spawn_blocking(move || std::fs::read(&path)).await;
    match read_res {
        Ok(Ok(bytes)) => build_bytes_response(bytes, content_type, cache_control, method, headers),
        Ok(Err(_)) => (StatusCode::NOT_FOUND, "Not Found").into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub async fn serve_static_from_dir(
    root: PathBuf,
    rel_path: String,
    cache_control: &'static str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let resolved =
        tokio::task::spawn_blocking(move || resolve_safe_static_path(&root, &rel_path)).await;
    match resolved {
        Ok(Ok(file_path)) => serve_resolved_file(file_path, cache_control, method, headers).await,
        Ok(Err(code)) => (
            code,
            if code == StatusCode::FORBIDDEN {
                "Forbidden"
            } else {
                "Not Found"
            },
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn resolve_static_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(raw) = std::env::var("LONGHOUSE_STATIC_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(PathBuf::from("/app/static"));
    candidates.push(PathBuf::from("static"));
    candidates.into_iter().find(|d| d.is_dir())
}

/// `GET/HEAD /assets/{*path}` -> Vite hashed bundle assets with immutable 1-year caching.
pub async fn assets_static_handler(
    AxumPath(path): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(dist_dir) = resolve_frontend_dist_dir() else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let assets_dir = dist_dir.join("assets");
    if !assets_dir.is_dir() {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    serve_static_from_dir(assets_dir, path, CACHE_CONTROL_IMMUTABLE, &method, &headers).await
}

/// `GET/HEAD /frontend-static/{*path}` -> concrete files from `FRONTEND_DIST_DIR`.
pub async fn frontend_static_handler(
    AxumPath(path): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(dist_dir) = resolve_frontend_dist_dir() else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let cache = if path.starts_with("assets/") {
        CACHE_CONTROL_IMMUTABLE
    } else {
        CACHE_CONTROL_STATIC
    };
    serve_static_from_dir(dist_dir, path, cache, &method, &headers).await
}

/// `GET/HEAD /static/avatars/{*path}` -> user-uploaded avatars under `<tenant_data_dir>/avatars`.
pub async fn static_avatars_handler(
    State(state): State<AppState>,
    AxumPath(path): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let avatars_dir = state.data_dir.join("avatars");
    if !avatars_dir.is_dir() {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    serve_static_from_dir(avatars_dir, path, CACHE_CONTROL_STATIC, &method, &headers).await
}

/// `GET/HEAD /static/{*path}` -> general static files under `STATIC_DIR`.
pub async fn static_files_handler(
    AxumPath(path): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(static_dir) = resolve_static_dir() else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    serve_static_from_dir(static_dir, path, CACHE_CONTROL_STATIC, &method, &headers).await
}

// ---------------------------------------------------------------------------
// Prerendered pages, app shell HTML stripping, root & SPA fallback
// ---------------------------------------------------------------------------

/// Resolve a prerendered HTML page under `<dist_dir>/_prerender/<route>/index.html`
/// for demo/public-site mode only (parity with `server/zerg/frontend_pages.py:prerendered_page`).
pub fn prerendered_page(dist_dir: &Path, path: &str, app_mode: AppMode) -> Option<PathBuf> {
    if app_mode != AppMode::Demo {
        return None;
    }
    if path.contains('\0') || path.contains('\\') || path.contains("..") {
        return None;
    }

    let root = dist_dir.join(PRERENDER_DIR_NAME);
    let canonical_root = std::fs::canonicalize(&root).ok()?;

    let route = path.trim_matches('/');
    let mut candidate = canonical_root.clone();
    if !route.is_empty() {
        let segments = validate_relative_segments(route).ok()?;
        for seg in segments {
            candidate.push(seg);
        }
    }
    candidate.push("index.html");

    let canonical_page = std::fs::canonicalize(&candidate).ok()?;
    if canonical_page.starts_with(&canonical_root) && canonical_page.is_file() {
        Some(canonical_page)
    } else {
        None
    }
}

/// Strip the public site's marketing title and OpenGraph/Twitter/description meta tags
/// for non-demo Runtime Hosts (parity with `server/zerg/frontend_pages.py:app_shell_html`).
pub fn app_shell_html(index_html: &str) -> String {
    let with_plain_title = replace_first_title(index_html, APP_SHELL_TITLE);
    strip_marketing_meta_tags(&with_plain_title)
}

fn replace_first_title(html: &str, new_title: &str) -> String {
    let Some(open_idx) = html.find("<title>") else {
        return html.to_string();
    };
    let after_open = open_idx + "<title>".len();
    let Some(rel_close) = html[after_open..].find("</title>") else {
        return html.to_string();
    };
    let close_end = after_open + rel_close + "</title>".len();
    let mut out = String::with_capacity(html.len());
    out.push_str(&html[..open_idx]);
    out.push_str("<title>");
    out.push_str(new_title);
    out.push_str("</title>");
    out.push_str(&html[close_end..]);
    out
}

fn is_marketing_meta_key(val: &str) -> bool {
    if val == "description" {
        return true;
    }
    let rest = if let Some(r) = val.strip_prefix("og:") {
        r
    } else if let Some(r) = val.strip_prefix("twitter:") {
        r
    } else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
}

fn match_marketing_meta_tag_end(rest: &str) -> Option<usize> {
    // `rest` starts right at "<meta".
    let after_meta = rest.strip_prefix("<meta")?;
    let bytes = after_meta.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let tail = &after_meta[i..];
    let after_attr = tail
        .strip_prefix("name=\"")
        .or_else(|| tail.strip_prefix("property=\""))?;
    let quote_end = after_attr.find('"')?;
    let attr_val = &after_attr[..quote_end];
    if !is_marketing_meta_key(attr_val) {
        return None;
    }
    let close_rel = rest.find('>')?;
    Some(close_rel + 1)
}

fn strip_marketing_meta_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    let bytes = html.as_bytes();

    while pos < bytes.len() {
        let Some(rel_meta) = html[pos..].find("<meta") else {
            out.push_str(&html[pos..]);
            break;
        };
        let meta_start = pos + rel_meta;
        if let Some(tag_len) = match_marketing_meta_tag_end(&html[meta_start..]) {
            // Trim preceding spaces/tabs on the same line (matching `[ \t]*<meta...>\n?`).
            let mut trim_start = meta_start;
            while trim_start > pos && matches!(bytes[trim_start - 1], b' ' | b'\t') {
                trim_start -= 1;
            }
            out.push_str(&html[pos..trim_start]);
            let mut next_pos = meta_start + tag_len;
            if next_pos < bytes.len() && bytes[next_pos] == b'\n' {
                next_pos += 1;
            }
            pos = next_pos;
        } else {
            let advance = meta_start + "<meta".len();
            out.push_str(&html[pos..advance]);
            pos = advance;
        }
    }

    out
}

async fn serve_app_shell_file(
    index_path: PathBuf,
    demo_mode: bool,
    method: &Method,
    headers: &HeaderMap,
) -> Option<Response> {
    let raw = tokio::task::spawn_blocking(move || std::fs::read(&index_path))
        .await
        .ok()?
        .ok()?;

    let payload = if demo_mode {
        raw
    } else {
        match String::from_utf8(raw) {
            Ok(text) => app_shell_html(&text).into_bytes(),
            Err(err) => err.into_bytes(),
        }
    };

    Some(build_bytes_response(
        payload,
        "text/html; charset=utf-8",
        CACHE_CONTROL_NO_STORE,
        method,
        headers,
    ))
}

fn is_api_or_ws_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path == "/ws" || path.starts_with("/ws/")
}

fn is_static_mount_path(path: &str) -> bool {
    path == "/assets"
        || path.starts_with("/assets/")
        || path == "/static"
        || path.starts_with("/static/")
        || path == "/frontend-static"
        || path.starts_with("/frontend-static/")
}

async fn serve_root_with(
    dist_dir: Option<&Path>,
    cfg: &FrontendConfig,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    if let Some(dir) = dist_dir {
        if let Some(page) = prerendered_page(dir, "/", cfg.app_mode) {
            return serve_resolved_file(page, CACHE_CONTROL_NO_STORE, method, headers).await;
        }
        let index_path = dir.join("index.html");
        if let Some(resp) = serve_app_shell_file(index_path, cfg.demo_mode, method, headers).await {
            return resp;
        }
    }

    let body =
        serde_json::to_vec(&json!({"message": "Longhouse API is running"})).unwrap_or_default();
    let len = body.len();
    let resp_body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(CONTENT_LENGTH, len)
        .body(resp_body)
        .unwrap_or_else(|_| StatusCode::OK.into_response())
}

async fn serve_spa_fallback_with(
    dist_dir: Option<&Path>,
    cfg: &FrontendConfig,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Response {
    // Never serve `index.html` for API, WebSocket, or missing static asset paths.
    if is_api_or_ws_path(path) {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    }
    if is_static_mount_path(path) {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }

    if *method != Method::GET && *method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"detail": "Method Not Allowed"})),
        )
            .into_response();
    }

    let Some(dir) = dist_dir else {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response();
    };

    let rel_path = path.trim_start_matches('/');
    let is_private_robots_or_sitemap =
        !cfg.demo_mode && matches!(rel_path, "robots.txt" | "sitemap.xml");
    if !rel_path.is_empty()
        && rel_path != "index.html"
        && rel_path != PRERENDER_DIR_NAME
        && !rel_path.starts_with("_prerender/")
        && !is_private_robots_or_sitemap
        && !path.contains("..")
        && !path.starts_with("//")
    {
        if let Ok(resolved) = resolve_safe_static_path(dir, rel_path) {
            let cache = if rel_path.starts_with("assets/") {
                CACHE_CONTROL_IMMUTABLE
            } else {
                CACHE_CONTROL_STATIC
            };
            return serve_resolved_file(resolved, cache, method, headers).await;
        }
    }

    if let Some(page) = prerendered_page(dir, path, cfg.app_mode) {
        return serve_resolved_file(page, CACHE_CONTROL_NO_STORE, method, headers).await;
    }

    let index_path = dir.join("index.html");
    if let Some(resp) = serve_app_shell_file(index_path, cfg.demo_mode, method, headers).await {
        return resp;
    }

    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
}

/// `GET/HEAD /` -> serves prerendered root (demo), stripped SPA shell (Runtime Host),
/// or JSON health banner when `FRONTEND_DIST_DIR` is absent.
pub async fn root_handler(method: Method, headers: HeaderMap) -> Response {
    let cfg = FrontendConfig::from_env();
    let dist_dir = resolve_frontend_dist_dir();
    serve_root_with(dist_dir.as_deref(), &cfg, &method, &headers).await
}

/// SPA catch-all fallback handler for single-binary mode.
///
/// Serves concrete static files in `FRONTEND_DIST_DIR`, prerendered pages (demo mode),
/// or `index.html`, while returning strict `404` for `/api/*`, `/ws`, `/assets/*`,
/// `/static/*`, and `/frontend-static/*`.
pub async fn spa_fallback_handler(req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let headers = req.headers().clone();
    let cfg = FrontendConfig::from_env();
    let dist_dir = resolve_frontend_dist_dir();
    serve_spa_fallback_with(dist_dir.as_deref(), &cfg, &method, &path, &headers).await
}

/// Mountable sub-router containing all frontend, config, robots/sitemap, download,
/// short-link, and static asset routes.
///
/// Coordinator wiring in `main.rs` (single-binary mode):
/// ```ignore
/// router = router
///     .merge(routes_frontend::frontend_routes())
///     .fallback(routes_frontend::spa_fallback_handler);
/// ```
pub fn frontend_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(root_handler))
        .route("/config.js", get(config_js_handler))
        .route("/robots.txt", get(robots_txt_handler))
        .route("/sitemap.xml", get(sitemap_xml_handler))
        .route("/download/macos", get(download_macos_handler))
        .route("/s/{prefix}", get(short_session_link_handler))
        .route(
            "/s/{prefix}/preview",
            get(short_session_link_preview_handler),
        )
        .route("/assets/{*path}", get(assets_static_handler))
        .route("/frontend-static/{*path}", get(frontend_static_handler))
        .route("/static/avatars/{*path}", get(static_avatars_handler))
        .route("/static/{*path}", get(static_files_handler))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-frontend-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_dist_fixture(root: &Path) {
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::create_dir_all(root.join("fonts")).unwrap();
        std::fs::create_dir_all(root.join("_prerender/docs/quickstart")).unwrap();
        std::fs::write(
            root.join("index.html"),
            r##"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <title>Longhouse | Search and control coding sessions across machines</title>
    <meta
      name="description"
      content="Marketing copy here."
    />
    <meta name="theme-color" content="#120B09" />
    <meta property="og:title" content="Longhouse | Marketing" />
    <meta property="og:image:width" content="1200" />
    <meta name="twitter:card" content="summary_large_image" />
  </head>
  <body><div id="react-root"></div></body>
</html>
"##,
        )
        .unwrap();
        std::fs::write(root.join("assets/app-123.js"), "console.log('ok');").unwrap();
        std::fs::write(root.join("assets/style-123.css"), "body{color:#fff}").unwrap();
        std::fs::write(root.join("favicon.ico"), b"ICO-DATA").unwrap();
        std::fs::write(root.join("fonts/inter.woff2"), b"WOFF2-DATA").unwrap();
        std::fs::write(root.join("robots.txt"), "User-agent: *\nAllow: /\n").unwrap();
        std::fs::write(
            root.join("sitemap.xml"),
            "<?xml version=\"1.0\"?><urlset></urlset>\n",
        )
        .unwrap();
        std::fs::write(
            root.join("_prerender/index.html"),
            "<html><title>Prerender Root</title></html>",
        )
        .unwrap();
        std::fs::write(
            root.join("_prerender/docs/quickstart/index.html"),
            "<html><title>Quickstart</title></html>",
        )
        .unwrap();
    }

    #[test]
    fn config_js_matches_python_contract_and_escapes_xss() {
        let mut env_map = HashMap::new();
        env_map.insert(
            "APP_PUBLIC_URL",
            "https://longhouse.ai/timeline".to_string(),
        );
        env_map.insert("GOOGLE_CLIENT_ID", "gid-</script><img src=x>".to_string());
        env_map.insert("SINGLE_TENANT", "1".to_string());
        env_map.insert("UMAMI_WEBSITE_ID", "site-123".to_string());
        env_map.insert(
            "UMAMI_SCRIPT_SRC",
            "https://u.example/s.js?a=1&b=2".to_string(),
        );
        env_map.insert("UMAMI_DOMAINS", "longhouse.ai".to_string());
        env_map.insert("UMAMI_TAG", "prod".to_string());

        let cfg = FrontendConfig::from_lookup(|k| env_map.get(k).cloned(), false, false);
        let js = render_config_js(&cfg);

        assert!(js.contains("window.API_BASE_URL=\"/api\";\n"));
        assert!(js.contains("window.WS_BASE_URL=\"wss://longhouse.ai\";\n"));
        assert!(js.contains("window.__APP_MODE__=\"production\";\n"));
        assert!(js.contains("window.__SINGLE_TENANT__=true;\n"));
        assert!(js.contains("window.__EMBEDDINGS_AVAILABLE__=true;\n"));
        assert!(js.contains("window.__UMAMI_WEBSITE_ID__=\"site-123\";\n"));
        assert!(js.contains("window.__UMAMI_TAG__=\"prod\";\n"));

        // Must never contain raw </script>, <, >, or & inside generated JS.
        assert!(!js.contains("</script>"));
        assert!(!js.contains('<'));
        assert!(!js.contains('>'));
        assert!(!js.contains('&'));
        assert!(js.contains("\\u003c/script\\u003e\\u003cimg src=x\\u003e"));
        assert!(js.contains("a=1\\u0026b=2"));

        // Explicit empty UMAMI_* must not fall back to VITE_UMAMI_*.
        let mut empty_override = HashMap::new();
        empty_override.insert("UMAMI_WEBSITE_ID", String::new());
        empty_override.insert("VITE_UMAMI_WEBSITE_ID", "legacy-site".to_string());
        empty_override.insert("CONTROL_PLANE_URL", "https://cp.longhouse.ai".to_string());
        empty_override.insert("GOOGLE_CLIENT_ID", "should-be-hidden".to_string());
        let cfg2 = FrontendConfig::from_lookup(|k| empty_override.get(k).cloned(), false, false);
        let js2 = render_config_js(&cfg2);
        assert!(js2.contains("window.__UMAMI_WEBSITE_ID__=\"\";\n"));
        assert!(js2.contains("window.__GOOGLE_CLIENT_ID__=\"\";\n"));

        // Verify response headers.
        let resp = config_js_response(&cfg);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        assert!(resp
            .headers()
            .get(CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("no-store"));
    }

    #[test]
    fn static_path_validation_blocks_traversal_encoded_dots_nulls_and_symlink_escapes() {
        let base = make_temp_dir("traversal");
        let root = base.join("assets");
        let outside = base.join("secret.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ok.js"), "ok").unwrap();
        std::fs::write(&outside, "top-secret").unwrap();

        assert!(resolve_safe_static_path(&root, "ok.js").is_ok());
        assert_eq!(
            resolve_safe_static_path(&root, "../secret.txt"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            resolve_safe_static_path(&root, "%2e%2e/secret.txt"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            resolve_safe_static_path(&root, "sub/../../secret.txt"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            resolve_safe_static_path(&root, "/etc/passwd"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            resolve_safe_static_path(&root, "ok.js\0.png"),
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            resolve_safe_static_path(&root, "missing.js"),
            Err(StatusCode::NOT_FOUND)
        );

        #[cfg(unix)]
        {
            let link_path = root.join("escape.js");
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            assert_eq!(
                resolve_safe_static_path(&root, "escape.js"),
                Err(StatusCode::FORBIDDEN)
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mime_types_cover_all_web_asset_extensions() {
        assert_eq!(
            content_type_for_path(Path::new("app.js")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("chunk.MJS")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("styles.css")),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("manifest.json")),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("app.js.map")),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("logo.svg")),
            "image/svg+xml"
        );
        assert_eq!(content_type_for_path(Path::new("pic.png")), "image/png");
        assert_eq!(content_type_for_path(Path::new("a.jpg")), "image/jpeg");
        assert_eq!(content_type_for_path(Path::new("b.jpeg")), "image/jpeg");
        assert_eq!(content_type_for_path(Path::new("hero.webp")), "image/webp");
        assert_eq!(
            content_type_for_path(Path::new("favicon.ico")),
            "image/x-icon"
        );
        assert_eq!(
            content_type_for_path(Path::new("inter.woff2")),
            "font/woff2"
        );
        assert_eq!(content_type_for_path(Path::new("inter.woff")), "font/woff");
        assert_eq!(
            content_type_for_path(Path::new("core.wasm")),
            "application/wasm"
        );
        assert_eq!(
            content_type_for_path(Path::new("notes.txt")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("archive.bin")),
            "application/octet-stream"
        );
    }

    #[tokio::test]
    async fn static_serving_sets_cache_headers_etag_304_and_head() {
        let dist = make_temp_dir("static-etag");
        build_dist_fixture(&dist);

        let assets_dir = dist.join("assets");
        let resp = serve_static_from_dir(
            assets_dir.clone(),
            "app-123.js".to_string(),
            CACHE_CONTROL_IMMUTABLE,
            &Method::GET,
            &HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get(CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"console.log('ok');");

        // Matching If-None-Match -> 304 Not Modified with empty body.
        let mut inm_headers = HeaderMap::new();
        inm_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let resp_304 = serve_static_from_dir(
            assets_dir.clone(),
            "app-123.js".to_string(),
            CACHE_CONTROL_IMMUTABLE,
            &Method::GET,
            &inm_headers,
        )
        .await;
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp_304.headers().get(ETAG).unwrap(), etag.as_str());
        assert!(to_bytes(resp_304.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        // Weak ETag comparison also returns 304.
        let mut weak_headers = HeaderMap::new();
        weak_headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("W/{etag}")).unwrap(),
        );
        let resp_weak_304 = serve_static_from_dir(
            assets_dir.clone(),
            "app-123.js".to_string(),
            CACHE_CONTROL_IMMUTABLE,
            &Method::GET,
            &weak_headers,
        )
        .await;
        assert_eq!(resp_weak_304.status(), StatusCode::NOT_MODIFIED);

        // HEAD returns headers + Content-Length without body.
        let head_resp = serve_static_from_dir(
            assets_dir,
            "app-123.js".to_string(),
            CACHE_CONTROL_IMMUTABLE,
            &Method::HEAD,
            &HeaderMap::new(),
        )
        .await;
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(head_resp.headers().get(CONTENT_LENGTH).unwrap(), "18");
        assert!(to_bytes(head_resp.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn robots_and_sitemap_match_runtime_host_and_demo_modes_for_get_and_head() {
        let dist = make_temp_dir("robots");
        build_dist_fixture(&dist);

        // Runtime Host (production / non-demo)
        let prod_cfg = FrontendConfig::from_lookup(|_| None, false, false);
        let robots_get =
            robots_txt_response(&Method::GET, &HeaderMap::new(), &prod_cfg, Some(&dist)).await;
        assert_eq!(robots_get.status(), StatusCode::OK);
        assert_eq!(
            robots_get.headers().get("x-robots-tag").unwrap(),
            "noindex, nofollow"
        );
        assert_eq!(
            to_bytes(robots_get.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"User-agent: *\nDisallow: /\n"
        );

        let robots_head =
            robots_txt_response(&Method::HEAD, &HeaderMap::new(), &prod_cfg, Some(&dist)).await;
        assert_eq!(robots_head.status(), StatusCode::OK);
        assert!(to_bytes(robots_head.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        let sitemap_get =
            sitemap_xml_response(&Method::GET, &HeaderMap::new(), &prod_cfg, Some(&dist)).await;
        assert_eq!(sitemap_get.status(), StatusCode::NOT_FOUND);
        let sitemap_head =
            sitemap_xml_response(&Method::HEAD, &HeaderMap::new(), &prod_cfg, Some(&dist)).await;
        assert_eq!(sitemap_head.status(), StatusCode::NOT_FOUND);
        assert!(to_bytes(sitemap_head.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        // Demo / public site mode serves dist/robots.txt and dist/sitemap.xml
        let demo_cfg = FrontendConfig::from_lookup(
            |k| (k == "DEMO_MODE").then(|| "1".to_string()),
            false,
            false,
        );
        let demo_robots =
            robots_txt_response(&Method::GET, &HeaderMap::new(), &demo_cfg, Some(&dist)).await;
        assert_eq!(demo_robots.status(), StatusCode::OK);
        assert!(demo_robots.headers().get("x-robots-tag").is_none());
        assert_eq!(
            to_bytes(demo_robots.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"User-agent: *\nAllow: /\n"
        );

        let demo_sitemap =
            sitemap_xml_response(&Method::GET, &HeaderMap::new(), &demo_cfg, Some(&dist)).await;
        assert_eq!(demo_sitemap.status(), StatusCode::OK);
        assert_eq!(
            demo_sitemap.headers().get(CONTENT_TYPE).unwrap(),
            "application/xml; charset=utf-8"
        );

        let demo_sitemap_head =
            sitemap_xml_response(&Method::HEAD, &HeaderMap::new(), &demo_cfg, Some(&dist)).await;
        assert_eq!(demo_sitemap_head.status(), StatusCode::OK);
        assert!(to_bytes(demo_sitemap_head.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());

        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn spa_fallback_serves_shell_for_routes_and_returns_404_for_api_ws_and_missing_assets() {
        let dist = make_temp_dir("spa");
        build_dist_fixture(&dist);

        let prod_cfg = FrontendConfig::from_lookup(|_| None, false, false);

        // Client-side SPA route -> stripped app shell with no-cache / no-store
        let empty_headers = HeaderMap::new();
        let resp = serve_spa_fallback_with(
            Some(&dist),
            &prod_cfg,
            &Method::GET,
            "/timeline/123",
            &empty_headers,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(resp
            .headers()
            .get(CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("no-cache"));
        let html =
            String::from_utf8(to_bytes(resp.into_body(), 8192).await.unwrap().to_vec()).unwrap();
        assert!(html.contains("<title>Longhouse</title>"));
        assert!(!html.contains("Marketing copy here."));
        assert!(!html.contains("og:title"));
        assert!(!html.contains("twitter:card"));
        assert!(html.contains("theme-color"));

        // Concrete static file in dist root -> served with static cache header
        let favicon_resp = serve_spa_fallback_with(
            Some(&dist),
            &prod_cfg,
            &Method::GET,
            "/favicon.ico",
            &empty_headers,
        )
        .await;
        assert_eq!(favicon_resp.status(), StatusCode::OK);
        assert_eq!(
            favicon_resp.headers().get(CONTENT_TYPE).unwrap(),
            "image/x-icon"
        );
        assert_eq!(
            favicon_resp.headers().get(CACHE_CONTROL).unwrap(),
            CACHE_CONTROL_STATIC
        );

        // Demo mode serves prerendered page for /docs/quickstart
        let demo_cfg = FrontendConfig::from_lookup(
            |k| (k == "APP_MODE").then(|| "demo".to_string()),
            false,
            false,
        );
        let docs_resp = serve_spa_fallback_with(
            Some(&dist),
            &demo_cfg,
            &Method::GET,
            "/docs/quickstart",
            &empty_headers,
        )
        .await;
        assert_eq!(docs_resp.status(), StatusCode::OK);
        let docs_html = String::from_utf8(
            to_bytes(docs_resp.into_body(), 8192)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(docs_html.contains("<title>Quickstart</title>"));

        // CRITICAL: /api/*, /ws, and missing /assets/* MUST return 404 (never index.html)
        for (uri, expect_json) in [
            ("/api/nonexistent", true),
            ("/api", true),
            ("/ws", true),
            ("/ws/events", true),
            ("/assets/missing.js", false),
            ("/static/missing.png", false),
            ("/frontend-static/missing.js", false),
        ] {
            let resp =
                serve_spa_fallback_with(Some(&dist), &prod_cfg, &Method::GET, uri, &empty_headers)
                    .await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "uri={uri}");
            let body = to_bytes(resp.into_body(), 4096).await.unwrap();
            assert!(
                !String::from_utf8_lossy(&body).contains("react-root"),
                "must never serve index.html for {uri}"
            );
            if expect_json {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(parsed["detail"], "Not Found");
            }
        }

        // Backend-only mode (no FRONTEND_DIST_DIR): root returns JSON banner, fallback returns 404
        let root_no_dist = serve_root_with(None, &prod_cfg, &Method::GET, &HeaderMap::new()).await;
        assert_eq!(root_no_dist.status(), StatusCode::OK);
        let root_json: Value =
            serde_json::from_slice(&to_bytes(root_no_dist.into_body(), 1024).await.unwrap())
                .unwrap();
        assert_eq!(root_json["message"], "Longhouse API is running");

        let spa_no_dist = serve_spa_fallback_with(
            None,
            &prod_cfg,
            &Method::GET,
            "/timeline/123",
            &empty_headers,
        )
        .await;
        assert_eq!(spa_no_dist.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dist);
    }

    #[tokio::test]
    async fn download_macos_streams_dmg_falls_back_to_zip_and_returns_503_when_all_fail() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mock_app = Router::new()
            .route(
                "/dmg-ok/Longhouse-macos-arm64.dmg",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(ETAG, "\"dmg-etag\"")
                        .body(Body::from("dmg-bytes"))
                        .unwrap()
                }),
            )
            .route(
                "/zip-fallback/Longhouse-macos-arm64.zip",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from("zip-bytes"))
                        .unwrap()
                }),
            );

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let client = reqwest::Client::new();

        // 1. Prefers DMG when available
        let dmg_resp =
            download_macos_from_base_url(&client, &format!("http://{addr}/dmg-ok")).await;
        assert_eq!(dmg_resp.status(), StatusCode::OK);
        assert_eq!(
            dmg_resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/x-apple-diskimage"
        );
        assert_eq!(
            dmg_resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"Longhouse-macos-arm64.dmg\""
        );
        assert_eq!(dmg_resp.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(dmg_resp.headers().get(ETAG).unwrap(), "\"dmg-etag\"");
        assert_eq!(
            to_bytes(dmg_resp.into_body(), 1024).await.unwrap().as_ref(),
            b"dmg-bytes"
        );

        // 2. Falls back to canonical ZIP when DMG 404s
        let zip_resp =
            download_macos_from_base_url(&client, &format!("http://{addr}/zip-fallback")).await;
        assert_eq!(zip_resp.status(), StatusCode::OK);
        assert_eq!(
            zip_resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/zip"
        );
        assert_eq!(
            zip_resp.headers().get(CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"Longhouse-macos-arm64.zip\""
        );
        assert_eq!(
            to_bytes(zip_resp.into_body(), 1024).await.unwrap().as_ref(),
            b"zip-bytes"
        );

        // 3. Returns 503 with structured detail when all candidates fail
        let fail_resp = download_macos_from_base_url(&client, &format!("http://{addr}/none")).await;
        assert_eq!(fail_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value =
            serde_json::from_slice(&to_bytes(fail_resp.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(body["detail"]["code"], "download_unavailable");

        server_task.abort();
    }

    #[tokio::test]
    async fn axum_router_dispatches_static_wildcards_and_rejects_percent_encoded_traversal() {
        let base = make_temp_dir("axum-wild");
        let assets = base.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("bundle.js"), "export default 1;").unwrap();
        std::fs::write(base.join("secret.txt"), "nope").unwrap();

        let assets_clone = assets.clone();
        let app =
            Router::new().route(
                "/assets/{*path}",
                get(
                    move |AxumPath(p): AxumPath<String>, m: Method, h: HeaderMap| {
                        let dir = assets_clone.clone();
                        async move {
                            serve_static_from_dir(dir, p, CACHE_CONTROL_IMMUTABLE, &m, &h).await
                        }
                    },
                ),
            );

        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        // Encoded traversal `/assets/%2e%2e/secret.txt` must be rejected (never 200).
        let trav = app
            .oneshot(
                Request::builder()
                    .uri("/assets/%2e%2e/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trav.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn short_prefix_validation_enforces_min_length_and_hex_charset() {
        assert_eq!(clean_short_prefix("111A5A5D"), Some("111a5a5d".to_string()));
        assert_eq!(
            clean_short_prefix("111a5a5d-1234-5678-90ab-cdef12345678"),
            Some("111a5a5d-1234-5678-90ab-cdef12345678".to_string())
        );
        assert_eq!(clean_short_prefix("1234567"), None); // < 8 chars
        assert_eq!(clean_short_prefix("zzzznotahex"), None);
        assert_eq!(clean_short_prefix(""), None);
        assert_eq!(clean_short_prefix(&"a".repeat(37)), None);
    }

    fn make_test_state(
        db_path: PathBuf,
        auth_disabled: bool,
        owner_id: i64,
    ) -> (crate::context::TenantContext, AppState) {
        let base_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let host = std::sync::Arc::new(
            crate::context::HostContext::new(crate::context::HostContextConfig {
                build_info: crate::routes_health::load_build_info().clone(),
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: crate::normalizer_pool::NormalizerPoolConfig::default(),
                embedder: crate::embedder::EmbedderConfig::default(),
            })
            .unwrap(),
        );
        let tenant = crate::context::TenantContext::open(
            host,
            crate::context::TenantConfig {
                tenant_id: "frontend-test".to_string(),
                catalog: crate::context::CatalogConfig::InProcess {
                    database_path: db_path,
                    runtime_boot_id: None,
                    embedding_projector_id: None,
                    writer_max_depth: 64,
                    writer_derived_max_depth: 16,
                    e2e_reset_enabled: false,
                },
                search: crate::context::SearchConfig::Disabled,
                objects_root: base_dir.join("objects-v2"),
                data_dir: base_dir.join("data"),
                upstream: None,
                auth: AuthConfig {
                    auth_disabled,
                    jwt_secret: Some("test-jwt-secret-1234567890".to_string()),
                    default_owner_id: owner_id,
                    control_plane_auth: false,
                },
                agents_rate_limit_max_requests: 600,
                default_list_days_back: 14,
                internal_api_secret: None,
                public_origin_configured: false,
                projectors: crate::projectors::ProjectorsConfig::default(),
                utility: crate::routes_utility::UtilityConfig::default(),
            },
        )
        .unwrap();
        let state = tenant.app_state();
        (tenant, state)
    }

    #[tokio::test]
    async fn frontend_routes_mounts_cleanly_and_serves_short_links_and_preview() {
        let tmp = make_temp_dir("short-link-db");
        let db_path = tmp.join("longhouse.db");
        let (_tenant, state) = make_test_state(db_path, true, 1);

        // Seed owner + unique session + two sessions sharing an ambiguous prefix.
        let user_res = state
            .catalog
            .call(
                "auth.user.resolve_local.v2",
                json!({
                    "email": "david010@example.com",
                    "provider": "local",
                    "provider_user_id": Value::Null,
                    "role": "ADMIN",
                    "adopt_existing": true,
                    "require_email_match": false,
                    "promote_role": false,
                    "max_users": 20,
                }),
            )
            .await
            .unwrap();
        let owner_id = user_res
            .pointer("/user/id")
            .and_then(Value::as_i64)
            .unwrap();
        state
            .catalog
            .call(
                "auth.user.update.v2",
                json!({
                    "user_id": owner_id,
                    "display_name": "David Rose",
                    "avatar_url": Value::Null,
                    "prefs": Value::Null,
                    "update_mask": ["display_name"],
                }),
            )
            .await
            .unwrap();

        let unique_sid = "111a5a5d-1234-4123-8123-1234567890ab";
        for (sid, owner) in [
            (unique_sid, owner_id),
            ("abcdef01-1234-4123-8123-123456789001", owner_id),
            ("abcdef01-1234-4123-8123-123456789002", owner_id),
            ("222b6b6e-1234-4123-8123-1234567890ab", owner_id + 999),
        ] {
            state
                .catalog
                .call(
                    "session.console.create.v2",
                    json!({
                        "session": {
                            "session_id": sid,
                            "thread_id": uuid::Uuid::new_v4().to_string(),
                            "owner_id": owner,
                            "provider": "codex",
                            "device_id": "cinder",
                            "cwd": "/secret/path",
                            "project": "secret-project",
                            "display_name": "Secret Summary",
                            "started_at": "2026-12-14T12:00:00+00:00",
                        }
                    }),
                )
                .await
                .unwrap();
        }

        let mut authed_state = state.clone();
        authed_state.auth.default_owner_id = owner_id;
        let app = frontend_routes()
            .fallback(spa_fallback_handler)
            .with_state(authed_state);

        // 1. /config.js works on mounted router
        let cfg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/config.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_resp.status(), StatusCode::OK);
        assert_eq!(
            cfg_resp.headers().get(CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );

        // 2. /s/{prefix} unique match -> 302 /timeline/{session_id}
        let redirect_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/s/111a5a5d")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(redirect_ok.status(), StatusCode::FOUND);
        assert_eq!(
            redirect_ok.headers().get(LOCATION).unwrap(),
            &format!("/timeline/{unique_sid}")
        );

        // 3. /s/{prefix} ambiguous, missing, and invalid -> 302 /timeline
        for uri in ["/s/abcdef01", "/s/deadbeef", "/s/zzzznotahex", "/s/1234"] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FOUND, "uri={uri}");
            assert_eq!(r.headers().get(LOCATION).unwrap(), "/timeline", "uri={uri}");
        }

        // 4. /s/{prefix}/preview unique match -> 200 safe metadata only
        let prev_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/s/111a5a5d/preview")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prev_ok.status(), StatusCode::OK);
        assert_eq!(
            prev_ok.headers().get(CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        let prev_bytes = to_bytes(prev_ok.into_body(), 4096).await.unwrap();
        let prev_text = String::from_utf8_lossy(&prev_bytes);
        assert!(!prev_text.contains("david010"));
        assert!(!prev_text.contains("/secret/path"));
        assert!(!prev_text.contains("secret-project"));
        let prev_json: Value = serde_json::from_slice(&prev_bytes).unwrap();
        assert_eq!(prev_json["session_id"], unique_sid);
        assert_eq!(prev_json["provider"], "codex");
        assert_eq!(prev_json["device_name"], "cinder");
        assert_eq!(prev_json["owner_display_name"], "David Rose");
        assert!(prev_json.get("owner_email_local").is_none());
        assert!(prev_json.get("project").is_none());
        assert!(prev_json.get("cwd").is_none());

        // 5. /s/{prefix}/preview ambiguous, missing, other owner, invalid -> 404
        for uri in [
            "/s/abcdef01/preview",
            "/s/deadbeef/preview",
            "/s/222b6b6e/preview",
            "/s/zzzznotahex/preview",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "uri={uri}");
        }

        // 6. Auth required when auth_disabled == false
        let mut locked_state = state.clone();
        locked_state.auth.auth_disabled = false;
        let locked_app = frontend_routes().with_state(locked_state);
        for uri in ["/s/111a5a5d", "/s/111a5a5d/preview"] {
            let r = locked_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
        }

        state.catalog.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn html_responses_carry_security_headers_while_js_does_not_get_html_csp() {
        let html_resp = build_bytes_response(
            b"<!doctype html><html></html>".to_vec(),
            "text/html; charset=utf-8",
            CACHE_CONTROL_NO_STORE,
            &Method::GET,
            &HeaderMap::new(),
        );
        assert_eq!(html_resp.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            html_resp.headers().get("referrer-policy").unwrap(),
            "strict-origin-when-cross-origin"
        );
        assert!(html_resp.headers().get("permissions-policy").is_some());
        let csp = html_resp
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(csp.contains("object-src 'none'"));

        let js_resp = build_bytes_response(
            b"console.log(1);".to_vec(),
            "application/javascript; charset=utf-8",
            CACHE_CONTROL_IMMUTABLE,
            &Method::GET,
            &HeaderMap::new(),
        );
        assert!(js_resp.headers().get("content-security-policy").is_none());
        assert_eq!(
            js_resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }
}
