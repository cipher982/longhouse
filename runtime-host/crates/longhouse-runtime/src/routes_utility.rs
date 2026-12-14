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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as AxumPath, Query, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::host_guard::is_rebinding_safe_host;
use crate::object_store::{sha256_hex, ImmutableObjectStore};
use crate::routes_auth::{
    authenticate_user, get_client_ip, refuse_device_credential, reject_cross_origin_form_post,
    require_recent_login, AuthenticatedCaller,
};
use crate::routes_ingest::media_safety_headers;
use crate::routes_workspace::{derive_machine_health, DerivedMachineHealth};
use crate::transcript_render::read_raw_object;
use crate::AppState;

// ---------------------------------------------------------------------------
// Bounds & Constants
// ---------------------------------------------------------------------------

const MAX_RENDER_SAMPLES: usize = 2_000;
const MAX_RECENT_RENDER_BEACONS: usize = 500;
const MAX_CLIENT_DIAGNOSTICS: usize = 500;
const MAX_TIMELINE_PAINT_SAMPLES: usize = 1_000;
const MAX_TRANSCRIPT_LATENCY_SAMPLES: usize = 500;
const MAX_CANARY_SAMPLES: usize = 1_024;
const MAX_WEB_VITAL_SAMPLES_PER_METRIC: usize = 512;
const MAX_FRONTEND_ERRORS: usize = 500;
const MAX_EXPORT_RECORDS: usize = 256;
const MAX_BEACON_BUCKETS: usize = 10_000;
const MAX_OPS_RATE_BUCKETS: usize = 4_096;
const MAX_ACCOUNT_RATE_BUCKETS: usize = 4_096;

const TELEMETRY_BUCKET_CAPACITY: f64 = 60.0;
const TELEMETRY_BUCKET_REFILL_PER_SEC: f64 = 20.0;
const MAX_CLOCK_SKEW_MS: i64 = 30_000;
const MAX_LATENCY_S: f64 = 60.0;
const MAX_LIVE_DELIVERY_MS: i64 = 10_000;
const MAX_CLIENT_AT_MS: i64 = 253_402_300_799_999;

const CANARY_LATENCY_WINDOW_S: i64 = 900;
const CANARY_SSE_P95_TARGET_MS: f64 = 300.0;
const CANARY_ALIVE_THRESHOLD_S: f64 = 120.0;

const OPS_BEACON_MAX_BODY_BYTES: usize = 16 * 1024;
const OPS_BEACON_RATE_WINDOW_SECS: u64 = 60;
const OPS_BEACON_RATE_MAX: usize = 30;

const MAX_REPORT_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REPORT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_REPORT_MULTIPART_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_REPORT_FILES: usize = 4;
const MAX_REPORT_DESCRIPTION_CHARS: usize = 10_000;
const MAX_REPORT_CONTEXT_BYTES: usize = 128 * 1024;

const EXPORT_TTL_HOURS: i64 = 24;
const EXPORT_MAX_MEDIA_BYTES: usize = 64 * 1024 * 1024;
const DELETE_MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

const DEFAULT_HEARTBEAT_STALE_SECS: i64 = 180;
const DEFAULT_HEARTBEAT_RECENT_HOURS: i64 = 24 * 7;

const MACHINE_SUMMARY_TOKEN_PREFIX: &str = "zms_";
const MACHINE_SUMMARY_SCOPE: &str = "machine_summary:read";
const MACHINE_SUMMARY_KEY_PURPOSE: &[u8] = b"longhouse/machine-summary-token/v1";

const FUNNEL_SCHEMA: &str = "longhouse.tenant-funnel.v1";

const BACKUP_RETENTION_NOTE: &str =
    "Encrypted off-site backups of hosted workspaces are not edited. \
Snapshots keep 14 daily, 8 weekly, 12 monthly and 2 annual copies, so deleted data can remain in a \
backup for up to about two years. Deleted data is never restored into the service.";

const EXPORT_README: &str = "Longhouse data export\n\n\
sessions/<session id>/session.json   what Longhouse knows about the session\n\
sessions/<session id>/raw/*.jsonl    the provider transcript, one provider line per line\n\
sessions/<session id>/raw/index.jsonl  which machine and source each raw file came from\n\
sessions/<session id>/media/         images from the session\n\
sessions/<session id>/inputs.jsonl   messages you sent to the session from the web, phone or another session\n\
manifest.json                        counts and the session list\n\n\
This file is a full copy of your transcripts. Keep it somewhere you trust.\n";

const WEB_ACTIONS: &[&str] = &[
    "timeline_visible",
    "setup_view",
    "command_copy",
    "address_copy",
    "copy_failed",
    "mac_download",
    "open_shadow",
    "open_helm",
    "open_console",
    "open_unknown",
];

const WEB_VITAL_PAGES: &[&str] = &[
    "timeline", "sessions", "machines", "speed", "settings", "profile",
];

const ALLOWED_REPORT_MIMES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
];

const DEFAULT_MODELS_JSON: &str = r#"{
  "text": {
    "tiers": {
      "TIER_1": "deepseek/deepseek-v4.1-flash",
      "TIER_2": "deepseek/deepseek-v4.1-flash",
      "TIER_3": "deepseek/deepseek-v4.1-flash"
    },
    "models": {
      "deepseek/deepseek-v4.1-flash": {
        "displayName": "DeepSeek v4.1 Flash (OpenRouter)",
        "provider": "openrouter",
        "tier": "TIER_1",
        "baseUrl": "https://openrouter.ai/api/v1",
        "apiKeyEnvVar": "OPENROUTER_API_KEY",
        "capabilities": {
          "reasoning": true,
          "reasoningNone": true
        }
      }
    }
  },
  "useCases": {
    "text": {
      "session_title": "deepseek/deepseek-v4.1-flash",
      "summarization": "TIER_2",
      "summary_update": "TIER_3"
    }
  },
  "defaults": {
    "text": {
      "primary": "TIER_1",
      "test": "TIER_3"
    }
  },
  "embedding": {
    "default": {
      "provider": "local-onnx",
      "model": "google/embeddinggemma-300m",
      "dims": 256
    }
  }
}"#;

// ---------------------------------------------------------------------------
// Typed Startup Configuration (`UtilityConfig`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelApiEntry {
    pub id: String,
    pub display_name: String,
    pub provider: String,
    pub is_default: bool,
    pub capabilities: Value,
}

#[derive(Debug, Clone)]
pub struct UtilityConfig {
    pub environment: String,
    pub testing: bool,
    pub e2e_reset_enabled: bool,
    pub single_tenant: bool,
    pub app_mode: String,
    pub demo_mode: bool,
    pub google_client_id: Option<String>,
    pub app_public_url: Option<String>,
    pub public_site_url: Option<String>,
    pub public_api_url: Option<String>,
    pub control_plane_url: Option<String>,
    pub instance_id: Option<String>,
    pub admin_emails: Vec<String>,
    pub allowed_models_non_admin: Vec<String>,
    pub models: Vec<ModelApiEntry>,
    pub llm_available: bool,
    pub embeddings_configured: bool,
    pub ai_titles_enabled: bool,
    pub canary_token: Option<String>,
    pub metrics_token: Option<String>,
    pub funnel_facts_enabled: bool,
    pub funnel_usage_enabled: bool,
    pub export_root_override: Option<PathBuf>,
    pub bug_report_root_override: Option<PathBuf>,
}

impl Default for UtilityConfig {
    fn default() -> Self {
        let (models, _, embeddings_configured) =
            parse_models_catalog(DEFAULT_MODELS_JSON, |_| false);
        Self {
            environment: String::new(),
            testing: false,
            e2e_reset_enabled: false,
            single_tenant: true,
            app_mode: "production".to_string(),
            demo_mode: false,
            google_client_id: None,
            app_public_url: None,
            public_site_url: None,
            public_api_url: None,
            control_plane_url: None,
            instance_id: None,
            admin_emails: Vec::new(),
            allowed_models_non_admin: Vec::new(),
            models,
            llm_available: false,
            embeddings_configured,
            ai_titles_enabled: false,
            canary_token: None,
            metrics_token: None,
            funnel_facts_enabled: false,
            funnel_usage_enabled: false,
            export_root_override: None,
            bug_report_root_override: None,
        }
    }
}

impl UtilityConfig {
    /// Resolve all utility-route environment variables ONCE at startup.
    /// Request handlers never read process environment variables.
    pub fn from_env() -> Self {
        let env_truthy = |name: &str| {
            std::env::var(name).ok().is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        };
        let env_falsy = |name: &str| {
            std::env::var(name).ok().is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
        };
        let env_non_empty = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        let environment = env_non_empty("ENVIRONMENT").unwrap_or_default();
        let testing = env_truthy("TESTING");
        let e2e_reset_enabled = testing && environment == "test:e2e";
        let single_tenant = testing || !env_falsy("SINGLE_TENANT");

        let explicit_mode = env_non_empty("APP_MODE").map(|s| s.to_ascii_lowercase());
        let app_mode = match explicit_mode.as_deref() {
            Some("demo") => "demo".to_string(),
            Some("dev") => "dev".to_string(),
            Some("production") => "production".to_string(),
            _ => {
                if env_truthy("DEMO_MODE") {
                    "demo".to_string()
                } else if env_truthy("AUTH_DISABLED") || testing {
                    "dev".to_string()
                } else {
                    "production".to_string()
                }
            }
        };
        let demo_mode = env_truthy("DEMO_MODE") || app_mode == "demo";

        let admin_emails_raw = env_non_empty("ADMIN_EMAILS")
            .or_else(|| env_non_empty("ADMIN_EMAIL"))
            .unwrap_or_default();
        let admin_emails: Vec<String> = admin_emails_raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let allowed_models_non_admin: Vec<String> = env_non_empty("ALLOWED_MODELS_NON_ADMIN")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let raw_models_json = load_models_json_from_env();
        let (models, llm_available, embeddings_configured) =
            parse_models_catalog(&raw_models_json, |key_name| {
                std::env::var(key_name)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            });

        let funnel_facts_enabled = env_truthy("LONGHOUSE_FUNNEL_FACTS");
        let funnel_usage_enabled = funnel_facts_enabled
            && std::env::var("LONGHOUSE_FUNNEL_USAGE")
                .ok()
                .is_some_and(|v| v.trim() == "1");

        Self {
            environment,
            testing,
            e2e_reset_enabled,
            single_tenant,
            app_mode,
            demo_mode,
            google_client_id: env_non_empty("GOOGLE_CLIENT_ID"),
            app_public_url: env_non_empty("APP_PUBLIC_URL"),
            public_site_url: env_non_empty("PUBLIC_SITE_URL"),
            public_api_url: env_non_empty("PUBLIC_API_URL"),
            control_plane_url: env_non_empty("CONTROL_PLANE_URL"),
            instance_id: env_non_empty("INSTANCE_ID"),
            admin_emails,
            allowed_models_non_admin,
            models,
            llm_available,
            embeddings_configured,
            ai_titles_enabled: env_truthy("AI_TITLES_AND_SUMMARIES_ENABLED"),
            canary_token: env_non_empty("LONGHOUSE_CANARY_TOKEN")
                .or_else(|| env_non_empty("CANARY_TOKEN")),
            metrics_token: env_non_empty("LONGHOUSE_METRICS_TOKEN"),
            funnel_facts_enabled,
            funnel_usage_enabled,
            export_root_override: env_non_empty("LONGHOUSE_EXPORT_ROOT").map(PathBuf::from),
            bug_report_root_override: env_non_empty("LONGHOUSE_BUG_REPORT_ROOT").map(PathBuf::from),
        }
    }
}

fn load_models_json_from_env() -> String {
    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("MODELS_CONFIG_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            candidates.push(PathBuf::from(t));
        }
    }
    candidates.push(PathBuf::from("/config/models.json"));
    candidates.push(PathBuf::from("/app/config/models.json"));
    candidates.push(PathBuf::from("config/models.json"));
    candidates.push(PathBuf::from("../config/models.json"));
    candidates.push(PathBuf::from("../../config/models.json"));
    candidates.push(PathBuf::from("../../../config/models.json"));

    for path in candidates {
        if let Ok(raw) = fs::read_to_string(&path) {
            if serde_json::from_str::<Value>(&raw).is_ok() {
                return raw;
            }
        }
    }
    DEFAULT_MODELS_JSON.to_string()
}

fn default_api_key_env_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "xai" => Some("XAI_API_KEY"),
        "groq" => Some("GROQ_API_KEY"),
        _ => None,
    }
}

fn parse_models_catalog<F>(raw: &str, mut key_present: F) -> (Vec<ModelApiEntry>, bool, bool)
where
    F: FnMut(&str) -> bool,
{
    let parsed: Value = serde_json::from_str(raw)
        .unwrap_or_else(|_| serde_json::from_str(DEFAULT_MODELS_JSON).expect("valid default json"));
    let tiers = parsed
        .pointer("/text/tiers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let models_map = parsed
        .pointer("/text/models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let resolve_ref = |r: &str| -> String {
        tiers
            .get(r)
            .and_then(Value::as_str)
            .unwrap_or(r)
            .to_string()
    };

    let default_primary_ref = parsed
        .pointer("/defaults/text/primary")
        .and_then(Value::as_str)
        .unwrap_or("TIER_1");
    let default_model_id = resolve_ref(default_primary_ref);

    let mut entries = Vec::new();
    let mut key_env_by_model: HashMap<String, String> = HashMap::new();
    for (model_id, info) in &models_map {
        let provider = info
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openrouter")
            .to_string();
        let display_name = info
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(model_id)
            .to_string();
        let capabilities = info
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(env_var) = info
            .get("apiKeyEnvVar")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| default_api_key_env_for_provider(&provider).map(str::to_string))
        {
            key_env_by_model.insert(model_id.clone(), env_var);
        }
        entries.push(ModelApiEntry {
            id: model_id.clone(),
            display_name,
            provider,
            is_default: model_id == &default_model_id,
            capabilities,
        });
    }

    let mut llm_available = false;
    if let Some(use_cases) = parsed.pointer("/useCases/text").and_then(Value::as_object) {
        for tier_or_model in use_cases.values().filter_map(Value::as_str) {
            let resolved = resolve_ref(tier_or_model);
            if let Some(env_name) = key_env_by_model.get(&resolved) {
                if key_present(env_name) {
                    llm_available = true;
                    break;
                }
            }
        }
    }

    let embeddings_configured = parsed
        .pointer("/embedding/default/provider")
        .and_then(Value::as_str)
        == Some("local-onnx");

    (entries, llm_available, embeddings_configured)
}

// ---------------------------------------------------------------------------
// Per-Tenant Runtime State (`UtilityRuntimeState`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportStatus {
    pub export_id: String,
    pub owner_id: i64,
    pub state: String,
    pub created_at: String,
    pub sessions_total: usize,
    pub sessions_done: usize,
    pub files_written: usize,
    pub bytes_written: u64,
    pub finished_at: Option<String>,
    pub expires_at: Option<String>,
    pub filename: Option<String>,
    pub zip_bytes: Option<u64>,
    pub error: Option<String>,
}

impl ExportStatus {
    fn to_api_json(&self) -> Value {
        let download_url = if self.state == "ready" {
            Some(format!(
                "/api/user-data/exports/{}/download",
                self.export_id
            ))
        } else {
            None
        };
        json!({
            "export_id": self.export_id,
            "state": self.state,
            "created_at": self.created_at,
            "sessions_total": self.sessions_total,
            "sessions_done": self.sessions_done,
            "files_written": self.files_written,
            "bytes_written": self.bytes_written,
            "finished_at": self.finished_at,
            "expires_at": self.expires_at,
            "zip_bytes": self.zip_bytes,
            "error": self.error,
            "download_url": download_url,
        })
    }
}

#[derive(Default)]
struct ExportManagerState {
    records: HashMap<String, ExportStatus>,
    order: VecDeque<String>,
    active_cancels: HashMap<String, Arc<watch::Sender<bool>>>,
}

impl ExportManagerState {
    fn upsert(&mut self, status: ExportStatus) {
        let id = status.export_id.clone();
        if !self.records.contains_key(&id) {
            self.order.push_back(id.clone());
        }
        self.records.insert(id, status);
        while self.records.len() > MAX_EXPORT_RECORDS {
            if let Some(evict) = self.order.pop_front() {
                if !self.active_cancels.contains_key(&evict) {
                    self.records.remove(&evict);
                } else {
                    self.order.push_back(evict);
                    break;
                }
            } else {
                break;
            }
        }
    }

    fn cancel_export(&mut self, export_id: &str) {
        if let Some(tx) = self.active_cancels.remove(export_id) {
            tx.send_replace(true);
        }
        self.records.remove(export_id);
    }

    fn cancel_owner_exports(&mut self, owner_id: i64) -> Vec<String> {
        let ids: Vec<String> = self
            .records
            .values()
            .filter(|r| r.owner_id == owner_id)
            .map(|r| r.export_id.clone())
            .collect();
        for id in &ids {
            if let Some(tx) = self.active_cancels.remove(id) {
                tx.send_replace(true);
            }
            self.records.remove(id);
        }
        ids
    }

    fn clear_all(&mut self) {
        for (_, tx) in self.active_cancels.drain() {
            tx.send_replace(true);
        }
        self.records.clear();
        self.order.clear();
    }
}

#[derive(Debug, Clone)]
struct RenderLatencySample {
    at: Instant,
    surface: String,
    managed: bool,
    latency_s: f64,
}

#[derive(Debug, Clone)]
struct CanarySample {
    at: Instant,
    hop: String,
    surface: String,
    latency_s: f64,
}

#[derive(Debug, Clone)]
struct TimelinePaintRecord {
    #[allow(dead_code)]
    at: Instant,
    #[allow(dead_code)]
    surface: String,
    #[allow(dead_code)]
    view: String,
    hop: String,
    latency_s: f64,
}

#[derive(Debug, Clone)]
struct TranscriptPaintRecord {
    #[allow(dead_code)]
    at: Instant,
    #[allow(dead_code)]
    surface: String,
    #[allow(dead_code)]
    via: String,
    wake_to_rows_ms: f64,
    commit_to_paint_ms: f64,
}

#[derive(Default)]
struct TelemetryState {
    ip_buckets: HashMap<String, (f64, Instant)>,
    render_samples: VecDeque<RenderLatencySample>,
    recent_render_beacons: VecDeque<Value>,
    client_diagnostics: VecDeque<Value>,
    timeline_paint: VecDeque<TimelinePaintRecord>,
    transcript_latency: VecDeque<TranscriptPaintRecord>,
    canary_last_obs: HashMap<String, Instant>,
    canary_seq_last_seen: HashMap<String, u64>,
    canary_observations_total: BTreeMap<(String, String), u64>,
    canary_samples: VecDeque<CanarySample>,
    render_beacons_total: BTreeMap<(String, String), u64>,
    web_vitals: HashMap<String, VecDeque<f64>>,
    web_vitals_counts: BTreeMap<(String, String), u64>,
}

impl TelemetryState {
    fn take_token(&mut self, ip: &str, now: Instant) -> bool {
        let (mut tokens, last) = self
            .ip_buckets
            .get(ip)
            .copied()
            .unwrap_or((TELEMETRY_BUCKET_CAPACITY, now));
        let elapsed = now.saturating_duration_since(last).as_secs_f64();
        tokens =
            (tokens + elapsed * TELEMETRY_BUCKET_REFILL_PER_SEC).min(TELEMETRY_BUCKET_CAPACITY);
        if tokens < 1.0 {
            self.ip_buckets.insert(ip.to_string(), (tokens, now));
            return false;
        }
        tokens -= 1.0;
        if self.ip_buckets.len() >= MAX_BEACON_BUCKETS && !self.ip_buckets.contains_key(ip) {
            self.ip_buckets.clear();
        }
        self.ip_buckets.insert(ip.to_string(), (tokens, now));
        true
    }

    fn push_render_sample(&mut self, sample: RenderLatencySample) {
        if self.render_samples.len() >= MAX_RENDER_SAMPLES {
            self.render_samples.pop_front();
        }
        self.render_samples.push_back(sample);
    }

    fn push_recent_render_beacon(&mut self, item: Value) {
        if self.recent_render_beacons.len() >= MAX_RECENT_RENDER_BEACONS {
            self.recent_render_beacons.pop_front();
        }
        self.recent_render_beacons.push_back(item);
    }

    fn push_client_diagnostic(&mut self, item: Value) {
        if self.client_diagnostics.len() >= MAX_CLIENT_DIAGNOSTICS {
            self.client_diagnostics.pop_front();
        }
        self.client_diagnostics.push_back(item);
    }

    fn push_timeline_paint(&mut self, item: TimelinePaintRecord) {
        if self.timeline_paint.len() >= MAX_TIMELINE_PAINT_SAMPLES {
            self.timeline_paint.pop_front();
        }
        self.timeline_paint.push_back(item);
    }

    fn push_transcript_latency(&mut self, item: TranscriptPaintRecord) {
        if self.transcript_latency.len() >= MAX_TRANSCRIPT_LATENCY_SAMPLES {
            self.transcript_latency.pop_front();
        }
        self.transcript_latency.push_back(item);
    }

    fn record_canary(&mut self, seq: u64, hop: &str, surface: &str, latency_ms: u64, now: Instant) {
        let latency_s = (latency_ms as f64) / 1000.0;
        self.canary_last_obs.insert(hop.to_string(), now);
        self.canary_seq_last_seen.insert(hop.to_string(), seq);
        *self
            .canary_observations_total
            .entry((hop.to_string(), "ok".to_string()))
            .or_insert(0) += 1;
        if self.canary_samples.len() >= MAX_CANARY_SAMPLES {
            self.canary_samples.pop_front();
        }
        self.canary_samples.push_back(CanarySample {
            at: now,
            hop: hop.to_string(),
            surface: surface.to_string(),
            latency_s,
        });
    }

    fn inc_render_beacon(&mut self, surface: &str, outcome: &str) {
        *self
            .render_beacons_total
            .entry((surface.to_string(), outcome.to_string()))
            .or_insert(0) += 1;
    }

    fn record_web_vital(&mut self, name: &str, page: &str, value: f64) {
        let q = self.web_vitals.entry(name.to_string()).or_default();
        if q.len() >= MAX_WEB_VITAL_SAMPLES_PER_METRIC {
            q.pop_front();
        }
        q.push_back(value);
        *self
            .web_vitals_counts
            .entry((name.to_string(), page.to_string()))
            .or_insert(0) += 1;
    }

    fn canary_selfcheck(&self, window_s: i64, now: Instant) -> Value {
        let clamped_window = window_s.clamp(30, CANARY_LATENCY_WINDOW_S);
        let mut hops = Map::new();
        let mut required_ok = true;

        for hop in ["ingest", "sse", "render"] {
            let required = hop == "ingest" || hop == "sse";
            let age_s = self
                .canary_last_obs
                .get(hop)
                .map(|t| (now.saturating_duration_since(*t).as_secs_f64() * 10.0).round() / 10.0);
            let alive = age_s.is_some_and(|a| a < CANARY_ALIVE_THRESHOLD_S);
            if required && !alive {
                required_ok = false;
            }
            hops.insert(
                hop.to_string(),
                json!({
                    "last_obs_age_s": age_s,
                    "required": required,
                    "alive": alive,
                }),
            );
        }

        let ingest_seq = self.canary_seq_last_seen.get("ingest").copied();
        let sse_seq = self.canary_seq_last_seen.get("sse").copied();
        let seq_gap = match (ingest_seq, sse_seq) {
            (Some(i), Some(s)) => Some((i as i128 - s as i128) as i64),
            _ => None,
        };
        let seq_ok = seq_gap.is_some_and(|g| g.abs() < 10);

        let cutoff = now
            .checked_sub(Duration::from_secs(clamped_window as u64))
            .unwrap_or(now);
        let sse_samples: Vec<f64> = self
            .canary_samples
            .iter()
            .filter(|s| s.at >= cutoff && s.hop == "sse" && s.surface == "observer")
            .map(|s| s.latency_s)
            .collect();
        let sse_p95_ms = if sse_samples.is_empty() {
            None
        } else {
            Some(percentile_ms(&sse_samples, 95.0))
        };
        let latency_ok = sse_p95_ms.is_some_and(|v| v <= CANARY_SSE_P95_TARGET_MS);
        let overall_ok = required_ok && seq_ok && latency_ok;

        json!({
            "ok": overall_ok,
            "window_s": clamped_window,
            "hops": Value::Object(hops),
            "seq": {
                "ingest": ingest_seq,
                "sse": sse_seq,
                "gap": seq_gap,
            },
            "metrics": {
                "window_s": clamped_window,
                "sse_sample_count": sse_samples.len(),
                "sse_p95_ms": sse_p95_ms,
            },
        })
    }

    fn clear_all(&mut self) {
        self.ip_buckets.clear();
        self.render_samples.clear();
        self.recent_render_beacons.clear();
        self.client_diagnostics.clear();
        self.timeline_paint.clear();
        self.transcript_latency.clear();
        self.canary_last_obs.clear();
        self.canary_seq_last_seen.clear();
        self.canary_observations_total.clear();
        self.canary_samples.clear();
        self.render_beacons_total.clear();
        self.web_vitals.clear();
        self.web_vitals_counts.clear();
    }
}

#[derive(Default)]
struct OpsState {
    frontend_errors: VecDeque<Value>,
    rate_buckets: HashMap<String, VecDeque<Instant>>,
}

impl OpsState {
    fn check_rate_limit(&mut self, ip: &str, now: Instant) -> bool {
        let cutoff = now
            .checked_sub(Duration::from_secs(OPS_BEACON_RATE_WINDOW_SECS))
            .unwrap_or(now);
        if self.rate_buckets.len() > MAX_OPS_RATE_BUCKETS {
            self.rate_buckets
                .retain(|k, q| k == ip || q.back().is_some_and(|&t| t >= cutoff));
        }
        let q = self.rate_buckets.entry(ip.to_string()).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= OPS_BEACON_RATE_MAX {
            return false;
        }
        q.push_back(now);
        true
    }

    fn push_error(&mut self, entry: Value) {
        if self.frontend_errors.len() >= MAX_FRONTEND_ERRORS {
            self.frontend_errors.pop_front();
        }
        self.frontend_errors.push_back(entry);
    }

    fn recent_errors(&self, max_items: usize) -> Vec<Value> {
        let skip = self.frontend_errors.len().saturating_sub(max_items);
        self.frontend_errors.iter().skip(skip).cloned().collect()
    }

    fn clear_all(&mut self) {
        self.frontend_errors.clear();
        self.rate_buckets.clear();
    }
}

#[derive(Debug, Clone)]
struct DailyUsageBucket {
    count: u64,
    first_at: String,
    last_at: String,
}

#[derive(Default)]
struct FunnelState {
    milestones: BTreeMap<String, String>,
    active_days: BTreeMap<String, Vec<String>>,
    daily_usage: BTreeMap<(String, String, String, String), DailyUsageBucket>,
}

impl FunnelState {
    fn note_usage(&mut self, surface: &str, action: &str, outcome: &str, now: DateTime<Utc>) {
        let stamp = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let day = stamp[..10].to_string();
        let key = (
            day.clone(),
            surface.to_string(),
            action.to_string(),
            outcome.to_string(),
        );
        if let Some(existing) = self.daily_usage.get_mut(&key) {
            existing.count = existing.count.saturating_add(1);
            if stamp < existing.first_at {
                existing.first_at = stamp.clone();
            }
            if stamp > existing.last_at {
                existing.last_at = stamp.clone();
            }
        } else if self.daily_usage.len() < 4_096 {
            self.daily_usage.insert(
                key,
                DailyUsageBucket {
                    count: 1,
                    first_at: stamp.clone(),
                    last_at: stamp.clone(),
                },
            );
        }
        if outcome == "ok" && action.starts_with("open_") {
            let days = self.active_days.entry(surface.to_string()).or_default();
            if !days.contains(&day) && days.len() < 730 {
                days.push(day);
                days.sort();
            }
        }
    }

    fn snapshot(&self, include_usage: bool) -> Value {
        let mut milestones = Map::new();
        for (name, first_at) in &self.milestones {
            milestones.insert(name.clone(), json!({ "first_at": first_at }));
        }
        let web_days = self.active_days.get("web").cloned().unwrap_or_default();
        let ios_days = self.active_days.get("ios").cloned().unwrap_or_default();
        let mut out = json!({
            "milestones": Value::Object(milestones),
            "active_days": {
                "web": web_days,
                "ios": ios_days,
            },
        });
        if include_usage {
            let rows: Vec<Value> = self
                .daily_usage
                .iter()
                .map(|((day, surface, action, outcome), b)| {
                    json!({
                        "day": day,
                        "surface": surface,
                        "action": action,
                        "outcome": outcome,
                        "count": b.count,
                        "first_at": b.first_at,
                        "last_at": b.last_at,
                    })
                })
                .collect();
            out["daily_usage"] = Value::Array(rows);
        }
        out
    }

    fn clear_all(&mut self) {
        self.milestones.clear();
        self.active_days.clear();
        self.daily_usage.clear();
    }
}

#[derive(Default)]
struct AccountRateLimiter {
    buckets: HashMap<String, VecDeque<Instant>>,
}

impl AccountRateLimiter {
    fn check(
        &mut self,
        key: &str,
        limit: usize,
        window_secs: u64,
        now: Instant,
    ) -> Result<(), u64> {
        let window = Duration::from_secs(window_secs);
        let cutoff = now.checked_sub(window).unwrap_or(now);
        if self.buckets.len() > MAX_ACCOUNT_RATE_BUCKETS {
            self.buckets
                .retain(|k, q| k == key || q.back().is_some_and(|&t| t >= cutoff));
        }
        let q = self.buckets.entry(key.to_string()).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= limit {
            let oldest = q.front().copied().unwrap_or(now);
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = window.saturating_sub(elapsed).as_secs() + 1;
            return Err(retry_after);
        }
        q.push_back(now);
        Ok(())
    }

    fn clear(&mut self) {
        self.buckets.clear();
    }
}

/// Per-tenant runtime state for all utility, GDPR, report, telemetry, ops, and
/// funnel routes. Owned by `AppState` as `pub utility: Arc<UtilityRuntimeState>`.
pub struct UtilityRuntimeState {
    pub config: UtilityConfig,
    exports: Mutex<ExportManagerState>,
    telemetry: Mutex<TelemetryState>,
    ops: Mutex<OpsState>,
    funnel: Mutex<FunnelState>,
    account_limiter: Mutex<AccountRateLimiter>,
}

impl Default for UtilityRuntimeState {
    fn default() -> Self {
        Self::new(UtilityConfig::default())
    }
}

impl UtilityRuntimeState {
    pub fn new(config: UtilityConfig) -> Self {
        Self {
            config,
            exports: Mutex::new(ExportManagerState::default()),
            telemetry: Mutex::new(TelemetryState::default()),
            ops: Mutex::new(OpsState::default()),
            funnel: Mutex::new(FunnelState::default()),
            account_limiter: Mutex::new(AccountRateLimiter::default()),
        }
    }

    fn reset_volatile_state(&self) {
        if let Ok(mut g) = self.exports.lock() {
            g.clear_all();
        }
        if let Ok(mut g) = self.telemetry.lock() {
            g.clear_all();
        }
        if let Ok(mut g) = self.ops.lock() {
            g.clear_all();
        }
        if let Ok(mut g) = self.funnel.lock() {
            g.clear_all();
        }
        if let Ok(mut g) = self.account_limiter.lock() {
            g.clear();
        }
    }
}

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

fn peer_from_extensions(ext: &Extensions) -> Option<SocketAddr> {
    ext.get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0)
}

fn ct_eq_secret(presented: Option<&str>, expected: Option<&str>) -> bool {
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

fn require_single_tenant_cfg(cfg: &UtilityConfig) -> Result<(), Response> {
    if !cfg.single_tenant {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"detail": "Multi-tenant agents API is not implemented"})),
        )
            .into_response());
    }
    Ok(())
}

async fn require_admin_caller(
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

fn require_canary_token(headers: &HeaderMap, cfg: &UtilityConfig) -> Result<(), Response> {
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

fn require_internal_token(headers: &HeaderMap, state: &AppState) -> Result<(), Response> {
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

fn is_direct_loopback_request(headers: &HeaderMap, peer: Option<SocketAddr>) -> bool {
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

fn json_err(code: StatusCode, detail: impl Into<String>) -> Response {
    (code, Json(json!({"detail": detail.into()}))).into_response()
}

fn is_safe_export_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_safe_report_filename(name: &str) -> bool {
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
fn write_private_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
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
fn resolve_safe_regular_file_under(root: &Path, relative_components: &[&str]) -> Option<PathBuf> {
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
fn read_safe_regular_file_under(root: &Path, relative_components: &[&str]) -> Option<Vec<u8>> {
    let canonical_target = resolve_safe_regular_file_under(root, relative_components)?;
    fs::read(&canonical_target).ok()
}

fn percentile_ms(samples_seconds: &[f64], p: f64) -> f64 {
    if samples_seconds.is_empty() {
        return 0.0;
    }
    let mut sorted = samples_seconds.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (((p / 100.0) * ((sorted.len() - 1) as f64)).round() as usize)
        .min(sorted.len().saturating_sub(1));
    ((sorted[idx] * 1000.0) * 10.0).round() / 10.0
}

fn percentile_raw(samples: &[f64], p: f64, decimals: u32) -> Option<f64> {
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

fn escape_log_control(value: &str) -> String {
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

// ---------------------------------------------------------------------------
// Pure-Rust Standard PKZIP Stored-Entry Writer (CRC-32 + Local + CD + EOCD)
// ---------------------------------------------------------------------------

/// Compute IEEE 802.3 CRC-32 (reflected polynomial `0xEDB88320`).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn dos_datetime(dt: DateTime<Utc>) -> (u16, u16) {
    let year = dt.year().clamp(1980, 2107) as u16;
    let dos_date = ((year - 1980) << 9) | ((dt.month() as u16) << 5) | (dt.day() as u16);
    let dos_time =
        ((dt.hour() as u16) << 11) | ((dt.minute() as u16) << 5) | ((dt.second() as u16) / 2);
    (dos_time, dos_date)
}

struct ZipEntryMeta {
    name: Vec<u8>,
    crc32: u32,
    size: u32,
    local_header_offset: u32,
    dos_time: u16,
    dos_date: u16,
}

/// Pure-Rust PKZIP stored-entry archive writer (zero extra crate dependencies).
pub struct StoredZipWriter {
    buf: Vec<u8>,
    entries: Vec<ZipEntryMeta>,
    dos_time: u16,
    dos_date: u16,
}

impl StoredZipWriter {
    pub fn new(timestamp: DateTime<Utc>) -> Self {
        let (dos_time, dos_date) = dos_datetime(timestamp);
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
            dos_time,
            dos_date,
        }
    }

    pub fn add_file(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        if self.entries.len() >= usize::from(u16::MAX) {
            return Err("ZIP entry count exceeds 65535".to_string());
        }
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| "ZIP entry filename exceeds 65535 bytes")?;
        let data_len =
            u32::try_from(data.len()).map_err(|_| "ZIP entry exceeds 4 GiB stored limit")?;
        let local_offset =
            u32::try_from(self.buf.len()).map_err(|_| "ZIP archive offset exceeds 4 GiB")?;
        let crc = crc32_ieee(data);

        // Local file header (30 bytes + filename + data)
        self.buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // method 0: STORE
        self.buf.extend_from_slice(&self.dos_time.to_le_bytes());
        self.buf.extend_from_slice(&self.dos_date.to_le_bytes());
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf.extend_from_slice(&data_len.to_le_bytes()); // compressed size
        self.buf.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
        self.buf.extend_from_slice(&name_len.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buf.extend_from_slice(name_bytes);
        self.buf.extend_from_slice(data);

        self.entries.push(ZipEntryMeta {
            name: name_bytes.to_vec(),
            crc32: crc,
            size: data_len,
            local_header_offset: local_offset,
            dos_time: self.dos_time,
            dos_date: self.dos_date,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        let cd_offset = u32::try_from(self.buf.len())
            .map_err(|_| "ZIP central directory offset exceeds 4 GiB")?;
        let entry_count =
            u16::try_from(self.entries.len()).map_err(|_| "ZIP entry count exceeds 65535")?;

        for entry in &self.entries {
            let name_len = entry.name.len() as u16;
            self.buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // CD header sig
            self.buf.extend_from_slice(&0x0314u16.to_le_bytes()); // made by Unix / 2.0
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
            self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // STORE
            self.buf.extend_from_slice(&entry.dos_time.to_le_bytes());
            self.buf.extend_from_slice(&entry.dos_date.to_le_bytes());
            self.buf.extend_from_slice(&entry.crc32.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&name_len.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf
                .extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // external attrs
            self.buf
                .extend_from_slice(&entry.local_header_offset.to_le_bytes());
            self.buf.extend_from_slice(&entry.name);
        }

        let cd_size = u32::try_from(self.buf.len() - (cd_offset as usize))
            .map_err(|_| "ZIP central directory size exceeds 4 GiB")?;

        // End of Central Directory (22 bytes)
        self.buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        self.buf.extend_from_slice(&entry_count.to_le_bytes());
        self.buf.extend_from_slice(&entry_count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment length

        Ok(self.buf)
    }
}

// ---------------------------------------------------------------------------
// Section 1: User Data / GDPR Routes (7)
// ---------------------------------------------------------------------------

fn exports_root(state: &AppState) -> PathBuf {
    state
        .utility
        .config
        .export_root_override
        .clone()
        .unwrap_or_else(|| state.data_dir.join("exports"))
}

fn export_owner_dir(state: &AppState, owner_id: i64) -> PathBuf {
    exports_root(state).join(owner_id.to_string())
}

fn export_zip_path(state: &AppState, owner_id: i64, export_id: &str) -> PathBuf {
    export_owner_dir(state, owner_id).join(format!("{export_id}.zip"))
}

fn export_status_path(state: &AppState, owner_id: i64, export_id: &str) -> PathBuf {
    export_owner_dir(state, owner_id).join(format!("{export_id}.status.json"))
}

fn write_export_status_disk(state: &AppState, status: &ExportStatus) {
    let path = export_status_path(state, status.owner_id, &status.export_id);
    if let Ok(bytes) = serde_json::to_vec(status) {
        let _ = write_private_atomic(&path, &bytes);
    }
}

fn normalize_export_status(
    state: &AppState,
    mut status: ExportStatus,
    is_active_task: bool,
) -> ExportStatus {
    let mut changed = false;
    if (status.state == "queued" || status.state == "running") && !is_active_task {
        status.state = "failed".to_string();
        status.error = Some("The export was interrupted by a restart. Start it again.".to_string());
        status.finished_at = Some(Utc::now().to_rfc3339());
        changed = true;
    }
    if status.state == "ready" {
        if let Some(ref exp_raw) = status.expires_at {
            if let Ok(exp_dt) = DateTime::parse_from_rfc3339(exp_raw) {
                if exp_dt.with_timezone(&Utc) <= Utc::now() {
                    let _ =
                        fs::remove_file(export_zip_path(state, status.owner_id, &status.export_id));
                    status.state = "expired".to_string();
                    status.filename = None;
                    changed = true;
                }
            }
        }
    }
    if changed {
        write_export_status_disk(state, &status);
    }
    status
}

fn load_owner_exports(state: &AppState, owner_id: i64) -> Vec<ExportStatus> {
    let mut by_id: HashMap<String, ExportStatus> = HashMap::new();
    let active_ids: Vec<String>;
    {
        let guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        active_ids = guard.active_cancels.keys().cloned().collect();
        for status in guard.records.values() {
            if status.owner_id == owner_id {
                by_id.insert(status.export_id.clone(), status.clone());
            }
        }
    }

    // Also hydrate any persisted status files from disk (survives restart).
    let owner_dir = export_owner_dir(state, owner_id);
    if let Ok(entries) = fs::read_dir(&owner_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else { continue };
            if !name.ends_with(".status.json") {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
            }
            if let Ok(raw) = fs::read(entry.path()) {
                if let Ok(status) = serde_json::from_slice::<ExportStatus>(&raw) {
                    if status.owner_id == owner_id {
                        by_id.entry(status.export_id.clone()).or_insert(status);
                    }
                }
            }
        }
    }

    let mut items: Vec<ExportStatus> = by_id
        .into_values()
        .map(|s| {
            let active = active_ids.contains(&s.export_id);
            normalize_export_status(state, s, active)
        })
        .collect();
    items.sort_by(|a, b| b.created_at.cmp(&a.created_at));

    if let Ok(mut guard) = state.utility.exports.lock() {
        for item in &items {
            guard.upsert(item.clone());
        }
    }
    items
}

fn get_owner_export(state: &AppState, owner_id: i64, export_id: &str) -> Option<ExportStatus> {
    if !is_safe_export_id(export_id) {
        return None;
    }
    let (cached, is_active) = {
        let guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (
            guard
                .records
                .get(export_id)
                .filter(|r| r.owner_id == owner_id)
                .cloned(),
            guard.active_cancels.contains_key(export_id),
        )
    };
    let status = cached.or_else(|| {
        let bytes = read_safe_regular_file_under(
            &export_owner_dir(state, owner_id),
            &[&format!("{export_id}.status.json")],
        )?;
        let parsed: ExportStatus = serde_json::from_slice(&bytes).ok()?;
        (parsed.owner_id == owner_id).then_some(parsed)
    })?;
    let normalized = normalize_export_status(state, status, is_active);
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.upsert(normalized.clone());
    }
    Some(normalized)
}

fn delete_all_owner_exports(state: &AppState, owner_id: i64) -> Result<usize, String> {
    let mut removed_ids = {
        let mut guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.cancel_owner_exports(owner_id)
    };
    let owner_dir = export_owner_dir(state, owner_id);
    if owner_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&owner_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(stem) = p.file_name().and_then(|n| n.to_str()) {
                    let id = stem
                        .strip_suffix(".zip")
                        .or_else(|| stem.strip_suffix(".status.json"))
                        .unwrap_or(stem);
                    if !removed_ids.iter().any(|x| x == id) {
                        removed_ids.push(id.to_string());
                    }
                }
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        let remaining = fs::read_dir(&owner_dir)
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        if remaining > 0 {
            return Err(format!("{remaining} export file(s) could not be removed"));
        }
    }
    Ok(removed_ids.len())
}

#[derive(Debug, Default)]
struct SessionDeleteReport {
    session_id: String,
    already_deleted: bool,
    raw_objects_deleted: usize,
    render_objects_deleted: usize,
    media_objects_deleted: usize,
    media_objects_retained_shared: usize,
    object_bytes_deleted: u64,
    manifest_rows_retired: usize,
    live_rows_removed: usize,
    search_index_removed: bool,
    archive_rows_deleted: usize,
    archive_files_removed: usize,
    partial: Vec<String>,
}

fn build_deletion_tiers(
    live_touched: bool,
    search_touched: bool,
    object_touched: bool,
    media_touched: bool,
    archive_db_touched: bool,
    archive_files_touched: bool,
    partial: &[String],
) -> Vec<Value> {
    let tier = |name: &str, touched: bool, markers: &[&str]| -> Value {
        let notes: Vec<&str> = partial
            .iter()
            .filter(|note| markers.iter().any(|m| note.contains(m)))
            .map(String::as_str)
            .collect();
        if !notes.is_empty() {
            json!({ "name": name, "state": "incomplete", "detail": notes.join("; ") })
        } else {
            json!({
                "name": name,
                "state": if touched { "deleted" } else { "nothing_there" },
                "detail": "",
            })
        }
    };
    vec![
        tier("live_catalog", live_touched, &["catalog"]),
        tier("search_index", search_touched, &["search index"]),
        tier("object_store", object_touched, &["object file"]),
        tier(
            "media_objects",
            media_touched,
            &["media object", "media file"],
        ),
        tier(
            "archive_database",
            archive_db_touched,
            &["archive database", "archive store still holds"],
        ),
        tier(
            "archive_files",
            archive_files_touched,
            &["archive files", "archive media", "directories"],
        ),
        json!({
            "name": "backups",
            "state": "ages_out",
            "detail": BACKUP_RETENTION_NOTE,
        }),
    ]
}

async fn delete_owned_session_impl(
    state: &AppState,
    session_id: &str,
    owner_id: i64,
    already_deleted: bool,
) -> Result<SessionDeleteReport, (StatusCode, String)> {
    let mut report = SessionDeleteReport {
        session_id: session_id.to_string(),
        already_deleted,
        ..Default::default()
    };

    // 1. Fence first via storage.session.delete.v2 so no new objects can attach.
    let fenced = state
        .catalog
        .call(
            "storage.session.delete.v2",
            json!({
                "session_id": session_id,
                "deletion_id": Uuid::new_v4().hyphenated().to_string(),
                "reason": "user_delete",
                "deleted_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .map_err(|err| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("storage.session.delete.v2 did not complete: {err}"),
            )
        })?;

    report.manifest_rows_retired = (fenced
        .get("retired_raw_objects")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + fenced
            .get("retired_render_objects")
            .and_then(Value::as_u64)
            .unwrap_or(0)
        + fenced
            .get("retired_render_generations")
            .and_then(Value::as_u64)
            .unwrap_or(0)
        + fenced
            .get("retired_media_refs")
            .and_then(Value::as_u64)
            .unwrap_or(0)) as usize;
    report.live_rows_removed = fenced
        .get("live_rows_removed")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    // 2. Delete from search index & embeddings.
    if !state.search.is_enabled() {
        report.partial.push(
            "the search index and embeddings were not deleted: searchd is not running".to_string(),
        );
    } else {
        match state
            .search
            .call(
                "search.session.delete.v2",
                json!({"session_id": session_id}),
            )
            .await
        {
            Ok(_) => report.search_index_removed = true,
            Err(err) => report.partial.push(format!(
                "the search index and embeddings were not deleted: {err}"
            )),
        }
    }

    // 3. Page the fenced purge manifest and remove raw, render, and unshared media objects.
    let mut raw_objs: Vec<(String, String, u64)> = Vec::new();
    let mut render_objs: Vec<(String, String, u64)> = Vec::new();
    let mut media_rows: Vec<Value> = Vec::new();
    let mut after_kind: Option<String> = None;
    let mut after_key: Option<String> = None;

    loop {
        let page = state
            .catalog
            .call(
                "storage.session.purge_manifest.v2",
                json!({
                    "session_id": session_id,
                    "after_kind": after_kind,
                    "after_key": after_key,
                    "limit": 500,
                }),
            )
            .await
            .map_err(|err| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("storage.session.purge_manifest.v2 did not complete: {err}"),
                )
            })?;
        let Some(rows) = page.get("objects").and_then(Value::as_array) else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "media" {
                media_rows.push(row.clone());
            } else {
                let path = row
                    .get("object_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let hash = row
                    .get("object_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let size = row.get("byte_size").and_then(Value::as_u64).unwrap_or(0);
                if kind == "render" {
                    render_objs.push((path, hash, size));
                } else {
                    raw_objs.push((path, hash, size));
                }
            }
        }
        if page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
        let last = rows.last().unwrap();
        after_kind = last.get("kind").and_then(Value::as_str).map(String::from);
        after_key = last.get("key").and_then(Value::as_str).map(String::from);
    }

    if !raw_objs.is_empty() || !render_objs.is_empty() {
        let store = ImmutableObjectStore::new(state.objects_root.clone());
        let mut unverifiable = 0usize;
        for (path, hash, size) in &raw_objs {
            match store.delete_verified_object(path, hash, DELETE_MAX_OBJECT_BYTES) {
                Ok(true) => {
                    report.raw_objects_deleted += 1;
                    report.object_bytes_deleted += *size;
                }
                Ok(false) => {}
                Err(_) => unverifiable += 1,
            }
        }
        for (path, hash, size) in &render_objs {
            match store.delete_verified_object(path, hash, DELETE_MAX_OBJECT_BYTES) {
                Ok(true) => {
                    report.render_objects_deleted += 1;
                    report.object_bytes_deleted += *size;
                }
                Ok(false) => {}
                Err(_) => unverifiable += 1,
            }
        }
        if unverifiable > 0 {
            report.partial.push(format!(
                "{unverifiable} object file(s) did not match their manifest hash and were left in place"
            ));
        }
    }

    if !media_rows.is_empty() {
        let store = ImmutableObjectStore::new(state.objects_root.clone());
        let observed_at = Utc::now().to_rfc3339();
        let mut unverifiable_media = 0usize;
        for row in &media_rows {
            if row.get("shared").and_then(Value::as_bool) == Some(true) {
                report.media_objects_retained_shared += 1;
                continue;
            }
            let Some(media_hash) = row.get("key").and_then(Value::as_str) else {
                continue;
            };
            match state
                .catalog
                .call(
                    "storage.media.commit.v2",
                    json!({
                        "media_hash": media_hash,
                        "state": "deleted",
                        "mime_type": Value::Null,
                        "byte_size": Value::Null,
                        "object_path": Value::Null,
                        "session_refs": [],
                        "observed_at": observed_at,
                    }),
                )
                .await
            {
                Ok(_) => {}
                Err(err) if err.code == "conflict" => {
                    report.media_objects_retained_shared += 1;
                    continue;
                }
                Err(err) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("storage.media.commit.v2 did not complete: {err}"),
                    ));
                }
            }
            if let Some(obj_path) = row.get("object_path").and_then(Value::as_str) {
                let size = row.get("byte_size").and_then(Value::as_u64).unwrap_or(0);
                match store.delete_verified_object(obj_path, media_hash, DELETE_MAX_OBJECT_BYTES) {
                    Ok(true) => {
                        report.media_objects_deleted += 1;
                        report.object_bytes_deleted += size;
                    }
                    Ok(false) => {}
                    Err(_) => unverifiable_media += 1,
                }
            }
        }
        if report.media_objects_retained_shared > 0 {
            report.partial.push(format!(
                "{} media object(s) are still referenced by another session, so their bytes were kept",
                report.media_objects_retained_shared
            ));
        }
        if unverifiable_media > 0 {
            report.partial.push(format!(
                "{unverifiable_media} media file(s) did not match their content hash and were left in place"
            ));
        }
    }

    // 4. Clean up any cached native-state files for this session.
    let native_dir = state
        .data_dir
        .join("native-state")
        .join(owner_id.to_string());
    if native_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&native_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.starts_with(session_id) {
                        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                            if meta.is_file() {
                                report.object_bytes_deleted += meta.len();
                                let _ = fs::remove_file(entry.path());
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(report)
}

/// `DELETE /api/user-data/sessions/{session_id}`
async fn delete_user_session_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete a session") {
        return resp;
    }
    if let Err(resp) =
        enforce_account_rate_limit(&state, "session-delete", caller.owner_id, 120, 60)
    {
        return resp;
    }
    let session_uuid = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };

    let head = match state
        .catalog
        .call(
            "storage.session.purge_manifest.v2",
            json!({
                "session_id": session_uuid,
                "after_kind": Value::Null,
                "after_key": Value::Null,
                "limit": 1,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("storage.session.purge_manifest.v2 did not complete: {err}"),
            );
        }
    };

    let found = head
        .get("session_found")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row_owner = head.get("owner_id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    if !found || row_owner != Some(caller.owner_id) {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("Session {session_uuid} not found"),
        );
    }

    let already_deleted = head
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut report =
        match delete_owned_session_impl(&state, &session_uuid, caller.owner_id, already_deleted)
            .await
        {
            Ok(r) => r,
            Err((code, msg)) => return json_err(code, msg),
        };

    if let Err(err) = delete_all_owner_exports(&state, caller.owner_id) {
        report.partial.push(err);
    }

    let complete = report.partial.is_empty();
    let tiers = build_deletion_tiers(
        report.live_rows_removed > 0 || report.manifest_rows_retired > 0,
        report.search_index_removed,
        report.raw_objects_deleted > 0 || report.render_objects_deleted > 0,
        report.media_objects_deleted > 0,
        report.archive_rows_deleted > 0,
        report.archive_files_removed > 0,
        &report.partial,
    );

    (
        StatusCode::OK,
        Json(json!({
            "session_id": report.session_id,
            "already_deleted": report.already_deleted,
            "complete": complete,
            "partial": report.partial,
            "raw_objects_deleted": report.raw_objects_deleted,
            "render_objects_deleted": report.render_objects_deleted,
            "media_objects_deleted": report.media_objects_deleted,
            "media_objects_retained_shared": report.media_objects_retained_shared,
            "object_bytes_deleted": report.object_bytes_deleted,
            "manifest_rows_retired": report.manifest_rows_retired,
            "live_rows_removed": report.live_rows_removed,
            "search_index_removed": report.search_index_removed,
            "archive_rows_deleted": report.archive_rows_deleted,
            "archive_files_removed": report.archive_files_removed,
            "tiers": tiers,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct AccountDeletionRequest {
    confirm: bool,
    confirmation: String,
}

/// `DELETE /api/user-data/account`
async fn delete_user_account_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<AccountDeletionRequest>,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete the account") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "delete your account") {
        return resp;
    }
    if let Err(resp) = enforce_account_rate_limit(&state, "account-delete", caller.owner_id, 5, 600)
    {
        return resp;
    }

    if !body.confirm {
        return json_err(
            StatusCode::BAD_REQUEST,
            "confirm must be true to delete your account data",
        );
    }
    let email = caller
        .user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if email.is_empty() || body.confirmation.trim().to_lowercase() != email {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Type your account email exactly to confirm.",
        );
    }

    // 1. Revoke all owner device tokens first so machines stop shipping immediately.
    let mut device_tokens_revoked = 0usize;
    if let Ok(list_res) = state
        .catalog
        .call(
            "auth.device.list.v2",
            json!({"owner_id": caller.owner_id, "include_revoked": false}),
        )
        .await
    {
        if let Some(tokens) = list_res.get("tokens").and_then(Value::as_array) {
            for tok in tokens {
                if tok.get("is_valid").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                if let Some(tid) = tok.get("id").and_then(Value::as_str) {
                    if state
                        .catalog
                        .call(
                            "auth.device.revoke.v2",
                            json!({"owner_id": caller.owner_id, "token_id": tid}),
                        )
                        .await
                        .is_ok()
                    {
                        device_tokens_revoked += 1;
                    }
                }
            }
        }
    }
    state.device_token_cache.clear().await;

    // 2. Page every owned session and delete each one.
    let mut sessions_deleted = 0usize;
    let mut raw_objects_deleted = 0usize;
    let mut render_objects_deleted = 0usize;
    let mut media_objects_deleted = 0usize;
    let mut media_objects_retained_shared = 0usize;
    let mut object_bytes_deleted = 0u64;
    let mut manifest_rows_retired = 0usize;
    let mut live_rows_removed = 0usize;
    let mut search_indexes_removed = 0usize;
    let mut partial: Vec<String> = Vec::new();
    let mut after_session_id: Option<String> = None;

    loop {
        let page = match state
            .catalog
            .call(
                "storage.session.owned.list.v2",
                json!({
                    "owner_id": caller.owner_id.to_string(),
                    "after_session_id": after_session_id,
                    "limit": 500,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("storage.session.owned.list.v2 did not complete: {err}"),
                );
            }
        };
        let Some(rows) = page.get("sessions").and_then(Value::as_array) else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let row_owner = row.get("owner_id").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            });
            if row_owner != Some(caller.owner_id) {
                continue;
            }
            let Some(sid) = row.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            let already = row.get("deleted").and_then(Value::as_bool).unwrap_or(false);
            let sr = match delete_owned_session_impl(&state, sid, caller.owner_id, already).await {
                Ok(r) => r,
                Err((code, msg)) => return json_err(code, msg),
            };
            sessions_deleted += 1;
            raw_objects_deleted += sr.raw_objects_deleted;
            render_objects_deleted += sr.render_objects_deleted;
            media_objects_deleted += sr.media_objects_deleted;
            media_objects_retained_shared += sr.media_objects_retained_shared;
            object_bytes_deleted += sr.object_bytes_deleted;
            manifest_rows_retired += sr.manifest_rows_retired;
            live_rows_removed += sr.live_rows_removed;
            if sr.search_index_removed {
                search_indexes_removed += 1;
            }
            for note in sr.partial {
                if !partial.contains(&note) {
                    partial.push(note);
                }
            }
        }
        after_session_id = rows
            .last()
            .and_then(|r| r.get("session_id"))
            .and_then(Value::as_str)
            .map(String::from);
        if page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
    }

    // 3. Remove all exports for this owner.
    let exports_removed = match delete_all_owner_exports(&state, caller.owner_id) {
        Ok(n) => n,
        Err(err) => {
            partial.push(err);
            0
        }
    };

    let complete = partial.is_empty();
    let tiers = build_deletion_tiers(
        live_rows_removed > 0 || manifest_rows_retired > 0,
        search_indexes_removed > 0,
        raw_objects_deleted > 0 || render_objects_deleted > 0,
        media_objects_deleted > 0,
        false,
        false,
        &partial,
    );

    // 4. Request hosted workspace removal if complete and running under a control plane.
    let (workspace_removal, workspace_removal_detail) = if !complete {
        (
            "failed".to_string(),
            "Not requested: some data is still in place. Retry the deletion.".to_string(),
        )
    } else if let (Some(cp_url), Some(tenant), Some(secret)) = (
        state.utility.config.control_plane_url.as_deref(),
        state.utility.config.instance_id.as_deref(),
        state.internal_api_secret.as_deref(),
    ) {
        let url = format!(
            "{}/api/tenant/{tenant}/close-account",
            cp_url.trim_end_matches('/')
        );
        match state
            .http
            .post(&url)
            .header("X-Internal-Token", secret)
            .timeout(Duration::from_secs(20))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => (
                "requested".to_string(),
                "The control plane is removing this workspace and its data directory.".to_string(),
            ),
            Ok(resp) => (
                "failed".to_string(),
                format!("The control plane answered {}", resp.status().as_u16()),
            ),
            Err(err) => (
                "failed".to_string(),
                format!("Could not reach the control plane: {err}"),
            ),
        }
    } else {
        (
            "not_applicable".to_string(),
            "This is not a hosted workspace, so there is no hosted workspace to remove."
                .to_string(),
        )
    };

    (
        StatusCode::OK,
        Json(json!({
            "owner_id": caller.owner_id,
            "sessions_deleted": sessions_deleted,
            "complete": complete,
            "partial": partial,
            "raw_objects_deleted": raw_objects_deleted,
            "render_objects_deleted": render_objects_deleted,
            "media_objects_deleted": media_objects_deleted,
            "media_objects_retained_shared": media_objects_retained_shared,
            "object_bytes_deleted": object_bytes_deleted,
            "manifest_rows_retired": manifest_rows_retired,
            "live_rows_removed": live_rows_removed,
            "search_indexes_removed": search_indexes_removed,
            "archive_rows_deleted": 0,
            "archive_files_removed": 0,
            "tiers": tiers,
            "exports_removed": exports_removed,
            "device_tokens_revoked": device_tokens_revoked,
            "workspace_removal": workspace_removal,
            "workspace_removal_detail": workspace_removal_detail,
        })),
    )
        .into_response()
}

/// `GET /api/user-data/exports`
async fn list_user_exports_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "list exports") {
        return resp;
    }
    let items: Vec<Value> = load_owner_exports(&state, caller.owner_id)
        .into_iter()
        .map(|s| s.to_api_json())
        .collect();
    (StatusCode::OK, Json(Value::Array(items))).into_response()
}

/// `POST /api/user-data/exports`
async fn start_user_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "export data") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "export your data") {
        return resp;
    }
    if let Err(resp) = enforce_account_rate_limit(&state, "export-start", caller.owner_id, 5, 3600)
    {
        return resp;
    }

    // Hydrate any persisted exports before atomically checking/creating one active job per owner.
    let _ = load_owner_exports(&state, caller.owner_id);

    let export_id = Uuid::new_v4().simple().to_string();
    let status = ExportStatus {
        export_id: export_id.clone(),
        owner_id: caller.owner_id,
        state: "queued".to_string(),
        created_at: Utc::now().to_rfc3339(),
        sessions_total: 0,
        sessions_done: 0,
        files_written: 0,
        bytes_written: 0,
        finished_at: None,
        expires_at: None,
        filename: None,
        zip_bytes: None,
        error: None,
    };

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx = Arc::new(cancel_tx);
    {
        let mut guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard
            .records
            .values()
            .find(|e| {
                e.owner_id == caller.owner_id && (e.state == "queued" || e.state == "running")
            })
            .cloned()
        {
            return (StatusCode::ACCEPTED, Json(existing.to_api_json())).into_response();
        }
        guard.upsert(status.clone());
        guard
            .active_cancels
            .insert(export_id.clone(), Arc::clone(&cancel_tx));
    }
    write_export_status_disk(&state, &status);

    let bg_state = state.clone();
    let bg_status = status.clone();
    tokio::spawn(async move {
        run_export_job(bg_state, bg_status, cancel_rx).await;
    });

    (StatusCode::ACCEPTED, Json(status.to_api_json())).into_response()
}

async fn wait_export_cancelled(state: &AppState, mut job_cancel: watch::Receiver<bool>) {
    let tenant_cancel = state.lifecycle.cancel.clone();
    tokio::select! {
        _ = tenant_cancel.cancelled() => {},
        _ = async move {
            if *job_cancel.borrow() {
                return;
            }
            while job_cancel.changed().await.is_ok() {
                if *job_cancel.borrow() {
                    return;
                }
            }
        } => {},
    }
}

async fn run_export_job(
    state: AppState,
    mut status: ExportStatus,
    cancel_rx: watch::Receiver<bool>,
) {
    let export_id = status.export_id.clone();
    let owner_id = status.owner_id;
    let work = build_export_archive(&state, &mut status);

    let outcome = tokio::select! {
        _ = wait_export_cancelled(&state, cancel_rx) => {
            Err(("cancelled", "Export cancelled".to_string()))
        }
        res = work => {
            res.map_err(|e| ("failed", e))
        }
    };

    match outcome {
        Ok(zip_bytes) => {
            let now = Utc::now();
            let filename = format!("longhouse-export-{}.zip", now.format("%Y%m%d-%H%M%S"));
            let zip_path = export_zip_path(&state, owner_id, &export_id);
            match write_private_atomic(&zip_path, &zip_bytes) {
                Ok(()) => {
                    status.state = "ready".to_string();
                    status.filename = Some(filename);
                    status.zip_bytes = Some(zip_bytes.len() as u64);
                    status.finished_at = Some(now.to_rfc3339());
                    status.expires_at =
                        Some((now + ChronoDuration::hours(EXPORT_TTL_HOURS)).to_rfc3339());
                    write_export_status_disk(&state, &status);
                    if let Ok(mut guard) = state.utility.exports.lock() {
                        guard.active_cancels.remove(&export_id);
                        guard.upsert(status);
                    }
                }
                Err(err) => {
                    status.state = "failed".to_string();
                    status.error = Some(format!("Failed writing export zip: {err}"));
                    status.finished_at = Some(now.to_rfc3339());
                    write_export_status_disk(&state, &status);
                    if let Ok(mut guard) = state.utility.exports.lock() {
                        guard.active_cancels.remove(&export_id);
                        guard.upsert(status);
                    }
                }
            }
        }
        Err(("cancelled", _)) => {
            let _ = fs::remove_file(export_zip_path(&state, owner_id, &export_id));
            if let Ok(mut guard) = state.utility.exports.lock() {
                guard.active_cancels.remove(&export_id);
            }
        }
        Err((_, msg)) => {
            let _ = fs::remove_file(export_zip_path(&state, owner_id, &export_id));
            status.state = "failed".to_string();
            status.error = Some(msg.chars().take(500).collect());
            status.finished_at = Some(Utc::now().to_rfc3339());
            write_export_status_disk(&state, &status);
            if let Ok(mut guard) = state.utility.exports.lock() {
                guard.active_cancels.remove(&export_id);
                guard.upsert(status);
            }
        }
    }
}

async fn build_export_archive(
    state: &AppState,
    status: &mut ExportStatus,
) -> Result<Vec<u8>, String> {
    status.state = "running".to_string();
    write_export_status_disk(state, status);
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.upsert(status.clone());
    }

    let owner = status.owner_id.to_string();
    let mut session_ids: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = state
            .catalog
            .call(
                "storage.session.owned.list.v2",
                json!({
                    "owner_id": owner,
                    "after_session_id": after,
                    "limit": 500,
                }),
            )
            .await
            .map_err(|e| format!("catalog list failed: {e}"))?;
        let rows = page
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in &rows {
            if row.get("deleted").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(sid) = row.get("session_id").and_then(Value::as_str) {
                session_ids.push(sid.to_string());
            }
        }
        if rows.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
        after = rows
            .last()
            .and_then(|r| r.get("session_id"))
            .and_then(Value::as_str)
            .map(String::from);
    }

    status.sessions_total = session_ids.len();
    write_export_status_disk(state, status);
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.upsert(status.clone());
    }

    let mut zip = StoredZipWriter::new(Utc::now());
    let mut sessions_manifest = Vec::new();
    let mut counts = json!({
        "sessions": 0u64,
        "raw_objects": 0u64,
        "raw_records": 0u64,
        "media_files": 0u64,
        "inputs": 0u64,
        "input_attachments": 0u64,
        "archive_tables": 0u64,
        "archive_files": 0u64,
    });

    const MAX_EXPORT_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
    let store = ImmutableObjectStore::new(state.objects_root.clone());

    for (idx, session_id) in session_ids.iter().enumerate() {
        if state.lifecycle.cancel.is_cancelled() {
            return Err("Export cancelled".to_string());
        }
        if status.bytes_written > MAX_EXPORT_ARCHIVE_BYTES {
            return Err("Export archive exceeded 512 MiB ceiling".to_string());
        }
        let prefix = format!("sessions/{session_id}");
        let mut after_key: Option<String> = None;
        let mut wrote_meta = false;
        let mut ordinal = 0usize;
        let mut index_lines: Vec<String> = Vec::new();

        loop {
            let manifest = state
                .catalog
                .call(
                    "storage.session.raw_manifest.v2",
                    json!({
                        "session_id": session_id,
                        "owner_id": owner,
                        "after_source_key": after_key,
                        "limit": 50,
                    }),
                )
                .await
                .map_err(|e| format!("raw_manifest failed for {session_id}: {e}"))?;
            if manifest.get("found").and_then(Value::as_bool) != Some(true) {
                break;
            }
            if !wrote_meta {
                let session_val = manifest.get("session").cloned().unwrap_or(Value::Null);
                let meta_bytes =
                    serde_json::to_vec_pretty(&session_val).map_err(|e| e.to_string())?;
                zip.add_file(&format!("{prefix}/session.json"), &meta_bytes)?;
                status.files_written += 1;
                status.bytes_written += meta_bytes.len() as u64;
                wrote_meta = true;
                counts["sessions"] = json!(counts["sessions"].as_u64().unwrap_or(0) + 1);
                sessions_manifest.push(json!({
                    "session_id": session_id,
                    "provider": session_val.get("provider").cloned().unwrap_or(Value::Null),
                }));
            }
            let objects = manifest
                .get("objects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &objects {
                ordinal += 1;
                let obj_path = item
                    .get("object_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let obj_hash = item
                    .get("object_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tenant = item.get("tenant_id").and_then(Value::as_str);
                if let Ok(decoded) =
                    read_raw_object(&state.objects_root, obj_path, obj_hash, tenant)
                {
                    let mut body = Vec::new();
                    for rec in &decoded.spec.records {
                        body.extend_from_slice(&rec.data);
                        if !rec.data.ends_with(b"\n") {
                            body.push(b'\n');
                        }
                    }
                    let env_id = item
                        .get("envelope_id")
                        .and_then(Value::as_str)
                        .unwrap_or("env");
                    let short_env: String = env_id.chars().take(16).collect();
                    let rel_file = format!("{ordinal:06}-{short_env}.jsonl");
                    zip.add_file(&format!("{prefix}/raw/{rel_file}"), &body)?;
                    status.files_written += 1;
                    status.bytes_written += body.len() as u64;
                    counts["raw_objects"] = json!(counts["raw_objects"].as_u64().unwrap_or(0) + 1);
                    counts["raw_records"] = json!(
                        counts["raw_records"].as_u64().unwrap_or(0)
                            + decoded.spec.records.len() as u64
                    );
                    index_lines.push(
                        json!({
                            "file": rel_file,
                            "machine_id": item.get("machine_id"),
                            "provider": item.get("provider"),
                            "opaque_source_id": item.get("opaque_source_id"),
                            "source_epoch": item.get("source_epoch"),
                            "range_start": item.get("range_start"),
                            "range_end": item.get("range_end"),
                            "records": decoded.spec.records.len(),
                        })
                        .to_string(),
                    );
                }
            }
            if objects.is_empty()
                || manifest.get("objects_truncated").and_then(Value::as_bool) != Some(true)
            {
                break;
            }
            let last = objects.last().unwrap();
            let range_start = last.get("range_start").and_then(Value::as_i64).unwrap_or(0);
            after_key = Some(
                json!([
                    last.get("machine_id"),
                    last.get("provider"),
                    last.get("opaque_source_id"),
                    last.get("source_epoch"),
                    format!("{range_start:020}"),
                    last.get("envelope_id"),
                ])
                .to_string(),
            );
        }

        if !index_lines.is_empty() {
            let idx_bytes = format!("{}\n", index_lines.join("\n")).into_bytes();
            zip.add_file(&format!("{prefix}/raw/index.jsonl"), &idx_bytes)?;
            status.files_written += 1;
            status.bytes_written += idx_bytes.len() as u64;
        }

        // Media objects
        let mut after_kind: Option<String> = None;
        let mut after_mkey: Option<String> = None;
        loop {
            let page = match state
                .catalog
                .call(
                    "storage.session.purge_manifest.v2",
                    json!({
                        "session_id": session_id,
                        "after_kind": after_kind,
                        "after_key": after_mkey,
                        "limit": 200,
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => break,
            };
            let rows = page
                .get("objects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for row in &rows {
                if row.get("kind").and_then(Value::as_str) != Some("media")
                    || row.get("state").and_then(Value::as_str) != Some("present")
                {
                    continue;
                }
                let (Some(obj_path), Some(hash), Some(key)) = (
                    row.get("object_path").and_then(Value::as_str),
                    row.get("object_hash").and_then(Value::as_str),
                    row.get("key").and_then(Value::as_str),
                ) else {
                    continue;
                };
                if let Ok(data) = store.read_verified_bytes(obj_path, hash, EXPORT_MAX_MEDIA_BYTES)
                {
                    zip.add_file(&format!("{prefix}/media/{key}.bin"), &data)?;
                    status.files_written += 1;
                    status.bytes_written += data.len() as u64;
                    counts["media_files"] = json!(counts["media_files"].as_u64().unwrap_or(0) + 1);
                }
            }
            if rows.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
                break;
            }
            let last = rows.last().unwrap();
            after_kind = last.get("kind").and_then(Value::as_str).map(String::from);
            after_mkey = last.get("key").and_then(Value::as_str).map(String::from);
        }

        // Inputs
        let mut input_lines: Vec<String> = Vec::new();
        let mut after_input: Option<Vec<String>> = None;
        loop {
            let page = match state
                .catalog
                .call(
                    "session.input.export.list.v2",
                    json!({
                        "owner_id": status.owner_id,
                        "session_id": session_id,
                        "after": after_input,
                        "limit": 200,
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => break,
            };
            let receipts = page
                .get("receipts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for r in &receipts {
                let mut obj = r.as_object().cloned().unwrap_or_default();
                obj.remove("owner_id");
                input_lines.push(Value::Object(obj).to_string());
                counts["inputs"] = json!(counts["inputs"].as_u64().unwrap_or(0) + 1);
            }
            if receipts.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
                break;
            }
            let last = receipts.last().unwrap();
            after_input = Some(vec![
                last.get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                last.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ]);
        }
        if !input_lines.is_empty() {
            let bytes = format!("{}\n", input_lines.join("\n")).into_bytes();
            zip.add_file(&format!("{prefix}/inputs.jsonl"), &bytes)?;
            status.files_written += 1;
            status.bytes_written += bytes.len() as u64;
        }

        status.sessions_done = idx + 1;
        write_export_status_disk(state, status);
        if let Ok(mut guard) = state.utility.exports.lock() {
            guard.upsert(status.clone());
        }
    }

    let readme_bytes = EXPORT_README.as_bytes();
    zip.add_file("README.txt", readme_bytes)?;
    status.files_written += 1;
    status.bytes_written += readme_bytes.len() as u64;

    let manifest = json!({
        "export_id": status.export_id,
        "created_at": status.created_at,
        "owner_id": status.owner_id,
        "counts": counts,
        "sessions": sessions_manifest,
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    zip.add_file("manifest.json", &manifest_bytes)?;
    status.files_written += 1;
    status.bytes_written += manifest_bytes.len() as u64;

    zip.finish()
}

/// `GET /api/user-data/exports/{export_id}`
async fn get_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "inspect an export") {
        return resp;
    }
    let Some(item) = get_owner_export(&state, caller.owner_id, &export_id) else {
        return json_err(StatusCode::NOT_FOUND, "Export not found");
    };
    (StatusCode::OK, Json(item.to_api_json())).into_response()
}

/// `DELETE /api/user-data/exports/{export_id}`
async fn delete_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete an export") {
        return resp;
    }
    if get_owner_export(&state, caller.owner_id, &export_id).is_none() {
        return json_err(StatusCode::NOT_FOUND, "Export not found");
    }
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.cancel_export(&export_id);
    }
    let _ = fs::remove_file(export_zip_path(&state, caller.owner_id, &export_id));
    let _ = fs::remove_file(export_status_path(&state, caller.owner_id, &export_id));
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/user-data/exports/{export_id}/download`
async fn download_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "download an export") {
        return resp;
    }
    if let Err(resp) =
        enforce_account_rate_limit(&state, "export-download", caller.owner_id, 20, 600)
    {
        return resp;
    }
    let Some(item) = get_owner_export(&state, caller.owner_id, &export_id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    };
    if item.state != "ready" {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    }
    let zip_name = format!("{export_id}.zip");
    let Some(zip_path) =
        resolve_safe_regular_file_under(&export_owner_dir(&state, caller.owner_id), &[&zip_name])
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    };
    let file = match tokio::fs::File::open(&zip_path).await {
        Ok(f) => f,
        Err(_) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "Export not found, not ready, or expired",
            );
        }
    };
    let file_len = file.metadata().await.ok().map(|m| m.len());
    let stream = futures_util::stream::unfold(file, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), f))
            }
            Err(err) => Some((Err(err), f)),
        }
    });
    let download_name = item
        .filename
        .as_deref()
        .filter(|n| is_safe_report_filename(n))
        .unwrap_or(&zip_name);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Some(len) = file_len {
        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, v);
        }
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{download_name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

// ---------------------------------------------------------------------------
// Section 2: Bug Report Routes (3)
// ---------------------------------------------------------------------------

fn bug_report_root(state: &AppState) -> PathBuf {
    state
        .utility
        .config
        .bug_report_root_override
        .clone()
        .unwrap_or_else(|| state.data_dir.join("bug-reports"))
}

struct ReportUpload {
    #[allow(dead_code)]
    filename: String,
    mime_type: String,
    data: Vec<u8>,
}

struct ParsedReportForm {
    description: Option<String>,
    context_json: String,
    source_session_id: Option<String>,
    client_report_id: Option<String>,
    files: Vec<ReportUpload>,
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    for part in content_type.split(';').skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"').trim();
                if !b.is_empty() && b.len() <= 128 {
                    return Some(b.to_string());
                }
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_disposition_param(header_val: &str, key: &str) -> Option<String> {
    for part in header_val.split(';').skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn parse_report_multipart(content_type: &str, body: &[u8]) -> Result<ParsedReportForm, Response> {
    let Some(boundary) = extract_multipart_boundary(content_type) else {
        return Err(report_error(
            "invalid_multipart",
            "Expected multipart/form-data request with boundary.",
            StatusCode::BAD_REQUEST,
        ));
    };
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let Some(first_pos) = find_bytes(body, delim_bytes) else {
        return Err(report_error(
            "invalid_multipart",
            "Multipart boundary not found in body.",
            StatusCode::BAD_REQUEST,
        ));
    };

    let mut form = ParsedReportForm {
        description: None,
        context_json: "{}".to_string(),
        source_session_id: None,
        client_report_id: None,
        files: Vec::new(),
    };

    let mut cursor = first_pos + delim_bytes.len();
    let mut sections = 0usize;
    while cursor < body.len() {
        sections += 1;
        if sections > 32 {
            return Err(report_error(
                "invalid_multipart",
                "Too many multipart sections.",
                StatusCode::BAD_REQUEST,
            ));
        }
        if body[cursor..].starts_with(b"--") {
            break;
        }
        if body[cursor..].starts_with(b"\r\n") {
            cursor += 2;
        } else if body[cursor..].starts_with(b"\n") {
            cursor += 1;
        }
        let next_pos = find_bytes(&body[cursor..], delim_bytes).map(|o| cursor + o);
        let section_end = match next_pos {
            Some(p) => p,
            None => break,
        };
        let mut section = &body[cursor..section_end];
        if section.ends_with(b"\r\n") {
            section = &section[..section.len() - 2];
        } else if section.ends_with(b"\n") {
            section = &section[..section.len() - 1];
        }
        cursor = section_end + delim_bytes.len();

        let (hdr_bytes, data_bytes) = if let Some(sep) = find_bytes(section, b"\r\n\r\n") {
            (&section[..sep], &section[sep + 4..])
        } else if let Some(sep) = find_bytes(section, b"\n\n") {
            (&section[..sep], &section[sep + 2..])
        } else {
            continue;
        };

        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        let mut field_name: Option<String> = None;
        let mut filename: Option<String> = None;
        let mut part_ct = "application/octet-stream".to_string();
        for line in hdr_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v.trim();
                if kl == "content-disposition" {
                    field_name = extract_disposition_param(vt, "name");
                    filename = extract_disposition_param(vt, "filename");
                } else if kl == "content-type" {
                    part_ct = vt.to_string();
                }
            }
        }
        match field_name.as_deref() {
            Some("description") => {
                form.description = Some(String::from_utf8_lossy(data_bytes).into_owned());
            }
            Some("context_json") => {
                form.context_json = String::from_utf8_lossy(data_bytes).into_owned();
            }
            Some("source_session_id") => {
                let s = String::from_utf8_lossy(data_bytes).trim().to_string();
                if !s.is_empty() {
                    form.source_session_id = Some(s);
                }
            }
            Some("client_report_id") => {
                let s = String::from_utf8_lossy(data_bytes).trim().to_string();
                if !s.is_empty() {
                    form.client_report_id = Some(s);
                }
            }
            Some("files") => {
                if form.files.len() >= MAX_REPORT_FILES {
                    return Err(report_error(
                        "report_too_many_files",
                        &format!("Too many report images (maximum {MAX_REPORT_FILES})."),
                        StatusCode::BAD_REQUEST,
                    ));
                }
                if data_bytes.len() > MAX_REPORT_FILE_BYTES {
                    return Err(report_error(
                        "report_image_too_large",
                        "An attached image is too large.",
                        StatusCode::PAYLOAD_TOO_LARGE,
                    ));
                }
                form.files.push(ReportUpload {
                    filename: filename.unwrap_or_else(|| "image".to_string()),
                    mime_type: part_ct,
                    data: data_bytes.to_vec(),
                });
            }
            _ => {}
        }
    }
    Ok(form)
}

fn report_error(code: &str, message: &str, status: StatusCode) -> Response {
    (
        status,
        Json(json!({
            "detail": {
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

fn canonical_json_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonical_json_value(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_json_value).collect()),
        other => other.clone(),
    }
}

fn compute_report_payload_sha256(
    description: &str,
    context_bytes: &[u8],
    source_session_id: Option<&str>,
    uploads: &[ReportUpload],
    include_source_session: bool,
) -> String {
    let mut hasher = Sha256::new();
    let mut feed = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    feed(description.as_bytes());
    feed(context_bytes);
    if include_source_session {
        feed(source_session_id.unwrap_or("").as_bytes());
    }
    for u in uploads {
        let base_mime = u
            .mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        feed(base_mime.as_bytes());
        feed(&u.data);
    }
    format!("{:x}", hasher.finalize())
}

fn read_report_manifest_disk(state: &AppState, report_id: &str, owner_id: i64) -> Option<Value> {
    let canonical_id = Uuid::parse_str(report_id.trim())
        .ok()?
        .hyphenated()
        .to_string();
    let bytes =
        read_safe_regular_file_under(&bug_report_root(state), &[&canonical_id, "manifest.json"])?;
    let manifest: Value = serde_json::from_slice(&bytes).ok()?;
    let manifest_owner = manifest.get("owner_id").and_then(Value::as_i64)?;
    if manifest_owner != owner_id {
        return None;
    }
    Some(manifest)
}

/// `POST /api/reports`
async fn upload_bug_report_handler(State(state): State<AppState>, req: Request) -> Response {
    let peer = peer_from_extensions(req.extensions());
    let headers = req.headers().clone();
    let caller = match authenticate_user(&headers, peer, &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth) {
        return resp;
    }

    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let body = match axum::body::to_bytes(req.into_body(), MAX_REPORT_MULTIPART_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return report_error(
                "report_too_large",
                "Bug report upload exceeds the maximum size.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
    };
    let form = match parse_report_multipart(ct, &body) {
        Ok(f) => f,
        Err(resp) => return resp,
    };

    let clean_desc = form.description.as_deref().unwrap_or("").trim().to_string();
    if clean_desc.is_empty() {
        return report_error(
            "report_description_required",
            "A bug description is required.",
            StatusCode::BAD_REQUEST,
        );
    }
    if clean_desc.chars().count() > MAX_REPORT_DESCRIPTION_CHARS {
        return report_error(
            "report_description_too_long",
            "The bug description is too long.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let parsed_ctx: Value =
        match serde_json::from_str::<Value>(if form.context_json.trim().is_empty() {
            "{}"
        } else {
            &form.context_json
        }) {
            Ok(v) if v.is_object() => canonical_json_value(&v),
            _ => {
                return report_error(
                    "report_context_invalid",
                    "The report context is invalid.",
                    StatusCode::BAD_REQUEST,
                );
            }
        };
    let context_bytes = serde_json::to_vec(&parsed_ctx).unwrap_or_else(|_| b"{}".to_vec());
    if context_bytes.len() > MAX_REPORT_CONTEXT_BYTES {
        return report_error(
            "report_context_too_large",
            "The report context is too large.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let normalized_source_session = if let Some(ref raw_sid) = form.source_session_id {
        match Uuid::parse_str(raw_sid) {
            Ok(u) => {
                let sid = u.hyphenated().to_string();
                let check = state
                    .catalog
                    .call(
                        "session.read.v2",
                        json!({"session_id": sid, "owner_id": caller.owner_id}),
                    )
                    .await;
                if let Ok(ref res) = check {
                    if res.get("found").and_then(Value::as_bool) == Some(false) {
                        return json_err(StatusCode::NOT_FOUND, "Session not found");
                    }
                }
                Some(sid)
            }
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid source_session_id"),
        }
    } else {
        None
    };

    let mut total_upload_bytes = 0usize;
    for upload in &form.files {
        let base_mime = upload
            .mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !ALLOWED_REPORT_MIMES.iter().any(|(m, _)| *m == base_mime) {
            return report_error(
                "report_unsupported_media",
                &format!("Unsupported report image type: {base_mime}."),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            );
        }
        if upload.data.is_empty() {
            return report_error(
                "report_image_empty",
                "An attached image is empty.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
        if upload.data.len() > MAX_REPORT_FILE_BYTES {
            return report_error(
                "report_image_too_large",
                "An attached image is too large.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
        total_upload_bytes += upload.data.len();
    }
    if clean_desc.len() + context_bytes.len() + total_upload_bytes > MAX_REPORT_TOTAL_BYTES {
        return report_error(
            "report_too_large",
            "The bug report is too large.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let report_id = match form.client_report_id {
        Some(ref cid) => match Uuid::parse_str(cid) {
            Ok(u) => u.hyphenated().to_string(),
            Err(_) => {
                return report_error(
                    "report_id_invalid",
                    "The report could not be identified.",
                    StatusCode::BAD_REQUEST,
                );
            }
        },
        None => Uuid::new_v4().hyphenated().to_string(),
    };

    let payload_sha256 = compute_report_payload_sha256(
        &clean_desc,
        &context_bytes,
        normalized_source_session.as_deref(),
        &form.files,
        true,
    );
    let legacy_sha256 = compute_report_payload_sha256(
        &clean_desc,
        &context_bytes,
        normalized_source_session.as_deref(),
        &form.files,
        false,
    );

    let root = bug_report_root(&state);
    if let Err(err) = fs::create_dir_all(&root) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed creating report directory: {err}"),
        );
    }
    let final_dir = root.join(&report_id);
    if final_dir.exists() {
        return replay_or_conflict_report(
            &state,
            &report_id,
            caller.owner_id,
            &payload_sha256,
            &legacy_sha256,
        );
    }

    let created_at = Utc::now().to_rfc3339();
    let tmp_dir = root.join(format!(".{report_id}.{}", Uuid::new_v4().simple()));
    if let Err(err) = fs::create_dir_all(&tmp_dir) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed creating temporary report directory: {err}"),
        );
    }

    let mut files_meta = Vec::new();
    let write_all = (|| -> std::io::Result<()> {
        let desc_bytes = clean_desc.as_bytes();
        write_private_atomic(&tmp_dir.join("description.md"), desc_bytes)?;
        files_meta.push(json!({
            "name": "description.md",
            "mime_type": "text/markdown",
            "byte_size": desc_bytes.len(),
            "sha256": sha256_hex(desc_bytes),
            "kind": "description",
        }));
        write_private_atomic(&tmp_dir.join("context.json"), &context_bytes)?;
        files_meta.push(json!({
            "name": "context.json",
            "mime_type": "application/json",
            "byte_size": context_bytes.len(),
            "sha256": sha256_hex(&context_bytes),
            "kind": "context",
        }));
        for (i, upload) in form.files.iter().enumerate() {
            let base_mime = upload
                .mime_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let ext = ALLOWED_REPORT_MIMES
                .iter()
                .find(|(m, _)| *m == base_mime)
                .map(|(_, e)| *e)
                .unwrap_or("bin");
            let fname = format!("image-{i}.{ext}");
            write_private_atomic(&tmp_dir.join(&fname), &upload.data)?;
            files_meta.push(json!({
                "name": fname,
                "mime_type": base_mime,
                "byte_size": upload.data.len(),
                "sha256": sha256_hex(&upload.data),
                "kind": "image",
            }));
        }
        let manifest = json!({
            "schema_version": 1,
            "report_id": report_id,
            "owner_id": caller.owner_id,
            "created_at": created_at,
            "source_session_id": normalized_source_session,
            "payload_sha256": payload_sha256,
            "files": files_meta,
        });
        let mut manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
        manifest_bytes.push(b'\n');
        write_private_atomic(&tmp_dir.join("manifest.json"), &manifest_bytes)?;
        Ok(())
    })();

    if let Err(err) = write_all {
        let _ = fs::remove_dir_all(&tmp_dir);
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed writing bug report: {err}"),
        );
    }

    if let Err(_) = fs::rename(&tmp_dir, &final_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        if final_dir.exists() {
            return replay_or_conflict_report(
                &state,
                &report_id,
                caller.owner_id,
                &payload_sha256,
                &legacy_sha256,
            );
        }
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed publishing bug report",
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "report_id": report_id,
            "created_at": created_at,
            "source_session_id": normalized_source_session,
            "files": files_meta,
        })),
    )
        .into_response()
}

fn replay_or_conflict_report(
    state: &AppState,
    report_id: &str,
    owner_id: i64,
    payload_sha256: &str,
    legacy_sha256: &str,
) -> Response {
    let Some(manifest) = read_report_manifest_disk(state, report_id, owner_id) else {
        return report_error(
            "report_id_conflict",
            "The report could not be reused.",
            StatusCode::CONFLICT,
        );
    };
    let stored = manifest
        .get("payload_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !stored.is_empty() && stored != payload_sha256 && stored != legacy_sha256 {
        return report_error(
            "report_id_conflict",
            "This report id was already used for different evidence.",
            StatusCode::CONFLICT,
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "report_id": manifest.get("report_id"),
            "created_at": manifest.get("created_at"),
            "source_session_id": manifest.get("source_session_id"),
            "files": manifest.get("files").cloned().unwrap_or_else(|| json!([])),
        })),
    )
        .into_response()
}

/// `GET /api/agents/reports/{report_id}/manifest`
async fn get_bug_report_manifest_handler(
    State(state): State<AppState>,
    AxumPath(report_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let principal = match verify_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
        Err(AgentAuthError::DelegateToUpstream) => {
            return json_err(StatusCode::UNAUTHORIZED, "Invalid agent credentials");
        }
    };
    let Some(manifest) = read_report_manifest_disk(&state, &report_id, principal.owner_id) else {
        return json_err(StatusCode::NOT_FOUND, "report not found");
    };
    (StatusCode::OK, Json(manifest)).into_response()
}

/// `GET /api/agents/reports/{report_id}/files/{filename}`
async fn get_bug_report_file_handler(
    State(state): State<AppState>,
    AxumPath((report_id, filename)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let principal = match verify_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
        Err(AgentAuthError::DelegateToUpstream) => {
            return json_err(StatusCode::UNAUTHORIZED, "Invalid agent credentials");
        }
    };
    if !is_safe_report_filename(&filename) {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    }
    let Ok(canonical_id) = Uuid::parse_str(report_id.trim()).map(|u| u.hyphenated().to_string())
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    let Some(manifest) = read_report_manifest_disk(&state, &canonical_id, principal.owner_id)
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    let Some(entry) = manifest
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| {
            files
                .iter()
                .find(|item| item.get("name").and_then(Value::as_str) == Some(filename.as_str()))
        })
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };

    let expected_size = entry.get("byte_size").and_then(Value::as_u64);
    let Some(bytes) =
        read_safe_regular_file_under(&bug_report_root(&state), &[&canonical_id, &filename])
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    if expected_size != Some(bytes.len() as u64) {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    }

    let (served_mime, safety_headers) =
        media_safety_headers(entry.get("mime_type").and_then(Value::as_str));
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(served_mime));
    for (k, v) in safety_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.to_ascii_lowercase().as_bytes()),
            HeaderValue::from_str(v),
        ) {
            h.insert(hn, hv);
        }
    }
    if !h.contains_key(header::CONTENT_DISPOSITION) {
        if let Ok(v) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    resp
}

// ---------------------------------------------------------------------------
// Section 3: Telemetry Routes (11)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CanaryObservationReq {
    canary_seq: u64,
    hop: String,
    #[serde(default = "default_canary_surface")]
    surface: String,
    latency_ms: u64,
}

fn default_canary_surface() -> String {
    "server".to_string()
}

/// `POST /api/telemetry/canary-observation`
async fn canary_observation_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(obs): Json<CanaryObservationReq>,
) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    if !matches!(obs.hop.as_str(), "ingest" | "sse" | "render")
        || obs.surface.len() > 32
        || obs.latency_ms > 600_000
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid canary observation fields",
        );
    }
    {
        let mut guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_canary(
            obs.canary_seq,
            &obs.hop,
            &obs.surface,
            obs.latency_ms,
            Instant::now(),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "hop": obs.hop, "seq": obs.canary_seq })),
    )
        .into_response()
}

/// `GET /api/telemetry/canary-session`
async fn canary_session_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    let result = match state
        .catalog
        .call(
            "storage.session.canary.lookup.v2",
            json!({
                "observed_at": Utc::now().to_rfc3339(),
                "max_age_seconds": 300,
            }),
        )
        .await
    {
        Ok(v) if v.is_object() => v,
        Ok(_) | Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "catalog_unavailable",
                        "message": "Canary session lookup catalog is unavailable.",
                    }
                })),
            )
                .into_response();
        }
    };

    match result.get("session_id") {
        None | Some(Value::Null) => {
            (StatusCode::OK, Json(json!({"session_id": Value::Null}))).into_response()
        }
        Some(Value::String(s)) => match Uuid::parse_str(s) {
            Ok(u) if u.hyphenated().to_string() == *s => {
                (StatusCode::OK, Json(json!({"session_id": s}))).into_response()
            }
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "catalog_unavailable",
                        "message": "Canary session lookup returned an invalid session_id.",
                    }
                })),
            )
                .into_response(),
        },
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": {
                    "code": "catalog_unavailable",
                    "message": "Canary session lookup returned an invalid session_id.",
                }
            })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ClientDiagnosticEntryReq {
    at_ms: i64,
    stage: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClientDiagnosticsBatchReq {
    surface: String,
    #[serde(default)]
    device_label: Option<String>,
    #[serde(default)]
    app_build: Option<String>,
    entries: Vec<ClientDiagnosticEntryReq>,
}

/// `POST /api/telemetry/client-diagnostics`
async fn client_diagnostics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<ClientDiagnosticsBatchReq>,
) -> Response {
    if !matches!(batch.surface.as_str(), "web" | "ios")
        || batch.device_label.as_deref().is_some_and(|s| s.len() > 64)
        || batch.app_build.as_deref().is_some_and(|s| s.len() > 64)
        || batch.entries.len() > 200
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid client diagnostics batch",
        );
    }
    for entry in &batch.entries {
        if !(0..=MAX_CLIENT_AT_MS).contains(&entry.at_ms)
            || entry.stage.len() > 64
            || entry.detail.as_deref().is_some_and(|s| s.len() > 512)
            || entry.session_id.as_deref().is_some_and(|s| s.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid client diagnostic entry",
            );
        }
    }

    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, Instant::now()) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let safe_device = batch.device_label.as_deref().map(escape_log_control);
    let safe_build = batch.app_build.as_deref().map(escape_log_control);
    for entry in &batch.entries {
        let safe_stage = escape_log_control(&entry.stage);
        let safe_detail = entry.detail.as_deref().map(escape_log_control);
        let safe_session = entry.session_id.as_deref().map(escape_log_control);
        tracing::info!(
            target: "longhouse.client_diag",
            surface = %batch.surface,
            device = ?safe_device,
            build = ?safe_build,
            session = ?safe_session,
            at_ms = entry.at_ms,
            stage = %safe_stage,
            detail = ?safe_detail,
            "client_diag"
        );
        guard.push_client_diagnostic(json!({
            "surface": batch.surface,
            "device_label": safe_device,
            "app_build": safe_build,
            "session_id": safe_session,
            "at_ms": entry.at_ms,
            "stage": safe_stage,
            "detail": safe_detail,
        }));
    }
    (
        StatusCode::OK,
        Json(json!({ "accepted": batch.entries.len() })),
    )
        .into_response()
}

#[derive(Debug, Deserialize, Serialize)]
struct WebKitRenderDiagnostics {
    stage: String,
    payload_byte_size: u64,
    row_count: u64,
    #[serde(default)]
    latest_item_id: Option<String>,
    #[serde(default)]
    payload_fingerprint: Option<String>,
    #[serde(default)]
    render_duration_ms: Option<u64>,
    render_sequence: u64,
    js_failure_count: u64,
    should_stick_to_bottom: bool,
    web_view_loaded: bool,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RenderBeaconReq {
    event_id: String,
    #[serde(default)]
    session_id: Option<String>,
    surface: String,
    #[serde(default = "default_render_kind")]
    render_kind: String,
    #[serde(default)]
    managed: bool,
    emitted_at_ms: i64,
    rendered_at_ms: i64,
    #[serde(default)]
    clock_skew_ms: i64,
    #[serde(default)]
    server_fanout_at_ms: Option<i64>,
    #[serde(default)]
    client_received_at_ms: Option<i64>,
    #[serde(default)]
    pubsub_seq: Option<i64>,
    #[serde(default)]
    state_commit_seq: Option<i64>,
    #[serde(default)]
    state_phase: Option<String>,
    #[serde(default)]
    state_observed_at_ms: Option<i64>,
    #[serde(default)]
    webkit: Option<WebKitRenderDiagnostics>,
}

fn default_render_kind() -> String {
    "event".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SingleOrBatch<T> {
    Single(T),
    Batch(Vec<T>),
}

/// `POST /api/telemetry/client-render`
async fn client_render_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(payload): Json<SingleOrBatch<RenderBeaconReq>>,
) -> Response {
    let beacons = match payload {
        SingleOrBatch::Single(b) => vec![b],
        SingleOrBatch::Batch(v) => v,
    };
    for b in &beacons {
        if b.event_id.len() > 128
            || b.session_id.as_deref().is_some_and(|s| s.len() > 128)
            || !matches!(b.surface.as_str(), "web" | "ios")
            || !matches!(b.render_kind.as_str(), "event" | "state")
            || b.state_phase.as_deref().is_some_and(|s| s.len() > 64)
            || b.state_commit_seq.is_some_and(|v| v < 0)
        {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid render beacon");
        }
        if let Some(ref wk) = b.webkit {
            if !matches!(
                wk.stage.as_str(),
                "queued" | "rendered" | "failed" | "duplicate"
            ) || wk.payload_byte_size > 5_000_000
                || wk.row_count > 50_000
            {
                return json_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid webkit render diagnostics",
                );
            }
        }
    }

    let now_mono = Instant::now();
    let now_utc = Utc::now().to_rfc3339();
    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, now_mono) {
        guard.inc_render_beacon("web", "rate_limited");
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let mut accepted = 0usize;
    let mut dropped_skew = 0usize;
    let mut dropped_range = 0usize;

    for b in beacons {
        if b.clock_skew_ms.abs() > MAX_CLOCK_SKEW_MS {
            dropped_skew += 1;
            guard.inc_render_beacon(&b.surface, "skewed");
            continue;
        }
        let mut latency_ms = (b.rendered_at_ms - b.clock_skew_ms) - b.emitted_at_ms;
        if latency_ms < 0 {
            if latency_ms > -500 {
                latency_ms = 0;
            } else {
                dropped_range += 1;
                guard.inc_render_beacon(&b.surface, "negative");
                continue;
            }
        }
        let latency_s = (latency_ms as f64) / 1000.0;
        let observed_at = DateTime::from_timestamp_millis(b.rendered_at_ms - b.clock_skew_ms)
            .map(|dt| dt.to_rfc3339());
        let record = json!({
            "session_id": b.session_id,
            "event_id": b.event_id,
            "surface": b.surface,
            "managed": b.managed,
            "latency_ms": latency_ms,
            "emitted_at_ms": b.emitted_at_ms,
            "rendered_at_ms": b.rendered_at_ms,
            "clock_skew_ms": b.clock_skew_ms,
            "server_fanout_at_ms": b.server_fanout_at_ms,
            "client_received_at_ms": b.client_received_at_ms,
            "pubsub_seq": b.pubsub_seq,
            "render_kind": b.render_kind,
            "state_commit_seq": b.state_commit_seq,
            "state_phase": b.state_phase,
            "state_observed_at_ms": b.state_observed_at_ms,
            "webkit": b.webkit,
            "observed_at": observed_at,
            "received_at": now_utc,
        });

        if latency_s > MAX_LATENCY_S {
            dropped_range += 1;
            guard.inc_render_beacon(&b.surface, "stale");
            if b.webkit.is_some() {
                guard.push_recent_render_beacon(record);
                accepted += 1;
            }
            continue;
        }

        let delivery_ms = match (b.server_fanout_at_ms, b.client_received_at_ms) {
            (Some(fanout), Some(recv)) if fanout > 0 => Some((recv - b.clock_skew_ms) - fanout),
            _ => None,
        };
        let not_live = match delivery_ms {
            None => Some("unanchored"),
            Some(d) if d > MAX_LIVE_DELIVERY_MS => Some("replayed"),
            _ => None,
        };
        if b.webkit.as_ref().is_some_and(|w| w.stage == "failed") {
            guard.inc_render_beacon(&b.surface, "render_failed");
        } else if let Some(reason) = not_live {
            guard.inc_render_beacon(&b.surface, reason);
        } else {
            guard.inc_render_beacon(&b.surface, "ok");
            if b.render_kind == "event" {
                guard.push_render_sample(RenderLatencySample {
                    at: now_mono,
                    surface: b.surface.clone(),
                    managed: b.managed,
                    latency_s,
                });
            }
        }
        guard.push_recent_render_beacon(record);
        accepted += 1;
    }

    (
        StatusCode::OK,
        Json(json!({
            "accepted": accepted,
            "dropped_skew": dropped_skew,
            "dropped_range": dropped_range,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct RecentRenderQuery {
    session_id: Option<String>,
    event_id: Option<String>,
    limit: Option<usize>,
}

/// `GET /api/telemetry/client-render/recent`
async fn recent_client_render_handler(
    State(state): State<AppState>,
    Query(query): Query<RecentRenderQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let normalized_sid = if let Some(ref sid) = query.session_id {
        match Uuid::parse_str(sid.trim()) {
            Ok(u) => Some(u.hyphenated().to_string()),
            Err(_) => return (StatusCode::OK, Json(json!({ "items": [] }))).into_response(),
        }
    } else {
        None
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let items: Vec<Value> = guard
        .recent_render_beacons
        .iter()
        .rev()
        .filter(|item| {
            if let Some(ref sid) = normalized_sid {
                if item.get("session_id").and_then(Value::as_str) != Some(sid.as_str()) {
                    return false;
                }
            }
            if let Some(ref eid) = query.event_id {
                if item.get("event_id").and_then(Value::as_str) != Some(eid.as_str()) {
                    return false;
                }
            }
            true
        })
        .take(limit)
        .cloned()
        .collect();
    (StatusCode::OK, Json(json!({ "items": items }))).into_response()
}

#[derive(Debug, Deserialize)]
struct WindowQuery {
    window_s: Option<i64>,
}

/// `GET /api/telemetry/latency-summary`
async fn latency_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<WindowQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let raw_window = query.window_s.unwrap_or(900);
    let eff_window = raw_window.clamp(30, 3600) as u64;
    let now = Instant::now();
    let cutoff = now
        .checked_sub(Duration::from_secs(eff_window))
        .unwrap_or(now);

    let mut groups: BTreeMap<(String, bool), Vec<f64>> = BTreeMap::new();
    {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for s in &guard.render_samples {
            if s.at >= cutoff {
                groups
                    .entry((s.surface.clone(), s.managed))
                    .or_default()
                    .push(s.latency_s);
            }
        }
    }

    let summary: Vec<Value> = groups
        .into_iter()
        .map(|((surface, managed), vals)| {
            json!({
                "surface": surface,
                "managed": managed,
                "count": vals.len(),
                "p50_ms": percentile_ms(&vals, 50.0),
                "p95_ms": percentile_ms(&vals, 95.0),
                "p99_ms": percentile_ms(&vals, 99.0),
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "window_s": raw_window,
            "groups": summary,
        })),
    )
        .into_response()
}

/// `GET /api/telemetry/selfcheck`
async fn telemetry_selfcheck_handler(
    State(state): State<AppState>,
    Query(query): Query<WindowQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    let window_s = query.window_s.unwrap_or(900);
    let mut result = {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.canary_selfcheck(window_s, Instant::now())
    };

    let speed_snap = state.projectors.speed_snapshot();
    let speed_verdict = speed_snap.get("selfcheck").cloned().unwrap_or_else(|| {
        json!({
            "ok": true,
            "available": speed_snap.get("available").and_then(Value::as_bool).unwrap_or(false),
            "window": "1h",
            "failures": [],
            "slos": [],
        })
    });
    let writer_after_open = speed_snap
        .get("writer_after_open")
        .cloned()
        .unwrap_or_else(|| json!({"available": false}));

    let unserved_rows = match state
        .catalog
        .call("storage.render.unserved.health.v2", json!({}))
        .await
    {
        Ok(mut v) => {
            let ok = v.get("session_count").and_then(Value::as_i64) == Some(0);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".to_string(), json!(ok));
                obj.insert("available".to_string(), json!(true));
            }
            v
        }
        Err(_) => json!({"ok": Value::Null, "available": false}),
    };

    let storage_churn = match state
        .catalog
        .call("storage.churn.health.v2", json!({}))
        .await
    {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("available".to_string(), json!(true));
            }
            v
        }
        Err(_) => json!({"ok": Value::Null, "available": false}),
    };

    if let Some(obj) = result.as_object_mut() {
        obj.insert("speed".to_string(), speed_verdict);
        obj.insert("unserved_rows".to_string(), unserved_rows);
        obj.insert("storage_churn".to_string(), storage_churn);
        obj.insert("writer_after_open".to_string(), writer_after_open);
    }

    (StatusCode::OK, Json(result)).into_response()
}

#[derive(Debug, Deserialize)]
struct TimelinePaintSampleReq {
    view: String,
    #[serde(default)]
    session_id: Option<String>,
    arrival_to_paint_ms: f64,
    #[serde(default)]
    server_now_ms: Option<i64>,
    #[serde(default)]
    painted_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TimelinePaintBatchReq {
    #[serde(default = "default_web_surface")]
    surface: String,
    #[serde(default)]
    clock_skew_ms: i64,
    samples: Vec<TimelinePaintSampleReq>,
}

fn default_web_surface() -> String {
    "web".to_string()
}

/// `POST /api/telemetry/timeline-paint`
async fn timeline_paint_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<TimelinePaintBatchReq>,
) -> Response {
    if !matches!(batch.surface.as_str(), "web" | "ios") || batch.samples.len() > 100 {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid timeline paint batch",
        );
    }
    for s in &batch.samples {
        if !matches!(s.view.as_str(), "rail" | "timeline")
            || !(0.0..=600_000.0).contains(&s.arrival_to_paint_ms)
            || s.session_id.as_deref().is_some_and(|v| v.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid timeline paint sample",
            );
        }
    }

    let now = Instant::now();
    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, now) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let mut accepted = 0usize;
    for s in batch.samples {
        guard.push_timeline_paint(TimelinePaintRecord {
            at: now,
            surface: batch.surface.clone(),
            view: s.view.clone(),
            hop: "arrival".to_string(),
            latency_s: s.arrival_to_paint_ms / 1000.0,
        });
        accepted += 1;
        if let (Some(server_now), Some(painted)) = (s.server_now_ms, s.painted_at_ms) {
            if batch.clock_skew_ms.abs() <= MAX_CLOCK_SKEW_MS {
                let server_ms = (painted - batch.clock_skew_ms) - server_now;
                if server_ms >= -500 && (server_ms as f64) <= MAX_LATENCY_S * 1000.0 {
                    guard.push_timeline_paint(TimelinePaintRecord {
                        at: now,
                        surface: batch.surface.clone(),
                        view: s.view,
                        hop: "server".to_string(),
                        latency_s: (server_ms.max(0) as f64) / 1000.0,
                    });
                }
            }
        }
    }
    (StatusCode::OK, Json(json!({ "accepted": accepted }))).into_response()
}

#[derive(Debug, Deserialize)]
struct TranscriptPaintSampleReq {
    #[serde(default)]
    session_id: Option<String>,
    #[allow(dead_code)]
    trace: HashMap<String, Option<f64>>,
    #[allow(dead_code)]
    #[serde(default)]
    server_fanout_at_ms: Option<i64>,
    #[allow(dead_code)]
    #[serde(default)]
    frame_server_now_ms: Option<i64>,
    #[serde(default)]
    wake_to_delta_ms: Option<f64>,
    wake_to_rows_ms: f64,
    commit_to_paint_ms: f64,
    #[serde(default = "default_via_http")]
    via: String,
    #[serde(default)]
    reason: Option<String>,
}

fn default_via_http() -> String {
    "http".to_string()
}

#[derive(Debug, Deserialize)]
struct TranscriptPaintBatchReq {
    #[serde(default = "default_web_surface")]
    surface: String,
    #[serde(default)]
    rtt_ms: Option<f64>,
    samples: Vec<TranscriptPaintSampleReq>,
}

/// `POST /api/telemetry/transcript-latency`
async fn transcript_latency_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<TranscriptPaintBatchReq>,
) -> Response {
    let started = Instant::now();
    if !matches!(batch.surface.as_str(), "web" | "ios")
        || batch.rtt_ms.is_some_and(|r| !(0.0..=60_000.0).contains(&r))
        || batch.samples.len() > 50
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid transcript latency batch",
        );
    }
    for s in &batch.samples {
        if !matches!(s.via.as_str(), "wake" | "delta" | "http")
            || !(0.0..=600_000.0).contains(&s.wake_to_rows_ms)
            || !(0.0..=600_000.0).contains(&s.commit_to_paint_ms)
            || s.wake_to_delta_ms
                .is_some_and(|v| !(0.0..=600_000.0).contains(&v))
            || s.session_id.as_deref().is_some_and(|v| v.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid transcript latency sample",
            );
        }
        if let Some(ref reason) = s.reason {
            if reason.is_empty()
                || reason.len() > 64
                || !reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || matches!(b, b'_' | b':' | b'.'))
            {
                return json_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid transcript latency reason",
                );
            }
        }
    }

    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, started) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let count = batch.samples.len();
    for s in batch.samples {
        guard.push_transcript_latency(TranscriptPaintRecord {
            at: started,
            surface: batch.surface.clone(),
            via: s.via,
            wake_to_rows_ms: s.wake_to_rows_ms,
            commit_to_paint_ms: s.commit_to_paint_ms,
        });
    }
    drop(guard);

    let server_ms = format!("{:.1}", started.elapsed().as_secs_f64() * 1000.0);
    let mut resp = (StatusCode::OK, Json(json!({ "accepted": count }))).into_response();
    if let Ok(v) = HeaderValue::from_str(&server_ms) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-longhouse-server-ms"), v);
    }
    resp
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum UsageBeaconBody {
    Plain(String),
    Wrapped { action: String },
}

/// `POST /api/telemetry/usage`
async fn usage_beacon_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<UsageBeaconBody>,
) -> Response {
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, false).await
    {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "record web usage") {
        return resp;
    }
    if !state.utility.config.funnel_usage_enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let action = match body {
        UsageBeaconBody::Plain(s) => s,
        UsageBeaconBody::Wrapped { action } => action,
    };
    if !WEB_ACTIONS.contains(&action.as_str()) {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let allowed = {
        let mut guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take_token(&ip, Instant::now())
    };
    if allowed {
        if let Ok(mut funnel) = state.utility.funnel.lock() {
            funnel.note_usage("web", &action, "ok", Utc::now());
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
struct WebVitalSampleReq {
    name: String,
    value: f64,
}

#[derive(Debug, Deserialize)]
struct WebVitalsBatchReq {
    #[serde(default = "default_other_page")]
    page: String,
    vitals: Vec<WebVitalSampleReq>,
}

fn default_other_page() -> String {
    "other".to_string()
}

fn normalize_web_vital_page(pathname: &str) -> &'static str {
    let seg = pathname.trim_matches('/').split('/').next().unwrap_or("");
    if seg.is_empty() {
        return "root";
    }
    WEB_VITAL_PAGES
        .iter()
        .copied()
        .find(|&p| p == seg)
        .unwrap_or("other")
}

/// `POST /api/telemetry/web-vitals`
async fn web_vitals_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<WebVitalsBatchReq>,
) -> Response {
    if batch.page.len() > 256 || batch.vitals.len() > 8 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid web vitals batch");
    }
    for v in &batch.vitals {
        if !matches!(v.name.as_str(), "LCP" | "INP" | "TTFB" | "CLS")
            || !(0.0..=600_000.0).contains(&v.value)
        {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid web vital sample");
        }
    }

    let ip = get_client_ip(&headers, peer_from_extensions(&ext));
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, Instant::now()) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let page = normalize_web_vital_page(&batch.page);
    for v in &batch.vitals {
        guard.record_web_vital(&v.name, page, v.value);
    }
    (
        StatusCode::OK,
        Json(json!({ "accepted": batch.vitals.len() })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Section 4: Admin Routes (3)
// ---------------------------------------------------------------------------

/// `GET /api/admin/super-admin-status`
async fn admin_super_admin_status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let user_email = caller
        .user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_super_admin = !user_email.is_empty()
        && state
            .utility
            .config
            .admin_emails
            .iter()
            .any(|e| e == &user_email);
    (
        StatusCode::OK,
        Json(json!({ "is_super_admin": is_super_admin })),
    )
        .into_response()
}

/// `POST /api/admin/reset-database`
async fn admin_reset_database_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if !state.utility.config.e2e_reset_enabled {
        return json_err(
            StatusCode::FORBIDDEN,
            "This endpoint is available only in test:e2e.",
        );
    }

    let catalog_result = match state
        .catalog
        .call("test.user_data.reset.v2", json!({}))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("E2E catalog reset failed: {err}"),
            );
        }
    };
    let search_result = if state.search.is_enabled() {
        match state
            .search
            .call("test.user_data.reset.v2", json!({}))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("E2E search reset failed: {err}"),
                );
            }
        }
    } else {
        json!({"ok": true, "disabled": true})
    };

    state.device_token_cache.clear().await;
    state.utility.reset_volatile_state();

    (
        StatusCode::OK,
        Json(json!({
            "message": "E2E catalog and search data cleared successfully",
            "operation": "clear_data",
            "catalog": catalog_result,
            "search": search_result,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct ConfigureTestSessionRuntimeReq {
    #[serde(default = "default_e2e_provider")]
    provider: String,
    #[serde(default = "default_e2e_project")]
    project: String,
    #[serde(default = "default_e2e_cwd")]
    cwd: String,
    #[serde(default = "default_execution_home")]
    execution_home: String,
    #[serde(default)]
    managed_transport: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    managed_session_name: Option<String>,
    #[serde(default)]
    observed_at: Option<String>,
}

fn default_e2e_provider() -> String {
    "codex".to_string()
}
fn default_e2e_project() -> String {
    "e2e".to_string()
}
fn default_e2e_cwd() -> String {
    "/tmp".to_string()
}
fn default_execution_home() -> String {
    "managed_local".to_string()
}

/// `POST /api/admin/test/sessions/{session_id}/runtime`
async fn admin_configure_test_session_runtime_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
    Json(req): Json<ConfigureTestSessionRuntimeReq>,
) -> Response {
    let caller = match require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if !state.utility.config.e2e_reset_enabled {
        return json_err(
            StatusCode::FORBIDDEN,
            "This endpoint is available only in test:e2e.",
        );
    }
    if req.execution_home != "managed_local" {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "execution_home must be managed_local",
        );
    }
    let session_id = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "session_id must be a valid UUID"),
    };

    let managed_transport = req
        .managed_transport
        .unwrap_or_else(|| "codex_app_server".to_string());
    if !matches!(
        managed_transport.as_str(),
        "claude_channel_bridge"
            | "codex_app_server"
            | "opencode_server_bridge"
            | "opencode_process"
            | "antigravity_hook_inbox"
            | "antigravity_process"
    ) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Unsupported managed_transport",
        );
    }

    let observed_at = req
        .observed_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);
    let device_id = req.device_id.unwrap_or_else(|| "e2e-machine".to_string());
    let managed_session_name = req
        .managed_session_name
        .unwrap_or_else(|| format!("e2e-{}", &session_id[..8]));

    let launch = match state
        .catalog
        .call(
            "session.launch.local.create.v2",
            json!({
                "launch": {
                    "owner_id": caller.owner_id,
                    "git_repo": Value::Null,
                    "git_branch": Value::Null,
                    "started_at": observed_at.to_rfc3339(),
                    "expires_at": (observed_at + ChronoDuration::minutes(5)).to_rfc3339(),
                    "plan": {
                        "session_id": session_id,
                        "provider": req.provider,
                        "provider_session_id": Uuid::new_v4().hyphenated().to_string(),
                        "device_id": device_id,
                        "cwd": req.cwd,
                        "project": req.project,
                        "display_name": "Browser E2E managed session",
                        "managed_session_name": managed_session_name,
                        "permission_mode": "bypass",
                        "launch_actor": "human_shell",
                        "launch_surface": "terminal",
                        "environment": "test:e2e",
                        "origin_kind": "helm",
                        "hidden_from_default_timeline": 0,
                        "managed_transport": managed_transport,
                        "attach_command": "",
                        "provider_config": {},
                    }
                }
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("E2E catalog launch failed: {err}"),
            );
        }
    };

    let run_id = launch
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Err(err) = state
        .catalog
        .call(
            "session.launch.local.finish.v2",
            json!({
                "outcome": {
                    "session_id": session_id,
                    "run_id": run_id,
                    "owner_id": caller.owner_id,
                    "device_id": device_id,
                    "state": "adopted",
                    "error_code": Value::Null,
                    "error_message": Value::Null,
                    "observed_at": (observed_at + ChronoDuration::seconds(1)).to_rfc3339(),
                }
            }),
        )
        .await
    {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("E2E catalog finish failed: {err}"),
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "session_id": session_id,
            "execution_home": "managed_local",
            "managed_transport": managed_transport,
            "device_id": device_id,
            "managed_session_name": managed_session_name,
            "ended_at": Value::Null,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Section 5: Observability Routes (3)
// ---------------------------------------------------------------------------

fn parse_health_window(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err("Window must look like 15m, 1h, or 7d.");
    }
    let unit = trimmed
        .chars()
        .last()
        .map(|c| c.to_ascii_lowercase())
        .ok_or("Window must look like 15m, 1h, or 7d.")?;
    let mult: i64 = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return Err("Window must look like 15m, 1h, or 7d."),
    };
    let count_str = trimmed[..trimmed.len() - 1].trim();
    if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Window must look like 15m, 1h, or 7d.");
    }
    let count = count_str
        .parse::<i64>()
        .map_err(|_| "Window must be between 1 minute and 7 days.")?;
    let total_secs = count.saturating_mul(mult);
    if total_secs <= 0 || total_secs > 7 * 86_400 {
        return Err("Window must be between 1 minute and 7 days.");
    }
    Ok(format!("{count}{unit}"))
}

#[derive(Debug, Deserialize)]
struct SessionTitlesCheckQuery {
    window: Option<String>,
}

/// `GET /api/agents/observability/checks/session_titles`
async fn observability_session_titles_handler(
    State(state): State<AppState>,
    Query(query): Query<SessionTitlesCheckQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(err) = verify_agents_caller(&headers, &state).await {
        return match err {
            AgentAuthError::Http(code, body) => (code, Json(body)).into_response(),
            AgentAuthError::DelegateToUpstream => {
                json_err(StatusCode::UNAUTHORIZED, "Invalid agent credentials")
            }
        };
    }

    let window_label = match parse_health_window(query.window.as_deref().unwrap_or("15m")) {
        Ok(w) => w,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let generated_at = Utc::now().to_rfc3339();

    if !state.utility.config.ai_titles_enabled {
        return (
            StatusCode::OK,
            Json(json!({
                "check": "session_titles",
                "verdict": "ok",
                "coverage": "full",
                "window": window_label,
                "generated_at": generated_at,
                "headline": "Session titles are off here; titles fall back to the first prompt.",
                "signals": {
                    "titles_off_reason": "ai_titles_disabled",
                },
            })),
        )
            .into_response();
    }

    let health = match state
        .catalog
        .call("storage.session.title.dependency.health.v2", json!({}))
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::OK,
                Json(json!({
                    "check": "session_titles",
                    "verdict": "unknown",
                    "coverage": "none",
                    "window": window_label,
                    "generated_at": generated_at,
                    "headline": "Session title dependency health is unavailable.",
                    "signals": Value::Null,
                })),
            )
                .into_response();
        }
    };

    let deps = health.get("dependencies").and_then(Value::as_array);
    if deps.is_none_or(|d| d.is_empty()) {
        return (
            StatusCode::OK,
            Json(json!({
                "check": "session_titles",
                "verdict": "unknown",
                "coverage": "none",
                "window": window_label,
                "generated_at": generated_at,
                "headline": "Session title dependency has not reported yet.",
                "signals": Value::Null,
            })),
        )
            .into_response();
    }
    let deps = deps.unwrap();

    let blocked = health
        .get("blocked_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let opened = health
        .get("open_dependencies")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let open_deps: Vec<&Value> = deps
        .iter()
        .filter(|d| d.get("state").and_then(Value::as_str).unwrap_or("") != "healthy")
        .collect();
    let open_avail = open_deps
        .iter()
        .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("availability"))
        .count();
    let open_auth = open_deps
        .iter()
        .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("authentication"))
        .count();
    let open_unclassified = open_deps.len().saturating_sub(open_avail + open_auth);
    let terminal = health
        .get("terminal_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let pending = health
        .get("pending_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let overdue = health
        .get("overdue_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let degraded = health.get("status").and_then(Value::as_str) == Some("degraded");

    let (verdict, headline) = if opened > 0 {
        (
            "degraded",
            format!(
                "Session title generation is degraded; {blocked} session{} blocked.",
                if blocked == 1 { "" } else { "s" }
            ),
        )
    } else if terminal > 0 {
        (
            "degraded",
            format!(
                "Session title generation has {terminal} terminal obligation{}.",
                if terminal == 1 { "" } else { "s" }
            ),
        )
    } else if degraded {
        if overdue > 0 {
            (
                "degraded",
                format!(
                    "Session title generation is behind; {overdue} obligation{} overdue.",
                    if overdue == 1 { "" } else { "s" }
                ),
            )
        } else {
            (
                "degraded",
                format!(
                    "Session title generation is behind; {pending} obligation{} pending.",
                    if pending == 1 { "" } else { "s" }
                ),
            )
        }
    } else {
        (
            "ok",
            "Session title generation dependency is healthy.".to_string(),
        )
    };

    let mut signals = Map::new();
    signals.insert("open_dependencies".to_string(), json!(opened));
    signals.insert(
        "open_availability_dependencies".to_string(),
        json!(open_avail),
    );
    signals.insert(
        "open_authentication_dependencies".to_string(),
        json!(open_auth),
    );
    signals.insert(
        "open_unclassified_dependencies".to_string(),
        json!(open_unclassified),
    );
    signals.insert("blocked_sessions".to_string(), json!(blocked));
    signals.insert("pending_sessions".to_string(), json!(pending));
    signals.insert("overdue_sessions".to_string(), json!(overdue));
    signals.insert("terminal_sessions".to_string(), json!(terminal));
    signals.insert(
        "terminal_shared_failure_sessions".to_string(),
        json!(health
            .get("terminal_shared_failure_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    signals.insert(
        "oldest_pending_age_seconds".to_string(),
        health
            .get("oldest_pending_age_seconds")
            .cloned()
            .unwrap_or(Value::Null),
    );
    signals.insert(
        "oldest_overdue_age_seconds".to_string(),
        health
            .get("oldest_overdue_age_seconds")
            .cloned()
            .unwrap_or(Value::Null),
    );
    signals.insert(
        "backlog_degraded_after_seconds".to_string(),
        json!(health
            .get("backlog_degraded_after_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    let scheduler = state.projectors.title_health_snapshot();
    if let Some(sched_obj) = scheduler.as_object() {
        for (k, v) in sched_obj {
            signals.insert(k.clone(), v.clone());
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "check": "session_titles",
            "verdict": verdict,
            "coverage": "full",
            "window": window_label,
            "generated_at": generated_at,
            "headline": headline,
            "signals": Value::Object(signals),
        })),
    )
        .into_response()
}

/// `GET /api/agents/observability/sessions/{session_id}/pushes`
async fn observability_session_pushes_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(err) = verify_agents_caller(&headers, &state).await {
        return match err {
            AgentAuthError::Http(code, body) => (code, Json(body)).into_response(),
            AgentAuthError::DelegateToUpstream => {
                json_err(StatusCode::UNAUTHORIZED, "Invalid agent credentials")
            }
        };
    }
    let session_id = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };
    let pushes = state.projectors.recent_pushes(&session_id);
    (
        StatusCode::OK,
        Json(json!({
            "session_id": session_id,
            "pushes": pushes,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct ObservabilityMachinesHealthQuery {
    device_id: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
    stale_after_seconds: Option<i64>,
    recent_within_hours: Option<i64>,
}

fn derived_machine_health_to_json(h: &DerivedMachineHealth) -> Value {
    json!({
        "device_id": h.device_id,
        "version": h.version,
        "last_heartbeat_at": h.last_heartbeat_at.to_rfc3339(),
        "heartbeat_age_seconds": h.heartbeat_age_seconds,
        "stale_after_seconds": h.stale_after_seconds,
        "is_stale": h.is_stale,
        "status": h.status,
        "status_reason": h.status_reason,
        "status_summary": h.status_summary,
        "reasons": h.reasons,
        "suggested_action_ids": h.suggested_action_ids,
        "last_ship_at": h.last_ship_at,
        "last_ship_attempt_at": h.last_ship_attempt_at,
        "last_ship_result": h.last_ship_result,
        "last_ship_latency_ms": h.last_ship_latency_ms,
        "last_ship_http_status": h.last_ship_http_status,
        "last_ship_error_kind": h.last_ship_error_kind,
        "last_ship_error_message": h.last_ship_error_message,
        "ship_attempts_1h": h.ship_attempts_1h,
        "ship_successes_1h": h.ship_successes_1h,
        "ship_success_rate_1h": h.ship_success_rate_1h,
        "ship_rate_limited_1h": h.ship_rate_limited_1h,
        "ship_server_errors_1h": h.ship_server_errors_1h,
        "ship_payload_rejections_1h": h.ship_payload_rejections_1h,
        "ship_payload_too_large_1h": h.ship_payload_too_large_1h,
        "ship_retryable_client_errors_1h": h.ship_retryable_client_errors_1h,
        "ship_connect_errors_1h": h.ship_connect_errors_1h,
        "ship_latency_p50_ms_1h": h.ship_latency_p50_ms_1h,
        "ship_latency_p95_ms_1h": h.ship_latency_p95_ms_1h,
        "ship_attempts_10m": h.ship_attempts_10m,
        "ship_successes_10m": h.ship_successes_10m,
        "ship_rate_limited_10m": h.ship_rate_limited_10m,
        "ship_server_errors_10m": h.ship_server_errors_10m,
        "ship_retryable_client_errors_10m": h.ship_retryable_client_errors_10m,
        "ship_connect_errors_10m": h.ship_connect_errors_10m,
        "spool_pending": h.spool_pending,
        "spool_dead": h.spool_dead,
        "archive_repair": h.archive_repair,
        "runtime_event_outbox": h.runtime_event_outbox,
        "history_import": h.history_import,
        "resource_usage": h.resource_usage,
        "parse_errors_1h": h.parse_errors_1h,
        "disk_free_bytes": h.disk_free_bytes.unwrap_or(0),
        "is_offline": h.is_offline,
    })
}

/// `GET /api/observability/machines/health`
async fn observability_machines_health_handler(
    State(state): State<AppState>,
    Query(query): Query<ObservabilityMachinesHealthQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 100",
        );
    }
    let stale_after = query
        .stale_after_seconds
        .unwrap_or(DEFAULT_HEARTBEAT_STALE_SECS);
    if !(60..=86_400).contains(&stale_after) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "stale_after_seconds must be between 60 and 86400",
        );
    }
    let recent_hours = query
        .recent_within_hours
        .unwrap_or(DEFAULT_HEARTBEAT_RECENT_HOURS);
    if !(1..=24 * 30).contains(&recent_hours) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "recent_within_hours must be between 1 and 720",
        );
    }

    let now = Utc::now();
    let recent_after = (now - ChronoDuration::hours(recent_hours)).to_rfc3339();
    let payload = match state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": caller.owner_id,
                "device_id": query.device_id,
                "recent_after": recent_after,
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": err.code,
                        "message": err.message,
                    }
                })),
            )
                .into_response();
        }
    };

    let mut derived: Vec<DerivedMachineHealth> = payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| derive_machine_health(row, stale_after, now))
        .filter(|h| {
            query
                .status
                .as_deref()
                .map(|s| s.trim().eq_ignore_ascii_case(&h.status))
                .unwrap_or(true)
        })
        .collect();

    derived.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "broken" => 0,
            "degraded" => 1,
            "offline" => 2,
            "healthy" => 3,
            _ => 4,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| b.last_heartbeat_at.cmp(&a.last_heartbeat_at))
    });

    let total = derived.len();
    let machines: Vec<Value> = derived
        .iter()
        .take(limit)
        .map(derived_machine_health_to_json)
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "machines": machines,
            "total": total,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Section 6: Ops Routes (2)
// ---------------------------------------------------------------------------

/// `POST /api/ops/beacon`
async fn ops_beacon_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    body: Bytes,
) -> Response {
    if body.len() <= OPS_BEACON_MAX_BODY_BYTES {
        let ip = get_client_ip(&headers, peer_from_extensions(&ext));
        let mut guard = state.utility.ops.lock().unwrap_or_else(|e| e.into_inner());
        if guard.check_rate_limit(&ip, Instant::now()) {
            if let Ok(Value::Object(mut map)) = serde_json::from_slice::<Value>(&body) {
                map.insert("ts".to_string(), json!(Utc::now().to_rfc3339()));
                map.insert("ip".to_string(), json!(ip));
                guard.push_error(Value::Object(map));
            }
        }
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `GET /api/ops/errors`
async fn ops_errors_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let items = {
        let guard = state.utility.ops.lock().unwrap_or_else(|e| e.into_inner());
        guard.recent_errors(100)
    };
    (StatusCode::OK, Json(Value::Array(items))).into_response()
}

// ---------------------------------------------------------------------------
// Section 7: Provider Action Coverage, Models, Speed, System, Internal, Metrics (10)
// ---------------------------------------------------------------------------

struct ProviderContractSpec {
    name: &'static str,
    delegation_spawn_absent: bool,
    delegation_bg_absent: bool,
    codex_pause_answers: bool,
}

const MANAGED_PROVIDERS: &[ProviderContractSpec] = &[
    ProviderContractSpec {
        name: "antigravity",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "claude",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "codex",
        delegation_spawn_absent: false,
        delegation_bg_absent: true,
        codex_pause_answers: true,
    },
    ProviderContractSpec {
        name: "cursor",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "omp",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "opencode",
        delegation_spawn_absent: false,
        delegation_bg_absent: false,
        codex_pause_answers: false,
    },
    ProviderContractSpec {
        name: "pi",
        delegation_spawn_absent: true,
        delegation_bg_absent: true,
        codex_pause_answers: false,
    },
];

fn build_provider_action_row(spec: &ProviderContractSpec) -> Value {
    let subagent_proofs = json!([
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "task_child_attached_to_primary_parent"
        },
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "nested_subagent_attached_to_subagent_parent"
        }
    ]);
    let fork_proofs = json!([
        {
            "scenario": "opencode_orchestration_projection",
            "assertion": "fork_remains_timeline_visible"
        }
    ]);

    let make_action = |id: &str,
                       label: &str,
                       state: &str,
                       reason_code: &str,
                       reason: String,
                       proof_refs: Value| {
        json!({
            "id": id,
            "product_label": label,
            "state": state,
            "reason_code": reason_code,
            "reason": reason,
            "proof_refs": proof_refs,
        })
    };

    let mut actions = Map::new();
    actions.insert(
        "observe_transcript".to_string(),
        make_action(
            "observe_transcript",
            "Observe transcript",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves transcript_binding.".to_string(),
            json!([]),
        ),
    );
    if spec.delegation_spawn_absent {
        let msg = format!(
            "Managed provider contract declares transcript signal delegation.spawn=upstream_absent for {}.",
            spec.name
        );
        actions.insert(
            "observe_child_sessions".to_string(),
            make_action(
                "observe_child_sessions",
                "Observe child sessions",
                "absent",
                "provider_surface_absent",
                msg.clone(),
                json!([]),
            ),
        );
        actions.insert(
            "classify_forks".to_string(),
            make_action(
                "classify_forks",
                "Classify forks",
                "unknown",
                "observation_proof_missing",
                "Observation proof is missing or not passing.".to_string(),
                fork_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_subagents".to_string(),
            make_action(
                "classify_subagents",
                "Classify subagents",
                "absent",
                "provider_surface_absent",
                msg,
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "observe_child_sessions".to_string(),
            make_action(
                "observe_child_sessions",
                "Observe child sessions",
                "unknown",
                "required_proof_missing",
                "Required harness assertions are missing or not passing.".to_string(),
                subagent_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_forks".to_string(),
            make_action(
                "classify_forks",
                "Classify forks",
                "unknown",
                "observation_proof_missing",
                "Observation proof is missing or not passing.".to_string(),
                fork_proofs.clone(),
            ),
        );
        actions.insert(
            "classify_subagents".to_string(),
            make_action(
                "classify_subagents",
                "Classify subagents",
                "unknown",
                "required_proof_missing",
                "Required harness assertions are missing or not passing.".to_string(),
                subagent_proofs,
            ),
        );
    }
    actions.insert(
        "send_prompt".to_string(),
        make_action(
            "send_prompt",
            "Send prompt",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves send_input.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "send_async_prompt".to_string(),
        make_action(
            "send_async_prompt",
            "Send async prompt",
            "unknown",
            "proof_requirement_undeclared",
            "No proof requirement is declared.".to_string(),
            json!([]),
        ),
    );
    if spec.codex_pause_answers {
        actions.insert(
            "structured_question".to_string(),
            make_action(
                "structured_question",
                "Structured question",
                "supported",
                "provider_pause_answer_supported",
                "Codex structured question requests can be detected and answered through managed pause response.".to_string(),
                json!([]),
            ),
        );
        actions.insert(
            "plan_approval".to_string(),
            make_action(
                "plan_approval",
                "Plan approval",
                "supported",
                "provider_pause_answer_supported",
                "Codex plan approval requests are detected and answered through managed pause response.".to_string(),
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "structured_question".to_string(),
            make_action(
                "structured_question",
                "Structured question",
                "read_only",
                "provider_pause_detect_only",
                "Longhouse can detect structured questions for this provider, but answer delivery is not proven.".to_string(),
                json!([]),
            ),
        );
        actions.insert(
            "plan_approval".to_string(),
            make_action(
                "plan_approval",
                "Plan approval",
                "unknown",
                "provider_surface_unproven",
                "Plan approval semantics are not proven for this provider.".to_string(),
                json!([]),
            ),
        );
    }
    actions.insert(
        "abort".to_string(),
        make_action(
            "abort",
            "Interrupt turn",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves interrupt.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "reattach".to_string(),
        make_action(
            "reattach",
            "Reattach",
            "supported",
            "contract_proven",
            "Managed provider contract declares and proves reattach.".to_string(),
            json!([]),
        ),
    );
    actions.insert(
        "fork".to_string(),
        make_action(
            "fork",
            "Create fork",
            "unknown",
            "observation_proof_missing",
            "Observation proof is missing or not passing.".to_string(),
            fork_proofs,
        ),
    );
    actions.insert(
        "switch_actor".to_string(),
        make_action(
            "switch_actor",
            "Switch active actor",
            "unknown",
            "provider_actor_switch_unmapped",
            "Provider actor switching is not yet mapped to a Longhouse control contract."
                .to_string(),
            json!([]),
        ),
    );
    if spec.delegation_bg_absent {
        actions.insert(
            "background_task_status".to_string(),
            make_action(
                "background_task_status",
                "Background task status",
                "absent",
                "provider_surface_absent",
                format!(
                    "Managed provider contract declares transcript signal delegation.background=upstream_absent for {}.",
                    spec.name
                ),
                json!([]),
            ),
        );
    } else {
        actions.insert(
            "background_task_status".to_string(),
            make_action(
                "background_task_status",
                "Background task status",
                "unknown",
                "provider_background_status_unproven",
                "Background task status is not yet proven as a provider action surface."
                    .to_string(),
                json!([]),
            ),
        );
    }

    let mut summary = Map::new();
    for st in ["supported", "read_only", "unknown", "unsupported", "absent"] {
        let count = actions
            .values()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some(st))
            .count();
        summary.insert(st.to_string(), json!(count));
    }

    json!({
        "provider": spec.name,
        "actions": Value::Object(actions),
        "summary": Value::Object(summary),
    })
}

#[derive(Debug, Deserialize)]
struct ProviderCoverageQuery {
    provider: Option<String>,
}

/// `GET /api/agents/providers/action-coverage`
async fn provider_action_coverage_handler(
    State(state): State<AppState>,
    Query(query): Query<ProviderCoverageQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(err) = verify_agents_caller(&headers, &state).await {
        return match err {
            AgentAuthError::Http(code, body) => (code, Json(body)).into_response(),
            AgentAuthError::DelegateToUpstream => {
                json_err(StatusCode::UNAUTHORIZED, "Invalid agent credentials")
            }
        };
    }

    let selected: Vec<&ProviderContractSpec> = if let Some(ref p) = query.provider {
        let norm = p.trim().to_ascii_lowercase();
        match MANAGED_PROVIDERS.iter().find(|s| s.name == norm) {
            Some(spec) => vec![spec],
            None => {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("Unknown managed provider: {p}"),
                );
            }
        }
    } else {
        MANAGED_PROVIDERS.iter().collect()
    };

    let mut providers = Map::new();
    for spec in selected {
        providers.insert(spec.name.to_string(), build_provider_action_row(spec));
    }

    (
        StatusCode::OK,
        Json(json!({
            "schema_version": 1,
            "source": "zerg.provider_contract.provider_action_coverage",
            "states": ["supported", "read_only", "unknown", "unsupported", "absent"],
            "providers": Value::Object(providers),
        })),
    )
        .into_response()
}

/// `GET /api/models/`
async fn get_models_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let role = caller
        .user
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("USER");
    let cfg = &state.utility.config;
    if role == "ADMIN" || cfg.allowed_models_non_admin.is_empty() {
        return (StatusCode::OK, Json(&cfg.models)).into_response();
    }
    let filtered: Vec<&ModelApiEntry> = cfg
        .models
        .iter()
        .filter(|m| cfg.allowed_models_non_admin.iter().any(|a| a == &m.id))
        .collect();
    (StatusCode::OK, Json(filtered)).into_response()
}

#[derive(Debug, Deserialize)]
struct SpeedQuery {
    window: Option<String>,
}

/// `GET /api/speed`
async fn read_speed_handler(
    State(state): State<AppState>,
    Query(query): Query<SpeedQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let window = query.window.as_deref().unwrap_or("1h");
    let window_seconds: i64 = match window {
        "1h" => 3_600,
        "24h" => 86_400,
        "7d" => 604_800,
        _ => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "window must be one of 1h, 24h, 7d",
            );
        }
    };

    let now = Utc::now();
    let writer_stats = state.catalog.call("writer.stats.v2", json!({})).await.ok();
    let speed_snap = state.projectors.speed_snapshot();

    // Machine ship hop (worst machine 1h rolling latency from heartbeats)
    let mut machine_ship = json!({
        "hop": "machine_ship",
        "title": "Machine ship",
        "source": "engine heartbeat, 1 h rolling, worst machine",
        "n": Value::Null,
        "p50_ms": Value::Null,
        "p95_ms": Value::Null,
        "p99_ms": Value::Null,
        "diagnostic": false,
        "note": Value::Null,
    });
    if let Ok(hb_payload) = state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": caller.owner_id,
                "device_id": Value::Null,
                "recent_after": (now - ChronoDuration::hours(1)).to_rfc3339(),
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        let derived: Vec<DerivedMachineHealth> = hb_payload
            .get("heartbeats")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|r| derive_machine_health(r, 3600, now))
            .collect();
        let p50s: Vec<i64> = derived
            .iter()
            .filter_map(|d| d.ship_latency_p50_ms_1h)
            .collect();
        let p95s: Vec<i64> = derived
            .iter()
            .filter_map(|d| d.ship_latency_p95_ms_1h)
            .collect();
        if let Some(&worst_p95) = p95s.iter().max() {
            let count = p95s.len();
            machine_ship["p50_ms"] = p50s
                .iter()
                .max()
                .map(|&v| json!(v as f64))
                .unwrap_or(Value::Null);
            machine_ship["p95_ms"] = json!(worst_p95 as f64);
            machine_ship["note"] = json!(format!(
                "worst of {count} machine{}, last hour",
                if count == 1 { "" } else { "s" }
            ));
        }
    }

    let (canary, web_vitals, arrival_paint, server_paint, wake_to_rows, commit_to_paint) = {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let canary = guard.canary_selfcheck(900, Instant::now());
        let vitals: Vec<Value> = ["LCP", "INP", "TTFB", "CLS"]
            .iter()
            .map(|&name| {
                let vals: Vec<f64> = guard
                    .web_vitals
                    .get(name)
                    .map(|q| q.iter().copied().collect())
                    .unwrap_or_default();
                let decimals = if name == "CLS" { 4 } else { 1 };
                json!({
                    "name": name,
                    "unit": if name == "CLS" { "score" } else { "ms" },
                    "n": vals.len(),
                    "p50": if vals.len() >= 2 { percentile_raw(&vals, 50.0, decimals) } else { None },
                    "p75": if vals.len() >= 5 { percentile_raw(&vals, 75.0, decimals) } else { None },
                    "p95": if vals.len() >= 20 { percentile_raw(&vals, 95.0, decimals) } else { None },
                })
            })
            .collect();
        let arr: Vec<f64> = guard
            .timeline_paint
            .iter()
            .filter(|r| r.hop == "arrival")
            .map(|r| r.latency_s)
            .collect();
        let srv: Vec<f64> = guard
            .timeline_paint
            .iter()
            .filter(|r| r.hop == "server")
            .map(|r| r.latency_s)
            .collect();
        let w2r: Vec<f64> = guard
            .transcript_latency
            .iter()
            .map(|r| r.wake_to_rows_ms / 1000.0)
            .collect();
        let c2p: Vec<f64> = guard
            .transcript_latency
            .iter()
            .map(|r| r.commit_to_paint_ms / 1000.0)
            .collect();
        (canary, vitals, arr, srv, w2r, c2p)
    };

    let make_hop = |hop: &str, title: &str, source: &str, vals: &[f64], note: Option<&str>| {
        json!({
            "hop": hop,
            "title": title,
            "source": source,
            "n": vals.len(),
            "p50_ms": if vals.len() >= 2 { Some(percentile_ms(vals, 50.0)) } else { None },
            "p95_ms": if vals.len() >= 20 { Some(percentile_ms(vals, 95.0)) } else { None },
            "p99_ms": if vals.len() >= 100 { Some(percentile_ms(vals, 99.0)) } else { None },
            "diagnostic": false,
            "note": note,
        })
    };

    let writer_obj = writer_stats
        .as_ref()
        .and_then(|v| v.get("writer"))
        .and_then(Value::as_object);
    let catalog_writer = json!({
        "available": writer_obj.is_some(),
        "depth": writer_obj.and_then(|w| w.get("depth")).cloned().unwrap_or(Value::Null),
        "max_depth": writer_obj.and_then(|w| w.get("max_depth")).cloned().unwrap_or(Value::Null),
        "peak_depth": writer_obj.and_then(|w| w.get("peak_depth")).cloned().unwrap_or(Value::Null),
        "active_label": writer_obj.and_then(|w| w.get("active_label")).cloned().unwrap_or(Value::Null),
        "active_age_ms": writer_obj.and_then(|w| w.get("active_age_ms")).cloned().unwrap_or(Value::Null),
        "rejected_busy": writer_obj.and_then(|w| w.get("rejected_busy")).cloned().unwrap_or(Value::Null),
        "expired_before_execution": writer_obj.and_then(|w| w.get("expired_before_execution")).cloned().unwrap_or(Value::Null),
        "accepting": writer_obj.and_then(|w| w.get("accepting")).cloned().unwrap_or(Value::Null),
        "queue_wait": speed_snap.pointer("/catalog_writer/queue_wait").cloned().unwrap_or_else(|| json!({"n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null})),
        "exec": speed_snap.pointer("/catalog_writer/exec").cloned().unwrap_or_else(|| json!({"n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null})),
        "labels": speed_snap.pointer("/catalog_writer/labels").cloned().unwrap_or_else(|| json!([])),
    });

    let required_hops_alive = canary
        .get("hops")
        .and_then(Value::as_object)
        .map(|hops| {
            hops.values()
                .filter(|h| h.get("required").and_then(Value::as_bool) == Some(true))
                .all(|h| h.get("alive").and_then(Value::as_bool) == Some(true))
        })
        .unwrap_or(false);

    let ledger = speed_snap.get("ledger").cloned().unwrap_or_else(|| {
        json!({
            "available": speed_snap.get("available").and_then(Value::as_bool).unwrap_or(false),
            "start_id": Value::Null,
            "oldest_minute": Value::Null,
            "newest_minute": Value::Null,
            "minutes": 0,
            "window_minutes": 0,
        })
    });

    let read_path = speed_snap.get("read_path").cloned().unwrap_or_else(|| {
        json!([
            make_hop(
                "server_paint",
                "Server write to paint",
                "timeline_paint_seconds{hop=server}",
                &server_paint,
                Some("network and browser, clock skew corrected"),
            ),
            make_hop(
                "arrival_paint",
                "Arrival to paint",
                "timeline_paint_seconds{hop=arrival}",
                &arrival_paint,
                Some("browser clock only"),
            ),
        ])
    });

    let transcript_path = speed_snap
        .get("transcript_path")
        .cloned()
        .unwrap_or_else(|| {
            if wake_to_rows.is_empty() && commit_to_paint.is_empty() {
                json!([])
            } else {
                json!([
                    make_hop(
                        "wake_to_rows",
                        "Wake to rows",
                        "transcript_latency_seconds{hop=wake_to_rows}",
                        &wake_to_rows,
                        Some("browser clock"),
                    ),
                    make_hop(
                        "commit_to_paint",
                        "Commit to paint",
                        "transcript_latency_seconds{hop=commit_to_paint}",
                        &commit_to_paint,
                        Some("browser clock"),
                    ),
                ])
            }
        });

    (
        StatusCode::OK,
        Json(json!({
            "window": window,
            "window_seconds": window_seconds,
            "generated_at_ms": now.timestamp_millis(),
            "ledger": ledger,
            "slos": speed_snap.get("slos").cloned().unwrap_or_else(|| json!([])),
            "write_path": speed_snap.get("write_path").cloned().unwrap_or_else(|| json!([machine_ship])),
            "read_path": read_path,
            "transcript_path": transcript_path,
            "route_groups": speed_snap.get("route_groups").cloned().unwrap_or_else(|| json!([])),
            "catalog_rpcs": speed_snap.get("catalog_rpcs").cloned().unwrap_or_else(|| json!({
                "n": 0,
                "total_s": 0.0,
                "seconds_per_min": 0.0,
                "methods": [],
            })),
            "event_loop": speed_snap.get("event_loop").cloned().unwrap_or_else(|| json!({
                "n": 0,
                "p50_ms": Value::Null,
                "p95_ms": Value::Null,
                "p99_ms": Value::Null,
                "stalls": 0,
                "stall_ms": 112,
            })),
            "exemplars": speed_snap.get("exemplars").cloned().unwrap_or_else(|| json!([])),
            "web_vitals": web_vitals,
            "catalog_writer": catalog_writer,
            "canary": {
                "ok": canary.get("ok").and_then(Value::as_bool).unwrap_or(false),
                "required_hops_alive": required_hops_alive,
                "sse_p95_ms": canary.pointer("/metrics/sse_p95_ms").cloned().unwrap_or(Value::Null),
                "sse_sample_count": canary.pointer("/metrics/sse_sample_count").and_then(Value::as_u64).unwrap_or(0),
            },
        })),
    )
        .into_response()
}

/// `GET /api/system/capabilities`
async fn system_capabilities_handler(State(state): State<AppState>) -> Response {
    let embed = state.host.embedder.status_snapshot();
    let embeddings_available =
        embed.ready || embed.configured || state.utility.config.embeddings_configured;
    (
        StatusCode::OK,
        Json(json!({
            "llm_available": state.utility.config.llm_available,
            "embeddings_available": embeddings_available,
            "auth_disabled": state.auth.auth_disabled,
        })),
    )
        .into_response()
}

/// `GET /api/system/info`
async fn system_info_handler(State(state): State<AppState>) -> Response {
    let cfg = &state.utility.config;
    (
        StatusCode::OK,
        Json(json!({
            "app_mode": cfg.app_mode,
            "auth_disabled": state.auth.auth_disabled,
            "google_client_id": cfg.google_client_id,
            "app_public_url": cfg.app_public_url,
            "public_site_url": cfg.public_site_url,
            "public_api_url": cfg.public_api_url,
            "demo_mode": cfg.demo_mode,
        })),
    )
        .into_response()
}

/// `POST /api/system/reset-sessions`
async fn system_reset_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if state
        .utility
        .config
        .environment
        .eq_ignore_ascii_case("production")
    {
        return (
            StatusCode::OK,
            Json(json!({"error": "Reset disabled in production"})),
        )
            .into_response();
    }
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Archive reset is unavailable while storage is isolated",
    )
}

/// `POST /api/system/seed-demo-sessions`
async fn system_seed_demo_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    if state
        .utility
        .config
        .environment
        .eq_ignore_ascii_case("production")
        && !state.utility.config.demo_mode
    {
        return (
            StatusCode::OK,
            Json(json!({"error": "Demo seeding disabled in production"})),
        )
            .into_response();
    }
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "Demo seeding is unavailable while storage is isolated",
    )
}

/// `GET /api/internal/funnel`
async fn internal_funnel_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_internal_token(&headers, &state) {
        return resp;
    }
    if !state.utility.config.funnel_facts_enabled {
        return json_err(
            StatusCode::NOT_FOUND,
            "funnel facts are not enabled on this runtime",
        );
    }

    let owner = match state.catalog.call("auth.owner.get.v2", json!({})).await {
        Ok(v) => v,
        Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
    };
    let catalog_facts = if owner.get("found").and_then(Value::as_bool) == Some(true) {
        let Some(oid) = owner.get("owner_id").and_then(Value::as_i64) else {
            return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable");
        };
        match state
            .catalog
            .call(
                "tenant.funnel.facts.read.v2",
                json!({ "owner_id": oid.to_string() }),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
        }
    } else {
        json!({})
    };

    let usage_enabled = state.utility.config.funnel_usage_enabled;
    let side = {
        let guard = state
            .utility
            .funnel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.snapshot(usage_enabled)
    };

    let devices = catalog_facts
        .get("devices")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut milestones = side
        .get("milestones")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let heartbeat = milestones.remove("heartbeat");

    let mut providers = Map::new();
    if let Some(arr) = catalog_facts.get("providers").and_then(Value::as_array) {
        for row in arr {
            if let Some(p) = row.get("provider").and_then(Value::as_str) {
                providers.insert(
                    p.to_string(),
                    json!({
                        "sessions": row.get("sessions").and_then(Value::as_i64).unwrap_or(0),
                        "first_shipped_at": row.get("first_shipped_at").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
        }
    }

    let mut doc = json!({
        "schema": FUNNEL_SCHEMA,
        "generated_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "machines": {
            "first_connected_at": devices.get("first_created_at").cloned().unwrap_or(Value::Null),
        },
        "providers": Value::Object(providers),
        "milestones": Value::Object(milestones),
        "active_days": side.get("active_days").cloned().unwrap_or_else(|| json!({"web": [], "ios": []})),
    });

    if usage_enabled {
        doc["machines"] = json!({
            "first_token_at": devices.get("first_created_at").cloned().unwrap_or(Value::Null),
            "first_connected_at": heartbeat
                .as_ref()
                .and_then(|h| h.get("first_at"))
                .cloned()
                .unwrap_or(Value::Null),
        });
        doc["daily_usage"] = side
            .get("daily_usage")
            .cloned()
            .unwrap_or_else(|| json!([]));
        doc["console_turns"] = catalog_facts
            .get("console_turns")
            .cloned()
            .unwrap_or_else(|| json!([]));
    }

    (StatusCode::OK, Json(doc)).into_response()
}

#[derive(Debug, Deserialize)]
struct MachineSummaryTokenQuery {
    days: Option<i64>,
}

fn issue_machine_summary_token(
    secret: &str,
    owner_id: i64,
    audience: &str,
    lifetime_seconds: i64,
) -> (String, i64) {
    let key_mac = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let derived = hmac::sign(&key_mac, MACHINE_SUMMARY_KEY_PURPOSE);
    let token_key = hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref());

    let expires_at = Utc::now().timestamp() + lifetime_seconds;
    let payload_json = format!(
        r#"{{"sub":{owner_id},"scp":"{MACHINE_SUMMARY_SCOPE}","aud":{},"exp":{expires_at}}}"#,
        serde_json::to_string(audience).unwrap_or_else(|_| "\"self-host\"".to_string()),
    );
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let mac = hmac::sign(&token_key, payload_b64.as_bytes());
    let mac_b64 = URL_SAFE_NO_PAD.encode(mac.as_ref());
    (
        format!("{MACHINE_SUMMARY_TOKEN_PREFIX}{payload_b64}.{mac_b64}"),
        expires_at,
    )
}

/// `POST /api/internal/machine-summary-token`
async fn internal_machine_summary_token_handler(
    State(state): State<AppState>,
    Query(query): Query<MachineSummaryTokenQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_internal_token(&headers, &state) {
        return resp;
    }
    let days = query.days.unwrap_or(180);
    if !(1..=365).contains(&days) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "days must be between 1 and 365",
        );
    }
    let owner = match state.catalog.call("auth.owner.get.v2", json!({})).await {
        Ok(v) => v,
        Err(_) => return json_err(StatusCode::SERVICE_UNAVAILABLE, "catalog unavailable"),
    };
    if owner.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "no owner");
    }
    let Some(owner_id) = owner.get("owner_id").and_then(Value::as_i64) else {
        return json_err(StatusCode::NOT_FOUND, "no owner");
    };
    let Some(secret) = state.internal_api_secret.as_deref() else {
        return json_err(StatusCode::UNAUTHORIZED, "internal authentication required");
    };
    let audience = if state.auth.control_plane_auth {
        match state.utility.config.instance_id.as_deref() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INSTANCE_ID is required in hosted mode",
                );
            }
        }
    } else {
        state
            .utility
            .config
            .instance_id
            .clone()
            .unwrap_or_else(|| "self-host".to_string())
    };
    let (token, expires_at) =
        issue_machine_summary_token(secret, owner_id, &audience, days * 86_400);
    (
        StatusCode::OK,
        Json(json!({
            "token": token,
            "scope": MACHINE_SUMMARY_SCOPE,
            "expires_at": expires_at,
        })),
    )
        .into_response()
}

pub(crate) fn metrics_access_allowed(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
) -> bool {
    if !state.public_origin_configured && is_direct_loopback_request(headers, peer) {
        return true;
    }
    if let Some(expected_tok) = state.utility.config.metrics_token.as_deref() {
        let x_metrics = headers
            .get("x-metrics-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| {
                let (scheme, rest) = raw.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
            })
            .filter(|s| !s.is_empty());
        let presented = x_metrics.or(bearer);
        if ct_eq_secret(presented, Some(expected_tok)) {
            return true;
        }
    }
    let internal = headers
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok());
    ct_eq_secret(internal, state.internal_api_secret.as_deref())
}

fn prom_escape_label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// `GET /metrics`
async fn prometheus_metrics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if !metrics_access_allowed(&headers, peer_from_extensions(&ext), &state) {
        // Deny with 404 to hide existence, matching server/zerg/routers/metrics.py.
        return StatusCode::NOT_FOUND.into_response();
    }

    let now_ts = Utc::now().timestamp() as f64;
    let build = &state.host.build_info;
    let embed = state.host.embedder.status_snapshot();
    let storage_tel = state.projectors.storage_telemetry_snapshot();
    let io_ledger = state.projectors.io_ledger_snapshot();

    let mut out = String::with_capacity(2048);

    out.push_str(
        "# HELP build_identity_info Build identity metadata for this Longhouse runtime.\n",
    );
    out.push_str("# TYPE build_identity_info gauge\n");
    out.push_str(&format!(
        "build_identity_info{{version=\"{}\",commit=\"{}\",channel=\"{}\",dirty=\"{}\"}} 1\n",
        prom_escape_label(&build.version),
        prom_escape_label(&build.commit),
        prom_escape_label(&build.channel),
        if build.dirty { "true" } else { "false" },
    ));

    out.push_str("# HELP telemetry_health Component health flag (1 = ok, 0 = degraded).\n");
    out.push_str("# TYPE telemetry_health gauge\n");
    out.push_str("telemetry_health{component=\"metrics_export\"} 1\n");
    out.push_str("telemetry_health{component=\"build_identity\"} 1\n");

    out.push_str(
        "# HELP telemetry_last_success_timestamp_seconds Last successful telemetry refresh unix timestamp.\n",
    );
    out.push_str("# TYPE telemetry_last_success_timestamp_seconds gauge\n");
    out.push_str(&format!(
        "telemetry_last_success_timestamp_seconds{{component=\"metrics_export\"}} {now_ts:.0}\n"
    ));
    out.push_str(&format!(
        "telemetry_last_success_timestamp_seconds{{component=\"build_identity\"}} {now_ts:.0}\n"
    ));

    out.push_str("# HELP longhouse_runtime_requests_total Total HTTP requests handled.\n");
    out.push_str("# TYPE longhouse_runtime_requests_total counter\n");
    out.push_str(&format!(
        "longhouse_runtime_requests_total{{lane=\"rust\"}} {}\n",
        state.metrics.rust_requests_total.load(Ordering::Relaxed)
    ));
    out.push_str(&format!(
        "longhouse_runtime_requests_total{{lane=\"proxy\"}} {}\n",
        state.metrics.proxied_requests_total.load(Ordering::Relaxed)
    ));

    let tl_calls = state.metrics.rust_timeline_calls.load(Ordering::Relaxed);
    let tl_us = state.metrics.rust_timeline_total_us.load(Ordering::Relaxed);
    out.push_str("# HELP longhouse_timeline_calls_total Native Rust timeline page reads.\n");
    out.push_str("# TYPE longhouse_timeline_calls_total counter\n");
    out.push_str(&format!("longhouse_timeline_calls_total {tl_calls}\n"));
    out.push_str("# HELP longhouse_timeline_duration_seconds_sum Total seconds spent in native timeline reads.\n");
    out.push_str("# TYPE longhouse_timeline_duration_seconds_sum counter\n");
    out.push_str(&format!(
        "longhouse_timeline_duration_seconds_sum {:.6}\n",
        (tl_us as f64) / 1_000_000.0
    ));

    out.push_str(
        "# HELP longhouse_embedder_ready Local embedder readiness (1 = ready, 0 = not ready).\n",
    );
    out.push_str("# TYPE longhouse_embedder_ready gauge\n");
    out.push_str(&format!(
        "longhouse_embedder_ready{{mode=\"{}\",model=\"{}\"}} {}\n",
        prom_escape_label(&format!("{}", embed.mode)),
        prom_escape_label(&format!("{}", embed.model)),
        if embed.ready { 1 } else { 0 }
    ));

    out.push_str(
        "# HELP longhouse_storage_telemetry_available Storage telemetry snapshot availability.\n",
    );
    out.push_str("# TYPE longhouse_storage_telemetry_available gauge\n");
    out.push_str(&format!(
        "longhouse_storage_telemetry_available {}\n",
        if storage_tel.is_some() { 1 } else { 0 }
    ));
    if let Some(ref st) = storage_tel {
        if let Some(total_bytes) = st.get("total_bytes").and_then(Value::as_u64) {
            out.push_str(
                "# HELP longhouse_storage_bytes_total Total bytes tracked by storage telemetry.\n",
            );
            out.push_str("# TYPE longhouse_storage_bytes_total gauge\n");
            out.push_str(&format!("longhouse_storage_bytes_total {total_bytes}\n"));
        }
    }

    let io_entries = io_ledger
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| {
            io_ledger
                .get("total")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
        })
        .unwrap_or(0);
    out.push_str("# HELP longhouse_io_ledger_entries Recorded IO ledger entries.\n");
    out.push_str("# TYPE longhouse_io_ledger_entries gauge\n");
    out.push_str(&format!("longhouse_io_ledger_entries {io_entries}\n"));

    {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.render_beacons_total.is_empty() {
            out.push_str("# HELP event_render_beacons_total Client render beacons received.\n");
            out.push_str("# TYPE event_render_beacons_total counter\n");
            for ((surface, outcome), count) in &guard.render_beacons_total {
                out.push_str(&format!(
                    "event_render_beacons_total{{surface=\"{}\",outcome=\"{}\"}} {count}\n",
                    prom_escape_label(surface),
                    prom_escape_label(outcome)
                ));
            }
        }
        if !guard.canary_observations_total.is_empty() {
            out.push_str("# HELP canary_observations_total Canary observations recorded.\n");
            out.push_str("# TYPE canary_observations_total counter\n");
            for ((hop, outcome), count) in &guard.canary_observations_total {
                out.push_str(&format!(
                    "canary_observations_total{{hop=\"{}\",outcome=\"{}\"}} {count}\n",
                    prom_escape_label(hop),
                    prom_escape_label(outcome)
                ));
            }
        }
        if !guard.canary_seq_last_seen.is_empty() {
            out.push_str("# HELP canary_seq_last_seen Last canary sequence observed per hop.\n");
            out.push_str("# TYPE canary_seq_last_seen gauge\n");
            for (hop, seq) in &guard.canary_seq_last_seen {
                out.push_str(&format!(
                    "canary_seq_last_seen{{hop=\"{}\"}} {seq}\n",
                    prom_escape_label(hop)
                ));
            }
        }
        if !guard.web_vitals_counts.is_empty() {
            out.push_str("# HELP web_vitals_samples_total Web vitals beacons received.\n");
            out.push_str("# TYPE web_vitals_samples_total counter\n");
            for ((name, page), count) in &guard.web_vitals_counts {
                out.push_str(&format!(
                    "web_vitals_samples_total{{name=\"{}\",page=\"{}\"}} {count}\n",
                    prom_escape_label(name),
                    prom_escape_label(page)
                ));
            }
        }
    }

    let mut resp = Response::new(Body::from(out));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    resp
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use crate::auth::AuthConfig;
    use crate::context::{CatalogConfig, HostContext, SearchConfig, TenantConfig, TenantContext};

    fn test_secret(parts: &[&str]) -> String {
        parts.join("-")
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-utility-{prefix}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct TestTenant {
        _ctx: TenantContext,
        state: AppState,
        router: Router,
        jwt_secret: String,
        root: PathBuf,
    }

    impl Drop for TestTenant {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sign_session_jwt(secret: &str, owner_id: i64, auth_time: Option<i64>) -> String {
        let now = Utc::now().timestamp();
        let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let mut payload = json!({
            "sub": owner_id.to_string(),
            "typ": "session",
            "exp": now + 600,
        });
        if let Some(at) = auth_time {
            payload["auth_time"] = json!(at);
        }
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let signing_input = format!("{header_b64}.{payload_b64}");
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let tag = hmac::sign(&key, signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
        format!("{signing_input}.{sig_b64}")
    }

    fn open_test_tenant(
        name: &str,
        auth_disabled: bool,
        mut utility_cfg: UtilityConfig,
        internal_secret: Option<String>,
        enable_e2e_reset: bool,
    ) -> TestTenant {
        let root = make_temp_dir(name);
        let db_path = root.join("live.db");
        let search_db_path = root.join("search.db");
        let objects_root = root.join("objects-v2");
        let data_dir = root.join("data");
        fs::create_dir_all(&objects_root).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let host = Arc::new(HostContext::from_env().unwrap());
        let jwt_secret = test_secret(&["jwt", name, "0123456789abcdef"]);
        let mut tenant_cfg = TenantConfig::from_cli_and_env(
            Some(db_path),
            None,
            None,
            Some(search_db_path),
            None,
            Some(objects_root),
            None,
            Some(format!("boot-{name}")),
            AuthConfig {
                auth_disabled,
                jwt_secret: Some(jwt_secret.clone()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
        )
        .unwrap();
        tenant_cfg.tenant_id = name.to_string();
        tenant_cfg.data_dir = data_dir;
        tenant_cfg.internal_api_secret = internal_secret;
        tenant_cfg.public_origin_configured = false;
        if let CatalogConfig::InProcess {
            ref mut e2e_reset_enabled,
            ..
        } = tenant_cfg.catalog
        {
            *e2e_reset_enabled = enable_e2e_reset;
        }
        if let SearchConfig::InProcess {
            ref mut e2e_reset_enabled,
            ..
        } = tenant_cfg.search
        {
            *e2e_reset_enabled = enable_e2e_reset;
        }
        utility_cfg.e2e_reset_enabled = enable_e2e_reset;

        let ctx = TenantContext::open(host, tenant_cfg).unwrap();
        let mut state = ctx.app_state();
        state.utility = Arc::new(UtilityRuntimeState::new(utility_cfg));
        let router = router().with_state(state.clone());
        TestTenant {
            _ctx: ctx,
            state,
            router,
            jwt_secret,
            root,
        }
    }

    async fn send_req(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    async fn seed_owner(state: &AppState, email: &str, role: &str) -> i64 {
        let res = state
            .catalog
            .call(
                "auth.user.resolve_local.v2",
                json!({
                    "email": email,
                    "provider": "local",
                    "provider_user_id": "local-user-1",
                    "role": role,
                    "adopt_existing": true,
                    "require_email_match": false,
                    "promote_role": true,
                    "max_users": Value::Null,
                }),
            )
            .await
            .unwrap();
        res["user"]["id"].as_i64().unwrap()
    }

    /// Minimal pure-Rust PKZIP reader for test verification of StoredZipWriter output.
    fn parse_stored_zip(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
        assert!(zip.len() >= 22, "zip too short");
        let eocd_pos = zip.len() - 22;
        assert_eq!(&zip[eocd_pos..eocd_pos + 4], &0x0605_4b50u32.to_le_bytes());
        let entry_count = u16::from_le_bytes([zip[eocd_pos + 10], zip[eocd_pos + 11]]) as usize;
        let cd_offset = u32::from_le_bytes([
            zip[eocd_pos + 16],
            zip[eocd_pos + 17],
            zip[eocd_pos + 18],
            zip[eocd_pos + 19],
        ]) as usize;

        let mut files = BTreeMap::new();
        let mut pos = cd_offset;
        for _ in 0..entry_count {
            assert_eq!(&zip[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
            let crc =
                u32::from_le_bytes([zip[pos + 16], zip[pos + 17], zip[pos + 18], zip[pos + 19]]);
            let size =
                u32::from_le_bytes([zip[pos + 24], zip[pos + 25], zip[pos + 26], zip[pos + 27]])
                    as usize;
            let name_len = u16::from_le_bytes([zip[pos + 28], zip[pos + 29]]) as usize;
            let local_off =
                u32::from_le_bytes([zip[pos + 42], zip[pos + 43], zip[pos + 44], zip[pos + 45]])
                    as usize;
            let name = String::from_utf8(zip[pos + 46..pos + 46 + name_len].to_vec()).unwrap();
            pos += 46 + name_len;

            // Verify local file header matches central directory
            assert_eq!(
                &zip[local_off..local_off + 4],
                &0x0403_4b50u32.to_le_bytes()
            );
            let local_name_len =
                u16::from_le_bytes([zip[local_off + 26], zip[local_off + 27]]) as usize;
            let data_start = local_off + 30 + local_name_len;
            let data = zip[data_start..data_start + size].to_vec();
            assert_eq!(crc32_ieee(&data), crc, "CRC32 mismatch for {name}");
            files.insert(name, data);
        }
        files
    }

    #[test]
    fn stored_zip_writer_produces_valid_pkzip_with_exact_crc32_and_contents() {
        // IEEE CRC-32 standard check vector: "123456789" -> 0xCBF43926
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);

        let mut writer = StoredZipWriter::new(Utc::now());
        writer.add_file("README.txt", b"hello longhouse\n").unwrap();
        writer
            .add_file("sessions/abc/manifest.json", br#"{"ok":true}"#)
            .unwrap();
        let archive = writer.finish().unwrap();

        let entries = parse_stored_zip(&archive);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["README.txt"], b"hello longhouse\n");
        assert_eq!(entries["sessions/abc/manifest.json"], br#"{"ok":true}"#);
    }

    #[tokio::test]
    async fn gdpr_export_lifecycle_download_delete_and_session_deletion_contract() {
        let tenant = open_test_tenant("gdpr", true, UtilityConfig::default(), None, false);
        let _owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

        // 1. Start export -> 202 Accepted
        let (st, _, body) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/user-data/exports")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let created: Value = serde_json::from_slice(&body).unwrap();
        let export_id = created["export_id"].as_str().unwrap().to_string();

        // 2. Poll until ready
        let mut ready = false;
        for _ in 0..50 {
            let (st_g, _, b_g) = send_req(
                &tenant.router,
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/user-data/exports/{export_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_g, StatusCode::OK);
            let v: Value = serde_json::from_slice(&b_g).unwrap();
            if v["state"] == "ready" {
                assert!(v["download_url"].as_str().unwrap().ends_with("/download"));
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "export job did not finish in time");

        // 3. Download ZIP and verify PKZIP integrity
        let (st_dl, hdrs_dl, zip_bytes) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/user-data/exports/{export_id}/download"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_dl, StatusCode::OK);
        assert_eq!(
            hdrs_dl.get(header::CONTENT_TYPE).unwrap(),
            "application/zip"
        );
        let parsed = parse_stored_zip(&zip_bytes);
        assert!(parsed.contains_key("README.txt"));
        assert!(parsed.contains_key("manifest.json"));

        // 4. List exports
        let (st_ls, _, b_ls) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/user-data/exports")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_ls, StatusCode::OK);
        let list: Value = serde_json::from_slice(&b_ls).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        // 5. Delete export -> 204
        let (st_del, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/user-data/exports/{export_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_del, StatusCode::NO_CONTENT);

        // 6. Session deletion of nonexistent session -> 404 (no oracle)
        let missing_sid = Uuid::new_v4().hyphenated().to_string();
        let (st_miss, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/user-data/sessions/{missing_sid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_miss, StatusCode::NOT_FOUND);

        // 7. Seed a session and verify deletion contract (`complete`, `partial`, `tiers`)
        let sid = Uuid::new_v4().hyphenated().to_string();
        let now_str = Utc::now().to_rfc3339();
        let _ = tenant
            .state
            .catalog
            .call(
                "session.launch.local.create.v2",
                json!({
                    "launch": {
                        "owner_id": 1,
                        "git_repo": Value::Null,
                        "git_branch": Value::Null,
                        "started_at": now_str,
                        "expires_at": (Utc::now() + ChronoDuration::minutes(5)).to_rfc3339(),
                        "plan": {
                            "session_id": sid,
                            "provider": "codex",
                            "provider_session_id": Uuid::new_v4().hyphenated().to_string(),
                            "device_id": "dev-gdpr",
                            "cwd": "/tmp",
                            "project": "gdpr",
                            "display_name": "GDPR test",
                            "managed_session_name": "gdpr-1",
                            "permission_mode": "bypass",
                            "launch_actor": "human_shell",
                            "launch_surface": "terminal",
                            "environment": "dev",
                            "origin_kind": "helm",
                            "hidden_from_default_timeline": 0,
                            "managed_transport": "codex_app_server",
                            "attach_command": "",
                            "provider_config": {},
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let (st_ds, _, b_ds) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/user-data/sessions/{sid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_ds, StatusCode::OK);
        let del_resp: Value = serde_json::from_slice(&b_ds).unwrap();
        assert_eq!(del_resp["session_id"], sid);
        assert!(del_resp["complete"].is_boolean());
        assert!(del_resp["partial"].is_array());
        assert_eq!(del_resp["tiers"].as_array().unwrap().len(), 7);
        assert_eq!(del_resp["tiers"][6]["name"], "backups");
        assert_eq!(del_resp["tiers"][6]["state"], "ages_out");
    }

    #[tokio::test]
    async fn bug_reports_create_manifest_file_fetch_and_path_traversal_refusal() {
        let tenant = open_test_tenant("reports", true, UtilityConfig::default(), None, false);
        let _owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

        let boundary = "----LonghouseReportTestBoundary";
        let mut mp = Vec::new();
        mp.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nPhone button broke\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"context_json\"\r\n\r\n{{\"screen\":\"timeline\"}}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"shot.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        mp.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3]);
        mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let (st, _, body) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/reports")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(mp))
                .unwrap(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "body={}",
            String::from_utf8_lossy(&body)
        );
        let created: Value = serde_json::from_slice(&body).unwrap();
        let report_id = created["report_id"].as_str().unwrap().to_string();
        assert_eq!(created["files"].as_array().unwrap().len(), 3);

        // Fetch manifest
        let (st_m, _, b_m) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/agents/reports/{report_id}/manifest"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_m, StatusCode::OK);
        let manifest: Value = serde_json::from_slice(&b_m).unwrap();
        assert_eq!(manifest["report_id"], report_id);

        // Fetch valid image file
        let (st_f, hdrs_f, b_f) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/agents/reports/{report_id}/files/image-0.png"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_f, StatusCode::OK);
        assert_eq!(hdrs_f.get(header::CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(&b_f[..4], &[0x89, b'P', b'N', b'G']);

        // Refuse path traversal (`..` / encoded slash)
        for bad in ["..%2Fmanifest.json", "..", ".hidden", "sub%2Ffile.png"] {
            let (st_bad, _, _) = send_req(
                &tenant.router,
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/agents/reports/{report_id}/files/{bad}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_bad, StatusCode::NOT_FOUND, "bad path {bad} must 404");
        }
    }

    #[tokio::test]
    async fn telemetry_ingestion_ring_buffers_canary_selfcheck_and_latency_summary() {
        let canary_tok = test_secret(&["canary", "tok", "98765"]);
        let mut cfg = UtilityConfig::default();
        cfg.canary_token = Some(canary_tok.clone());
        cfg.funnel_facts_enabled = true;
        cfg.funnel_usage_enabled = true;

        let tenant = open_test_tenant("telemetry", false, cfg, None, false);
        let owner_id = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;
        let admin_jwt =
            sign_session_jwt(&tenant.jwt_secret, owner_id, Some(Utc::now().timestamp()));

        let now_ms = Utc::now().timestamp_millis();
        // 1. Client render beacon (public, no auth)
        let (st_r, _, b_r) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/client-render")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "event_id": "evt-1",
                        "surface": "web",
                        "managed": true,
                        "emitted_at_ms": now_ms - 120,
                        "rendered_at_ms": now_ms,
                        "clock_skew_ms": 0,
                        "server_fanout_at_ms": now_ms - 80,
                        "client_received_at_ms": now_ms - 20
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_r, StatusCode::OK);
        let r_json: Value = serde_json::from_slice(&b_r).unwrap();
        assert_eq!(r_json["accepted"], 1);

        // 2. Latency summary (admin)
        let (st_ls, _, b_ls) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/telemetry/latency-summary?window_s=900")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_ls, StatusCode::OK);
        let ls: Value = serde_json::from_slice(&b_ls).unwrap();
        assert_eq!(ls["groups"][0]["count"], 1);
        assert_eq!(ls["groups"][0]["p50_ms"], 120.0);

        // 2b. Timeline paint, transcript latency (with X-Longhouse-Server-Ms), and client diagnostics
        let (st_tp, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/timeline-paint")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "surface": "web",
                        "clock_skew_ms": 0,
                        "samples": [{"view": "timeline", "arrival_to_paint_ms": 14.5}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_tp, StatusCode::OK);

        let (st_tl, hdrs_tl, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/transcript-latency")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "surface": "web",
                        "samples": [{
                            "trace": {"p": 1.0},
                            "wake_to_rows_ms": 12.0,
                            "commit_to_paint_ms": 4.0,
                            "via": "wake"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_tl, StatusCode::OK);
        assert!(hdrs_tl.contains_key("x-longhouse-server-ms"));

        let (st_cd, _, b_cd) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/client-diagnostics")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "surface": "ios",
                        "entries": [{"at_ms": now_ms, "stage": "connect", "detail": "ok"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_cd, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&b_cd).unwrap()["accepted"],
            1
        );

        // 3. Web vitals
        let (st_wv, _, b_wv) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/web-vitals")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "page": "/timeline/abc",
                        "vitals": [{"name": "LCP", "value": 850.0}, {"name": "CLS", "value": 0.02}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_wv, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&b_wv).unwrap()["accepted"],
            2
        );

        // 4. Usage beacon (browser authenticated)
        let (st_u, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/usage")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::from("\"timeline_visible\""))
                .unwrap(),
        )
        .await;
        assert_eq!(st_u, StatusCode::NO_CONTENT);

        // 5. Canary observation (missing token -> 401; valid token -> 200)
        let (st_c_unauth, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/canary-observation")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"canary_seq": 10, "hop": "ingest", "surface": "producer", "latency_ms": 40})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_c_unauth, StatusCode::UNAUTHORIZED);

        for (hop, surface, lat) in [("ingest", "producer", 40), ("sse", "observer", 85)] {
            let (st_c, _, _) = send_req(
                &tenant.router,
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/telemetry/canary-observation")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-canary-token", &canary_tok)
                    .body(Body::from(
                        json!({"canary_seq": 10, "hop": hop, "surface": surface, "latency_ms": lat})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await;
            assert_eq!(st_c, StatusCode::OK);
        }

        // 5b. Canary session lookup
        let (st_cs, _, b_cs) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/telemetry/canary-session")
                .header("x-canary-token", &canary_tok)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_cs, StatusCode::OK);
        assert!(serde_json::from_slice::<Value>(&b_cs)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("session_id"));

        // 6. Selfcheck
        let (st_sc, _, b_sc) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/telemetry/selfcheck")
                .header("x-canary-token", &canary_tok)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_sc, StatusCode::OK);
        let sc: Value = serde_json::from_slice(&b_sc).unwrap();
        assert_eq!(sc["ok"], true);
        assert_eq!(sc["seq"]["gap"], 0);
        assert_eq!(sc["metrics"]["sse_p95_ms"], 85.0);
    }

    #[tokio::test]
    async fn admin_reset_is_gated_and_super_admin_status_checks_allowlist() {
        let mut cfg = UtilityConfig::default();
        cfg.admin_emails = vec!["boss@test.local".to_string()];

        // e2e_reset_enabled = false -> must refuse reset with 403
        let tenant_prod = open_test_tenant("admin-prod", false, cfg.clone(), None, false);
        let admin_id = seed_owner(&tenant_prod.state, "boss@test.local", "ADMIN").await;
        let admin_jwt = sign_session_jwt(
            &tenant_prod.jwt_secret,
            admin_id,
            Some(Utc::now().timestamp()),
        );

        // Unauthenticated -> 401
        let (st_unauth, _, _) = send_req(
            &tenant_prod.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/admin/reset-database")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

        let (st_sa, _, b_sa) = send_req(
            &tenant_prod.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/admin/super-admin-status")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_sa, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&b_sa).unwrap()["is_super_admin"],
            true
        );

        let (st_refused, _, _) = send_req(
            &tenant_prod.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/admin/reset-database")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_refused, StatusCode::FORBIDDEN);

        // e2e_reset_enabled = true -> allowed
        let tenant_e2e = open_test_tenant("admin-e2e", false, cfg, None, true);
        let e2e_admin_id = seed_owner(&tenant_e2e.state, "boss@test.local", "ADMIN").await;
        let e2e_jwt = sign_session_jwt(
            &tenant_e2e.jwt_secret,
            e2e_admin_id,
            Some(Utc::now().timestamp()),
        );

        // Configure test session runtime in test:e2e
        let test_sid = Uuid::new_v4().hyphenated().to_string();
        let (st_rt, _, b_rt) = send_req(
            &tenant_e2e.router,
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/admin/test/sessions/{test_sid}/runtime"))
                .header(header::AUTHORIZATION, format!("Bearer {e2e_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"provider": "codex", "project": "e2e"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(
            st_rt,
            StatusCode::OK,
            "body={}",
            String::from_utf8_lossy(&b_rt)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&b_rt).unwrap()["execution_home"],
            "managed_local"
        );

        let (st_ok, _, b_ok) = send_req(
            &tenant_e2e.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/admin/reset-database")
                .header(header::AUTHORIZATION, format!("Bearer {e2e_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            st_ok,
            StatusCode::OK,
            "body={}",
            String::from_utf8_lossy(&b_ok)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&b_ok).unwrap()["operation"],
            "clear_data"
        );
    }

    #[tokio::test]
    async fn internal_endpoints_require_secret_and_mint_valid_zms_token() {
        let secret = test_secret(&["internal", "api", "secret", "42"]);
        let mut cfg = UtilityConfig::default();
        cfg.funnel_facts_enabled = true;
        cfg.instance_id = Some("tenant-x".to_string());
        let tenant = open_test_tenant("internal", true, cfg, Some(secret.clone()), false);
        let _ = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

        // Missing header -> 401
        let (st_no, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/internal/funnel")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_no, StatusCode::UNAUTHORIZED);

        // Valid secret -> funnel document
        let (st_f, _, b_f) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/internal/funnel")
                .header("x-internal-token", &secret)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_f, StatusCode::OK);
        let funnel: Value = serde_json::from_slice(&b_f).unwrap();
        assert_eq!(funnel["schema"], FUNNEL_SCHEMA);

        // Mint machine summary token -> zms_...
        let (st_t, _, b_t) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/internal/machine-summary-token?days=30")
                .header("x-internal-token", &secret)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_t, StatusCode::OK);
        let minted: Value = serde_json::from_slice(&b_t).unwrap();
        assert!(minted["token"].as_str().unwrap().starts_with("zms_"));
        assert_eq!(minted["scope"], MACHINE_SUMMARY_SCOPE);
    }

    #[tokio::test]
    async fn metrics_endpoint_enforces_access_gate_and_returns_prometheus_text() {
        let metrics_tok = test_secret(&["metrics", "scrape", "tok"]);
        let mut cfg = UtilityConfig::default();
        cfg.metrics_token = Some(metrics_tok.clone());
        let tenant = open_test_tenant("metrics", true, cfg, None, false);

        // No peer info & no token -> 404 (hide existence)
        let (st_deny, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_deny, StatusCode::NOT_FOUND);

        // Direct loopback without forwarding headers -> 200
        let mut loop_req = Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .header(header::HOST, "127.0.0.1:8088")
            .body(Body::empty())
            .unwrap();
        loop_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
        let (st_loop, hdrs, body) = send_req(&tenant.router, loop_req).await;
        assert_eq!(st_loop, StatusCode::OK);
        assert!(hdrs
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/plain"));
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("build_identity_info{"));
        assert!(text.contains("telemetry_health{component=\"metrics_export\"} 1"));
        assert!(text.contains("longhouse_runtime_requests_total{lane=\"rust\"}"));

        // Bearer metrics token works even without loopback peer
        let (st_tok, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/metrics")
                .header(header::AUTHORIZATION, format!("Bearer {metrics_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_tok, StatusCode::OK);
    }

    #[tokio::test]
    async fn models_system_providers_and_speed_endpoints_match_contracts() {
        let mut cfg = UtilityConfig::default();
        cfg.app_mode = "dev".to_string();
        cfg.llm_available = true;
        let tenant = open_test_tenant("misc", true, cfg, None, false);
        let _ = seed_owner(&tenant.state, "owner@test.local", "ADMIN").await;

        // GET /api/models/
        let (st_m, _, b_m) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/models/")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_m, StatusCode::OK);
        let models: Value = serde_json::from_slice(&b_m).unwrap();
        assert!(!models.as_array().unwrap().is_empty());

        // GET /api/system/info
        let (st_i, _, b_i) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/system/info")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_i, StatusCode::OK);
        let info: Value = serde_json::from_slice(&b_i).unwrap();
        assert_eq!(info["app_mode"], "dev");
        assert_eq!(info["auth_disabled"], true);

        // GET /api/system/capabilities
        let (st_c, _, b_c) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/system/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK);
        let caps: Value = serde_json::from_slice(&b_c).unwrap();
        assert_eq!(caps["llm_available"], true);
        assert!(caps["embeddings_available"].is_boolean());

        // GET /api/agents/providers/action-coverage
        let (st_p, _, b_p) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/agents/providers/action-coverage?provider=codex")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_p, StatusCode::OK);
        let cov: Value = serde_json::from_slice(&b_p).unwrap();
        assert_eq!(cov["schema_version"], 1);
        assert_eq!(
            cov["providers"]["codex"]["actions"]["structured_question"]["state"],
            "supported"
        );
        assert_eq!(
            cov["providers"]["codex"]["actions"]["background_task_status"]["state"],
            "absent"
        );

        // GET /api/speed
        let (st_sp, _, b_sp) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/speed?window=1h")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_sp, StatusCode::OK);
        let speed: Value = serde_json::from_slice(&b_sp).unwrap();
        assert_eq!(speed["window"], "1h");
        assert_eq!(speed["window_seconds"], 3600);
        assert!(speed["web_vitals"].is_array());
        assert!(speed["catalog_writer"].is_object());
    }

    #[tokio::test]
    async fn two_tenant_isolation_telemetry_ops_and_exports_never_leak() {
        let tenant_a = open_test_tenant("iso-a", false, UtilityConfig::default(), None, false);
        let tenant_b = open_test_tenant("iso-b", false, UtilityConfig::default(), None, false);
        let id_a = seed_owner(&tenant_a.state, "a@test.local", "ADMIN").await;
        let id_b = seed_owner(&tenant_b.state, "b@test.local", "ADMIN").await;
        let now = Utc::now().timestamp();
        let jwt_a = sign_session_jwt(&tenant_a.jwt_secret, id_a, Some(now));
        let jwt_b = sign_session_jwt(&tenant_b.jwt_secret, id_b, Some(now));

        // Post frontend error beacon + render beacon + export ONLY into tenant A
        let _ = send_req(
            &tenant_a.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/ops/beacon")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"msg": "tenant-a-only-error"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        let now_ms = Utc::now().timestamp_millis();
        let _ = send_req(
            &tenant_a.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/telemetry/client-render")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "event_id": "only-in-a",
                        "surface": "web",
                        "managed": false,
                        "emitted_at_ms": now_ms - 50,
                        "rendered_at_ms": now_ms,
                        "server_fanout_at_ms": now_ms - 40,
                        "client_received_at_ms": now_ms - 10
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        let (st_exp_a, _, _) = send_req(
            &tenant_a.router,
            Request::builder()
                .method(Method::POST)
                .uri("/api/user-data/exports")
                .header(header::AUTHORIZATION, format!("Bearer {jwt_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exp_a, StatusCode::ACCEPTED);

        // Tenant A sees its error, render beacon, and export
        let (st_ea, _, err_a) = send_req(
            &tenant_a.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/ops/errors")
                .header(header::AUTHORIZATION, format!("Bearer {jwt_a}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_ea, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&err_a)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Tenant B sees ZERO errors, ZERO render beacons, ZERO exports
        let (st_eb, _, err_b) = send_req(
            &tenant_b.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/ops/errors")
                .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_eb, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&err_b)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let (st_rb, _, ren_b) = send_req(
            &tenant_b.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/telemetry/client-render/recent")
                .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_rb, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&ren_b).unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let (st_exb, _, exp_b) = send_req(
            &tenant_b.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/user-data/exports")
                .header(header::AUTHORIZATION, format!("Bearer {jwt_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exb, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&exp_b)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn observability_account_delete_guards_and_system_admin_routes_work() {
        let tenant = open_test_tenant("obs-sys", false, UtilityConfig::default(), None, false);
        let admin_id = seed_owner(&tenant.state, "admin@test.local", "ADMIN").await;
        let now = Utc::now().timestamp();
        let fresh_jwt = sign_session_jwt(&tenant.jwt_secret, admin_id, Some(now));
        let stale_jwt = sign_session_jwt(&tenant.jwt_secret, admin_id, Some(now - 3600));

        // 1. Account deletion requires recent login & exact email confirmation
        let (st_stale, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/user-data/account")
                .header(header::AUTHORIZATION, format!("Bearer {stale_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"confirm": true, "confirmation": "admin@test.local"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_stale, StatusCode::FORBIDDEN);

        let (st_wrong_email, _, _) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/user-data/account")
                .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"confirm": true, "confirmation": "wrong@test.local"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_wrong_email, StatusCode::BAD_REQUEST);

        let (st_acct, _, b_acct) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/user-data/account")
                .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"confirm": true, "confirmation": "admin@test.local"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(st_acct, StatusCode::OK);
        let acct: Value = serde_json::from_slice(&b_acct).unwrap();
        assert_eq!(acct["owner_id"], admin_id);
        assert_eq!(acct["workspace_removal"], "not_applicable");

        // 2. Observability machines health
        let (st_mh, _, b_mh) = send_req(
            &tenant.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/observability/machines/health")
                .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_mh, StatusCode::OK);
        let mh: Value = serde_json::from_slice(&b_mh).unwrap();
        assert!(mh["machines"].is_array());
        assert_eq!(mh["total"], 0);

        // 3. System reset-sessions & seed-demo-sessions require admin and return 503 outside prod
        for path in [
            "/api/system/reset-sessions",
            "/api/system/seed-demo-sessions",
        ] {
            let (st_noauth, _, _) = send_req(
                &tenant.router,
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_noauth, StatusCode::UNAUTHORIZED);

            let (st_admin, _, _) = send_req(
                &tenant.router,
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {fresh_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_admin, StatusCode::SERVICE_UNAVAILABLE);
        }

        // 4. Agent observability checks/session_titles and sessions/{id}/pushes
        let tenant_dev = open_test_tenant("obs-agent", true, UtilityConfig::default(), None, false);
        let (st_t, _, b_t) = send_req(
            &tenant_dev.router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/agents/observability/checks/session_titles?window=15m")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_t, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&b_t).unwrap()["check"],
            "session_titles"
        );

        let sid = Uuid::new_v4().hyphenated().to_string();
        let (st_p, _, b_p) = send_req(
            &tenant_dev.router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/agents/observability/sessions/{sid}/pushes"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_p, StatusCode::OK);
        let pushes: Value = serde_json::from_slice(&b_p).unwrap();
        assert_eq!(pushes["session_id"], sid);
        assert!(pushes["pushes"].is_array());
    }
}
