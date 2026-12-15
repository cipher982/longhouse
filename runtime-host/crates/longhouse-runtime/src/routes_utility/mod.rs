//! Utility, GDPR user-data, bug reports, telemetry, admin, observability, ops,
//! provider coverage, models, speed, system, internal, and Prometheus `/metrics`
//! routes for `longhouse-runtime`.
//!
//! Covers all 39 remaining endpoints in `schemas/routes.json` so `longhouse-runtime`
//! reaches 100% native Rust coverage.
//!
//! Architectural invariants:
//! - **Zero process-global mutable tenant state:** all ring buffers, rate trackers,
//!   export jobs, canary observations, ops error buffers, and funnel counters live
//!   inside per-tenant [`UtilityRuntimeState`].
//! - **Typed startup config:** environment variables are resolved ONCE inside
//!   [`UtilityConfig::from_env()`]; request handlers never call `std::env::var`.
//! - **Cancellable background tasks:** GDPR export jobs subscribe to
//!   `state.lifecycle.cancel` (and per-export cancel signals) so dropping a
//!   `TenantContext` or deleting an export cancels work promptly.
//! - **Bounded memory & request payloads:** every in-memory collection is capped
//!   and every POST/DELETE-with-body route sets an explicit `DefaultBodyLimit::max`.
//! - **Pure-Rust PKZIP writer:** stored-entry PKZIP archive with IEEE CRC-32 written
//!   atomically (`0600` temp + rename), with symlink and path-traversal refusal on
//!   all export and report file reads.

mod account_delete;
mod admin;
mod bug_reports;
mod config;
mod exports;
mod internal;
pub(crate) use internal::machine_summary_owner;
mod observability;
mod telemetry;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use config::{ExportStatus, ModelApiEntry, UtilityConfig, UtilityRuntimeState};
#[allow(unused_imports)]
pub use exports::{crc32_ieee, StoredZipWriter};
pub(crate) use observability::metrics_access_allowed;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use axum::extract::DefaultBodyLimit;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ring::hmac;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::host_guard::is_rebinding_safe_host;
use crate::routes_auth::{authenticate_user, refuse_device_credential, AuthenticatedCaller};
use crate::AppState;

use account_delete::{delete_user_account_handler, delete_user_session_handler};
use admin::{
    admin_configure_test_session_runtime_handler, admin_reset_database_handler,
    admin_super_admin_status_handler, get_models_handler, provider_action_coverage_handler,
    read_speed_handler, system_capabilities_handler, system_info_handler,
    system_reset_sessions_handler, system_seed_demo_sessions_handler,
};
use bug_reports::{
    get_bug_report_file_handler, get_bug_report_manifest_handler, upload_bug_report_handler,
};
use config::{MAX_REPORT_MULTIPART_BODY_BYTES, OPS_BEACON_MAX_BODY_BYTES};
use exports::{
    delete_user_export_handler, download_user_export_handler, get_user_export_handler,
    list_user_exports_handler, start_user_export_handler,
};
use internal::{internal_funnel_handler, internal_machine_summary_token_handler};
use observability::{
    observability_machines_health_handler, observability_session_pushes_handler,
    observability_session_titles_handler, prometheus_metrics_handler,
};
use telemetry::{
    canary_observation_handler, canary_session_handler, client_diagnostics_handler,
    client_render_handler, latency_summary_handler, ops_beacon_handler, ops_errors_handler,
    recent_client_render_handler, telemetry_selfcheck_handler, timeline_paint_handler,
    transcript_latency_handler, usage_beacon_handler, web_vitals_handler,
};

// ---------------------------------------------------------------------------
// Router Registration (all 39 endpoints)
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        // User Data / GDPR (7)
        .route(
            "/api/user-data/account",
            delete(delete_user_account_handler).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/user-data/sessions/{session_id}",
            delete(delete_user_session_handler),
        )
        .route(
            "/api/user-data/exports",
            get(list_user_exports_handler)
                .post(start_user_export_handler)
                .layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/user-data/exports/{export_id}",
            get(get_user_export_handler).delete(delete_user_export_handler),
        )
        .route(
            "/api/user-data/exports/{export_id}/download",
            get(download_user_export_handler),
        )
        // Reports (3)
        .route(
            "/api/reports",
            post(upload_bug_report_handler)
                .layer(DefaultBodyLimit::max(MAX_REPORT_MULTIPART_BODY_BYTES)),
        )
        .route(
            "/api/agents/reports/{report_id}/manifest",
            get(get_bug_report_manifest_handler),
        )
        .route(
            "/api/agents/reports/{report_id}/files/{filename}",
            get(get_bug_report_file_handler),
        )
        // Telemetry (11)
        .route(
            "/api/telemetry/canary-observation",
            post(canary_observation_handler).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/api/telemetry/canary-session", get(canary_session_handler))
        .route(
            "/api/telemetry/client-diagnostics",
            post(client_diagnostics_handler).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/api/telemetry/client-render",
            post(client_render_handler).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/api/telemetry/client-render/recent",
            get(recent_client_render_handler),
        )
        .route(
            "/api/telemetry/latency-summary",
            get(latency_summary_handler),
        )
        .route("/api/telemetry/selfcheck", get(telemetry_selfcheck_handler))
        .route(
            "/api/telemetry/timeline-paint",
            post(timeline_paint_handler).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/telemetry/transcript-latency",
            post(transcript_latency_handler).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/telemetry/usage",
            post(usage_beacon_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/telemetry/web-vitals",
            post(web_vitals_handler).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        // Admin (3)
        .route(
            "/api/admin/reset-database",
            post(admin_reset_database_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/admin/super-admin-status",
            get(admin_super_admin_status_handler),
        )
        .route(
            "/api/admin/test/sessions/{session_id}/runtime",
            post(admin_configure_test_session_runtime_handler)
                .layer(DefaultBodyLimit::max(32 * 1024)),
        )
        // Observability (3)
        .route(
            "/api/agents/observability/checks/session_titles",
            get(observability_session_titles_handler),
        )
        .route(
            "/api/agents/observability/sessions/{session_id}/pushes",
            get(observability_session_pushes_handler),
        )
        .route(
            "/api/observability/machines/health",
            get(observability_machines_health_handler),
        )
        // Ops (2)
        .route(
            "/api/ops/beacon",
            post(ops_beacon_handler).layer(DefaultBodyLimit::max(OPS_BEACON_MAX_BODY_BYTES)),
        )
        .route("/api/ops/errors", get(ops_errors_handler))
        // Providers / Models / Speed / System / Internal / Metrics (10)
        .route(
            "/api/agents/providers/action-coverage",
            get(provider_action_coverage_handler),
        )
        .route("/api/models/", get(get_models_handler))
        .route("/api/speed", get(read_speed_handler))
        .route("/api/system/capabilities", get(system_capabilities_handler))
        .route("/api/system/info", get(system_info_handler))
        .route(
            "/api/system/reset-sessions",
            post(system_reset_sessions_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/system/seed-demo-sessions",
            post(system_seed_demo_sessions_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/api/internal/funnel", get(internal_funnel_handler))
        .route(
            "/api/internal/machine-summary-token",
            post(internal_machine_summary_token_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/metrics", get(prometheus_metrics_handler))
}

// ---------------------------------------------------------------------------
// Shared Security, Auth, Rate-Limit, and Safe File Helpers
// ---------------------------------------------------------------------------

pub(super) fn ct_eq_secret(presented: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (
        presented.map(str::trim).filter(|s| !s.is_empty()),
        expected.map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    // Constant-time equality via ring::hmac::verify over a fixed domain key
    // (avoids length side-channels and deprecated ring::constant_time).
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"longhouse-ct-secret-eq-v1");
    let expected_tag = hmac::sign(&key, b.as_bytes());
    hmac::verify(&key, a.as_bytes(), expected_tag.as_ref()).is_ok()
}

pub(super) fn require_single_tenant_cfg(cfg: &UtilityConfig) -> Result<(), Response> {
    if !cfg.single_tenant {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"detail": "Multi-tenant agents API is not implemented"})),
        )
            .into_response());
    }
    Ok(())
}

pub(super) async fn require_admin_caller(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
) -> Result<AuthenticatedCaller, Response> {
    let caller = authenticate_user(headers, peer, state, true).await?;
    refuse_device_credential(&caller, "use admin endpoints")?;
    let role = caller
        .user
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("USER");
    if role != "ADMIN" {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Admin privileges required"})),
        )
            .into_response());
    }
    Ok(caller)
}

pub(super) fn require_canary_token(headers: &HeaderMap, cfg: &UtilityConfig) -> Result<(), Response> {
    let presented = headers.get("x-canary-token").and_then(|v| v.to_str().ok());
    if !ct_eq_secret(presented, cfg.canary_token.as_deref()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "canary token required"})),
        )
            .into_response());
    }
    Ok(())
}

pub(super) fn require_internal_token(headers: &HeaderMap, state: &AppState) -> Result<(), Response> {
    let presented = headers
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok());
    if !ct_eq_secret(presented, state.internal_api_secret.as_deref()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "internal authentication required"})),
        )
            .into_response());
    }
    Ok(())
}

pub(crate) fn enforce_account_rate_limit(
    state: &AppState,
    bucket: &str,
    owner_id: i64,
    limit: usize,
    window_secs: u64,
) -> Result<(), Response> {
    let key = format!("{bucket}:{owner_id}");
    let mut guard = state
        .utility
        .account_limiter
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.check(&key, limit, window_secs, Instant::now()) {
        Ok(()) => Ok(()),
        Err(retry_after) => Err((
            StatusCode::TOO_MANY_REQUESTS,
            [(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("60")),
            )],
            Json(json!({"detail": "Rate limit exceeded. Try again later."})),
        )
            .into_response()),
    }
}

pub(super) fn is_direct_loopback_request(headers: &HeaderMap, peer: Option<SocketAddr>) -> bool {
    let Some(addr) = peer else {
        return false;
    };
    if !addr.ip().is_loopback() {
        return false;
    }
    for name in ["x-forwarded-for", "forwarded", "x-real-ip"] {
        if headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
        {
            return false;
        }
    }
    match headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(host) => is_rebinding_safe_host(host),
    }
}

pub(super) fn is_safe_export_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(super) fn is_safe_report_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 || name == "." || name == ".." {
        return false;
    }
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Write a file atomically with `0600` permissions using temp + fsync + rename.
pub(super) fn write_private_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Safely validate and resolve a regular file strictly beneath `root`, refusing symlinks
/// on every path component and refusing any canonical escape outside `root`.
pub(super) fn resolve_safe_regular_file_under(root: &Path, relative_components: &[&str]) -> Option<PathBuf> {
    let root_meta = fs::symlink_metadata(root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let canonical_root = fs::canonicalize(root).ok()?;
    let mut cur = root.to_path_buf();
    for (idx, part) in relative_components.iter().enumerate() {
        if part.is_empty()
            || *part == "."
            || *part == ".."
            || part.contains('/')
            || part.contains('\\')
            || part.contains('\0')
        {
            return None;
        }
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let is_last = idx + 1 == relative_components.len();
        if is_last {
            if !meta.is_file() {
                return None;
            }
        } else if !meta.is_dir() {
            return None;
        }
    }
    let canonical_target = fs::canonicalize(&cur).ok()?;
    if !canonical_target.starts_with(&canonical_root) {
        return None;
    }
    Some(canonical_target)
}

/// Safely open and read a regular file strictly beneath `root`, refusing symlinks
/// on every path component and refusing any canonical escape outside `root`.
pub(super) fn read_safe_regular_file_under(root: &Path, relative_components: &[&str]) -> Option<Vec<u8>> {
    let canonical_target = resolve_safe_regular_file_under(root, relative_components)?;
    fs::read(&canonical_target).ok()
}

pub(super) fn percentile_ms(samples_seconds: &[f64], p: f64) -> f64 {
    if samples_seconds.is_empty() {
        return 0.0;
    }
    let mut sorted = samples_seconds.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((p / 100.0) * ((sorted.len() - 1) as f64)).round() as usize)
        .min(sorted.len().saturating_sub(1));
    ((sorted[idx] * 1000.0) * 10.0).round() / 10.0
}

pub(super) fn percentile_raw(samples: &[f64], p: f64, decimals: u32) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((p / 100.0) * ((sorted.len() - 1) as f64)).round() as usize)
        .min(sorted.len().saturating_sub(1));
    let factor = 10f64.powi(decimals as i32);
    Some((sorted[idx] * factor).round() / factor)
}

pub(super) fn escape_log_control(value: &str) -> String {
    if value.chars().all(|c| !c.is_control()) {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            out.push_str(&format!("\\u{{{:04x}}}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}
