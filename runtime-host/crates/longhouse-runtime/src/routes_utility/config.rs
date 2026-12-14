//! Typed startup configuration (`UtilityConfig`) and per-tenant runtime state
//! (`UtilityRuntimeState`, ring buffers, rate limiters, export manager state).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::env_config::{env_is_falsey, env_is_truthy, env_nonempty, env_trimmed};

use super::percentile_ms;

// ---------------------------------------------------------------------------
// Bounds & Constants
// ---------------------------------------------------------------------------

pub(super) const MAX_RENDER_SAMPLES: usize = 2_000;
pub(super) const MAX_RECENT_RENDER_BEACONS: usize = 500;
pub(super) const MAX_CLIENT_DIAGNOSTICS: usize = 500;
pub(super) const MAX_TIMELINE_PAINT_SAMPLES: usize = 1_000;
pub(super) const MAX_TRANSCRIPT_LATENCY_SAMPLES: usize = 500;
pub(super) const MAX_CANARY_SAMPLES: usize = 1_024;
pub(super) const MAX_WEB_VITAL_SAMPLES_PER_METRIC: usize = 512;
pub(super) const MAX_FRONTEND_ERRORS: usize = 500;
pub(super) const MAX_EXPORT_RECORDS: usize = 256;
pub(super) const MAX_BEACON_BUCKETS: usize = 10_000;
pub(super) const MAX_OPS_RATE_BUCKETS: usize = 4_096;
pub(super) const MAX_ACCOUNT_RATE_BUCKETS: usize = 4_096;

pub(super) const TELEMETRY_BUCKET_CAPACITY: f64 = 60.0;
pub(super) const TELEMETRY_BUCKET_REFILL_PER_SEC: f64 = 20.0;
pub(super) const MAX_CLOCK_SKEW_MS: i64 = 30_000;
pub(super) const MAX_LATENCY_S: f64 = 60.0;
pub(super) const MAX_LIVE_DELIVERY_MS: i64 = 10_000;
pub(super) const MAX_CLIENT_AT_MS: i64 = 253_402_300_799_999;

pub(super) const CANARY_LATENCY_WINDOW_S: i64 = 900;
pub(super) const CANARY_SSE_P95_TARGET_MS: f64 = 300.0;
pub(super) const CANARY_ALIVE_THRESHOLD_S: f64 = 120.0;

pub(super) const OPS_BEACON_MAX_BODY_BYTES: usize = 16 * 1024;
pub(super) const OPS_BEACON_RATE_WINDOW_SECS: u64 = 60;
pub(super) const OPS_BEACON_RATE_MAX: usize = 30;

pub(super) const MAX_REPORT_FILE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_REPORT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_REPORT_MULTIPART_BODY_BYTES: usize = 10 * 1024 * 1024;
pub(super) const MAX_REPORT_FILES: usize = 4;
pub(super) const MAX_REPORT_DESCRIPTION_CHARS: usize = 10_000;
pub(super) const MAX_REPORT_CONTEXT_BYTES: usize = 128 * 1024;

pub(super) const EXPORT_TTL_HOURS: i64 = 24;
pub(super) const EXPORT_MAX_MEDIA_BYTES: usize = 64 * 1024 * 1024;
pub(super) const DELETE_MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

pub(super) const DEFAULT_HEARTBEAT_STALE_SECS: i64 = 180;
pub(super) const DEFAULT_HEARTBEAT_RECENT_HOURS: i64 = 24 * 7;

pub(super) const MACHINE_SUMMARY_TOKEN_PREFIX: &str = "zms_";
pub(super) const MACHINE_SUMMARY_SCOPE: &str = "machine_summary:read";
pub(super) const MACHINE_SUMMARY_KEY_PURPOSE: &[u8] = b"longhouse/machine-summary-token/v1";

pub(super) const FUNNEL_SCHEMA: &str = "longhouse.tenant-funnel.v1";

pub(super) const BACKUP_RETENTION_NOTE: &str =
    "Encrypted off-site backups of hosted workspaces are not edited. \
Snapshots keep 14 daily, 8 weekly, 12 monthly and 2 annual copies, so deleted data can remain in a \
backup for up to about two years. Deleted data is never restored into the service.";

pub(super) const EXPORT_README: &str = "Longhouse data export\n\n\
sessions/<session id>/session.json   what Longhouse knows about the session\n\
sessions/<session id>/raw/*.jsonl    the provider transcript, one provider line per line\n\
sessions/<session id>/raw/index.jsonl  which machine and source each raw file came from\n\
sessions/<session id>/media/         images from the session\n\
sessions/<session id>/inputs.jsonl   messages you sent to the session from the web, phone or another session\n\
manifest.json                        counts and the session list\n\n\
This file is a full copy of your transcripts. Keep it somewhere you trust.\n";

pub(super) const WEB_ACTIONS: &[&str] = &[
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

pub(super) const WEB_VITAL_PAGES: &[&str] = &[
    "timeline", "sessions", "machines", "speed", "settings", "profile",
];

pub(super) const ALLOWED_REPORT_MIMES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
];

pub(super) const DEFAULT_MODELS_JSON: &str = r#"{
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
        let environment = env_nonempty("ENVIRONMENT").unwrap_or_default();
        let testing = env_is_truthy("TESTING");
        let e2e_reset_enabled = testing && environment == "test:e2e";
        let single_tenant = testing || !env_is_falsey("SINGLE_TENANT");

        let explicit_mode = env_nonempty("APP_MODE").map(|s| s.to_ascii_lowercase());
        let app_mode = match explicit_mode.as_deref() {
            Some("demo") => "demo".to_string(),
            Some("dev") => "dev".to_string(),
            Some("production") => "production".to_string(),
            _ => {
                if env_is_truthy("DEMO_MODE") {
                    "demo".to_string()
                } else if env_is_truthy("AUTH_DISABLED") || testing {
                    "dev".to_string()
                } else {
                    "production".to_string()
                }
            }
        };
        let demo_mode = env_is_truthy("DEMO_MODE") || app_mode == "demo";

        let admin_emails_raw = env_nonempty("ADMIN_EMAILS")
            .or_else(|| env_nonempty("ADMIN_EMAIL"))
            .unwrap_or_default();
        let admin_emails: Vec<String> = admin_emails_raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let allowed_models_non_admin: Vec<String> = env_nonempty("ALLOWED_MODELS_NON_ADMIN")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let raw_models_json = load_models_json_from_env();
        let (models, llm_available, embeddings_configured) =
            parse_models_catalog(&raw_models_json, |key_name| {
                env_nonempty(key_name).is_some()
            });

        let funnel_facts_enabled = env_is_truthy("LONGHOUSE_FUNNEL_FACTS");
        let funnel_usage_enabled =
            funnel_facts_enabled && env_trimmed("LONGHOUSE_FUNNEL_USAGE") == "1";

        Self {
            environment,
            testing,
            e2e_reset_enabled,
            single_tenant,
            app_mode,
            demo_mode,
            google_client_id: env_nonempty("GOOGLE_CLIENT_ID"),
            app_public_url: env_nonempty("APP_PUBLIC_URL"),
            public_site_url: env_nonempty("PUBLIC_SITE_URL"),
            public_api_url: env_nonempty("PUBLIC_API_URL"),
            control_plane_url: env_nonempty("CONTROL_PLANE_URL"),
            instance_id: env_nonempty("INSTANCE_ID"),
            admin_emails,
            allowed_models_non_admin,
            models,
            llm_available,
            embeddings_configured,
            ai_titles_enabled: env_is_truthy("AI_TITLES_AND_SUMMARIES_ENABLED"),
            canary_token: env_nonempty("LONGHOUSE_CANARY_TOKEN")
                .or_else(|| env_nonempty("CANARY_TOKEN")),
            metrics_token: env_nonempty("LONGHOUSE_METRICS_TOKEN"),
            funnel_facts_enabled,
            funnel_usage_enabled,
            export_root_override: env_nonempty("LONGHOUSE_EXPORT_ROOT").map(PathBuf::from),
            bug_report_root_override: env_nonempty("LONGHOUSE_BUG_REPORT_ROOT").map(PathBuf::from),
        }
    }
}

pub(super) fn load_models_json_from_env() -> String {
    let mut candidates = Vec::new();
    if let Some(p) = env_nonempty("MODELS_CONFIG_PATH") {
        candidates.push(PathBuf::from(p));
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

pub(super) fn default_api_key_env_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "xai" => Some("XAI_API_KEY"),
        "groq" => Some("GROQ_API_KEY"),
        _ => None,
    }
}

pub(super) fn parse_models_catalog<F>(raw: &str, mut key_present: F) -> (Vec<ModelApiEntry>, bool, bool)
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
    pub(super) fn to_api_json(&self) -> Value {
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
pub(super) struct ExportManagerState {
    pub(super) records: HashMap<String, ExportStatus>,
    pub(super) order: VecDeque<String>,
    pub(super) active_cancels: HashMap<String, Arc<watch::Sender<bool>>>,
}

impl ExportManagerState {
    pub(super) fn upsert(&mut self, status: ExportStatus) {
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

    pub(super) fn cancel_export(&mut self, export_id: &str) {
        if let Some(tx) = self.active_cancels.remove(export_id) {
            tx.send_replace(true);
        }
        self.records.remove(export_id);
    }

    pub(super) fn cancel_owner_exports(&mut self, owner_id: i64) -> Vec<String> {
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

    pub(super) fn clear_all(&mut self) {
        for (_, tx) in self.active_cancels.drain() {
            tx.send_replace(true);
        }
        self.records.clear();
        self.order.clear();
    }
}

#[derive(Debug, Clone)]
pub(super) struct RenderLatencySample {
    pub(super) at: Instant,
    pub(super) surface: String,
    pub(super) managed: bool,
    pub(super) latency_s: f64,
}

#[derive(Debug, Clone)]
pub(super) struct CanarySample {
    pub(super) at: Instant,
    pub(super) hop: String,
    pub(super) surface: String,
    pub(super) latency_s: f64,
}

#[derive(Debug, Clone)]
pub(super) struct TimelinePaintRecord {
    #[allow(dead_code)]
    pub(super) at: Instant,
    #[allow(dead_code)]
    pub(super) surface: String,
    #[allow(dead_code)]
    pub(super) view: String,
    pub(super) hop: String,
    pub(super) latency_s: f64,
}

#[derive(Debug, Clone)]
pub(super) struct TranscriptPaintRecord {
    #[allow(dead_code)]
    pub(super) at: Instant,
    #[allow(dead_code)]
    pub(super) surface: String,
    #[allow(dead_code)]
    pub(super) via: String,
    pub(super) wake_to_rows_ms: f64,
    pub(super) commit_to_paint_ms: f64,
}

#[derive(Default)]
pub(super) struct TelemetryState {
    pub(super) ip_buckets: HashMap<String, (f64, Instant)>,
    pub(super) render_samples: VecDeque<RenderLatencySample>,
    pub(super) recent_render_beacons: VecDeque<Value>,
    pub(super) client_diagnostics: VecDeque<Value>,
    pub(super) timeline_paint: VecDeque<TimelinePaintRecord>,
    pub(super) transcript_latency: VecDeque<TranscriptPaintRecord>,
    pub(super) canary_last_obs: HashMap<String, Instant>,
    pub(super) canary_seq_last_seen: HashMap<String, u64>,
    pub(super) canary_observations_total: BTreeMap<(String, String), u64>,
    pub(super) canary_samples: VecDeque<CanarySample>,
    pub(super) render_beacons_total: BTreeMap<(String, String), u64>,
    pub(super) web_vitals: HashMap<String, VecDeque<f64>>,
    pub(super) web_vitals_counts: BTreeMap<(String, String), u64>,
}

impl TelemetryState {
    pub(super) fn take_token(&mut self, ip: &str, now: Instant) -> bool {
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

    pub(super) fn push_render_sample(&mut self, sample: RenderLatencySample) {
        if self.render_samples.len() >= MAX_RENDER_SAMPLES {
            self.render_samples.pop_front();
        }
        self.render_samples.push_back(sample);
    }

    pub(super) fn push_recent_render_beacon(&mut self, item: Value) {
        if self.recent_render_beacons.len() >= MAX_RECENT_RENDER_BEACONS {
            self.recent_render_beacons.pop_front();
        }
        self.recent_render_beacons.push_back(item);
    }

    pub(super) fn push_client_diagnostic(&mut self, item: Value) {
        if self.client_diagnostics.len() >= MAX_CLIENT_DIAGNOSTICS {
            self.client_diagnostics.pop_front();
        }
        self.client_diagnostics.push_back(item);
    }

    pub(super) fn push_timeline_paint(&mut self, item: TimelinePaintRecord) {
        if self.timeline_paint.len() >= MAX_TIMELINE_PAINT_SAMPLES {
            self.timeline_paint.pop_front();
        }
        self.timeline_paint.push_back(item);
    }

    pub(super) fn push_transcript_latency(&mut self, item: TranscriptPaintRecord) {
        if self.transcript_latency.len() >= MAX_TRANSCRIPT_LATENCY_SAMPLES {
            self.transcript_latency.pop_front();
        }
        self.transcript_latency.push_back(item);
    }

    pub(super) fn record_canary(&mut self, seq: u64, hop: &str, surface: &str, latency_ms: u64, now: Instant) {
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

    pub(super) fn inc_render_beacon(&mut self, surface: &str, outcome: &str) {
        *self
            .render_beacons_total
            .entry((surface.to_string(), outcome.to_string()))
            .or_insert(0) += 1;
    }

    pub(super) fn record_web_vital(&mut self, name: &str, page: &str, value: f64) {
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

    pub(super) fn canary_selfcheck(&self, window_s: i64, now: Instant) -> Value {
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

    pub(super) fn clear_all(&mut self) {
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
pub(super) struct OpsState {
    pub(super) frontend_errors: VecDeque<Value>,
    pub(super) rate_buckets: HashMap<String, VecDeque<Instant>>,
}

impl OpsState {
    pub(super) fn check_rate_limit(&mut self, ip: &str, now: Instant) -> bool {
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

    pub(super) fn push_error(&mut self, entry: Value) {
        if self.frontend_errors.len() >= MAX_FRONTEND_ERRORS {
            self.frontend_errors.pop_front();
        }
        self.frontend_errors.push_back(entry);
    }

    pub(super) fn recent_errors(&self, max_items: usize) -> Vec<Value> {
        let skip = self.frontend_errors.len().saturating_sub(max_items);
        self.frontend_errors.iter().skip(skip).cloned().collect()
    }

    pub(super) fn clear_all(&mut self) {
        self.frontend_errors.clear();
        self.rate_buckets.clear();
    }
}

#[derive(Debug, Clone)]
pub(super) struct DailyUsageBucket {
    pub(super) count: u64,
    pub(super) first_at: String,
    pub(super) last_at: String,
}

#[derive(Default)]
pub(super) struct FunnelState {
    pub(super) milestones: BTreeMap<String, String>,
    pub(super) active_days: BTreeMap<String, Vec<String>>,
    pub(super) daily_usage: BTreeMap<(String, String, String, String), DailyUsageBucket>,
}

impl FunnelState {
    pub(super) fn note_usage(&mut self, surface: &str, action: &str, outcome: &str, now: DateTime<Utc>) {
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

    pub(super) fn snapshot(&self, include_usage: bool) -> Value {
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

    pub(super) fn clear_all(&mut self) {
        self.milestones.clear();
        self.active_days.clear();
        self.daily_usage.clear();
    }
}

#[derive(Default)]
pub(super) struct AccountRateLimiter {
    pub(super) buckets: HashMap<String, VecDeque<Instant>>,
}

impl AccountRateLimiter {
    pub(super) fn check(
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

    pub(super) fn clear(&mut self) {
        self.buckets.clear();
    }
}

/// Per-tenant runtime state for all utility, GDPR, report, telemetry, ops, and
/// funnel routes. Owned by `AppState` as `pub utility: Arc<UtilityRuntimeState>`.
pub struct UtilityRuntimeState {
    pub config: UtilityConfig,
    pub(super) exports: Mutex<ExportManagerState>,
    pub(super) telemetry: Mutex<TelemetryState>,
    pub(super) ops: Mutex<OpsState>,
    pub(super) funnel: Mutex<FunnelState>,
    pub(super) account_limiter: Mutex<AccountRateLimiter>,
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

    pub(super) fn reset_volatile_state(&self) {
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
