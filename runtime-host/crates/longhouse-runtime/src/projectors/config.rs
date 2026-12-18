//! Typed startup configuration for background projectors (all env reads live inside `from_env`).

use std::path::PathBuf;

use uuid::Uuid;

// ---------------------------------------------------------------------------
// Typed startup configuration (ALL env reads live strictly inside `from_env`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ProjectorsConfig {
    pub testing: bool,
    pub e2e_mode: bool,
    pub runtime_boot_id: String,

    pub search_projector_enabled: bool,
    pub search_lease_secs: i64,
    pub semantic_projector_enabled: bool,
    pub semantic_lease_secs: i64,

    pub embeddings_projector_disabled: bool,
    pub embedding_batch_size: usize,
    pub embedding_batch_chars: usize,
    pub embedding_max_chunks_per_pass: usize,
    pub embedding_claim_batch: i64,
    pub embedding_lease_secs: i64,

    pub render_shadow_enabled: bool,
    pub host_render_enabled: bool,
    pub render_shadow_boot_quiet_secs: u64,
    pub render_shadow_idle_secs: u64,

    pub render_reclaim_enabled: bool,
    pub render_reclaim_start_delay_secs: u64,
    pub render_reclaim_interval_secs: u64,
    pub render_reclaim_check_secs: u64,
    pub render_reclaim_min_age_days: i64,
    pub render_reclaim_orphan_min_age_secs: u64,

    pub llm_disabled: bool,
    pub titles_reconciler_enabled: bool,
    pub ai_titles_enabled: bool,
    pub openrouter_api_key: Option<String>,
    pub openrouter_base_url: String,
    pub title_model: String,
    pub title_timeout_secs: u64,
    pub title_reconcile_idle_secs: u64,

    pub control_plane_url: Option<String>,
    pub control_plane_internal_secret: Option<String>,

    pub apns_enabled: bool,
    pub apns_key_path: Option<PathBuf>,
    pub apns_private_key_p8: Option<String>,
    pub apns_key_id: Option<String>,
    pub apns_team_id: Option<String>,
    pub apns_bundle_id: String,
    pub apns_use_sandbox: bool,

    pub storage_telemetry_enabled: bool,
    pub storage_telemetry_interval_secs: u64,

    pub io_ledger_enabled: bool,
    pub io_ledger_interval_secs: u64,
    pub io_ledger_boot_quiet_secs: u64,

    pub speed_ledger_enabled: bool,
    pub event_loop_lag_interval_ms: u64,
    pub idle_poll_ms: u64,
}

impl Default for ProjectorsConfig {
    /// Safe test defaults: all external calls, heavy background loops, and
    /// model/disk sweeps are disabled until explicitly enabled.
    fn default() -> Self {
        Self {
            testing: true,
            e2e_mode: false,
            runtime_boot_id: Uuid::new_v4().hyphenated().to_string(),
            search_projector_enabled: false,
            search_lease_secs: 3_600,
            semantic_projector_enabled: false,
            semantic_lease_secs: 3_600,
            embeddings_projector_disabled: true,
            embedding_batch_size: 32,
            embedding_batch_chars: 16_384,
            embedding_max_chunks_per_pass: 128,
            embedding_claim_batch: 4,
            embedding_lease_secs: 900,
            render_shadow_enabled: false,
            host_render_enabled: false,
            render_shadow_boot_quiet_secs: 0,
            render_shadow_idle_secs: 60,
            render_reclaim_enabled: false,
            render_reclaim_start_delay_secs: 0,
            render_reclaim_interval_secs: 86_400,
            render_reclaim_check_secs: 3_600,
            render_reclaim_min_age_days: 7,
            render_reclaim_orphan_min_age_secs: 86_400,
            llm_disabled: true,
            titles_reconciler_enabled: false,
            ai_titles_enabled: false,
            openrouter_api_key: None,
            openrouter_base_url: "https://openrouter.ai/api/v1".to_string(),
            title_model: "openai/gpt-4o-mini".to_string(),
            title_timeout_secs: 15,
            title_reconcile_idle_secs: 30,
            control_plane_url: None,
            control_plane_internal_secret: None,
            apns_enabled: false,
            apns_key_path: None,
            apns_private_key_p8: None,
            apns_key_id: None,
            apns_team_id: None,
            apns_bundle_id: "ai.longhouse.ios".to_string(),
            apns_use_sandbox: true,
            storage_telemetry_enabled: false,
            storage_telemetry_interval_secs: 300,
            io_ledger_enabled: false,
            io_ledger_interval_secs: 600,
            io_ledger_boot_quiet_secs: 0,
            speed_ledger_enabled: false,
            event_loop_lag_interval_ms: 50,
            idle_poll_ms: 100,
        }
    }
}

// The hosted provisioner sets this switch even when general LLM calls are off.
// An explicit opt-out wins over older aliases and general transcript egress.
fn titles_enabled(mut lookup: impl FnMut(&str) -> Option<String>) -> bool {
    use crate::env_config::{lookup_is_truthy, lookup_nonempty, str_is_truthy};

    if let Some(setting) = lookup_nonempty(&mut lookup, "AI_TITLES_AND_SUMMARIES_ENABLED") {
        return str_is_truthy(&setting);
    }
    lookup_is_truthy(&mut lookup, "LONGHOUSE_AI_TITLES_ENABLED")
        || lookup_is_truthy(&mut lookup, "AI_TITLES_ENABLED")
        || lookup_is_truthy(&mut lookup, "LONGHOUSE_TRANSCRIPT_EGRESS_ENABLED")
}

impl ProjectorsConfig {
    /// Resolve all projector, title, APNs, telemetry, and ledger configuration
    /// ONCE at process startup. Never called from background loops or handlers.
    pub fn from_env() -> Self {
        use crate::env_config::{env_is_falsey, env_is_truthy, env_nonempty, env_parse_or};
        let env_str = env_nonempty;
        let env_bool = |key: &str, default: bool| -> bool {
            if env_nonempty(key).is_none() {
                default
            } else {
                !env_is_falsey(key)
            }
        };
        let env_truthy = env_is_truthy;
        let env_u64 = |key: &str, default: u64| -> u64 { env_parse_or(key, default) };
        let env_i64 = |key: &str, default: i64| -> i64 { env_parse_or(key, default) };
        let env_usize = |key: &str, default: usize| -> usize { env_parse_or(key, default) };

        let testing = env_truthy("TESTING");
        let e2e_mode = testing && env_str("ENVIRONMENT").as_deref() == Some("test:e2e");
        let runtime_boot_id = env_str("LONGHOUSE_RUNTIME_BOOT_ID")
            .unwrap_or_else(|| Uuid::new_v4().hyphenated().to_string());

        let prod_or_e2e = !testing || e2e_mode;
        let search_projector_enabled = env_bool("LONGHOUSE_SEARCH_PROJECTOR_ENABLED", prod_or_e2e);
        let semantic_projector_enabled =
            env_bool("LONGHOUSE_SEMANTIC_PROJECTOR_ENABLED", prod_or_e2e);
        let embeddings_projector_disabled = !longhouse_searchd::dense::embeddings_enabled_from_env()
            || env_truthy("LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED")
            || testing;

        let render_shadow_enabled = env_bool("LONGHOUSE_RENDER_SHADOW", !testing);
        let host_render_enabled = env_bool("LONGHOUSE_HOST_RENDER", !testing);
        let render_shadow_boot_quiet_secs =
            env_u64("LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS", 120);

        let render_reclaim_enabled = env_bool("LONGHOUSE_RENDER_RECLAIM_ENABLED", !testing);
        let render_reclaim_start_delay_secs =
            env_u64("LONGHOUSE_RENDER_RECLAIM_START_DELAY_SECONDS", 30 * 60);
        let render_reclaim_interval_secs =
            env_u64("LONGHOUSE_RENDER_RECLAIM_INTERVAL_SECONDS", 86_400).max(60);
        let render_reclaim_check_secs =
            env_u64("LONGHOUSE_RENDER_RECLAIM_CHECK_SECONDS", 3_600).max(10);
        let render_reclaim_min_age_days =
            env_i64("LONGHOUSE_RENDER_RECLAIM_MIN_AGE_DAYS", 7).clamp(1, 365);
        let render_reclaim_orphan_min_age_secs =
            env_u64("LONGHOUSE_RENDER_RECLAIM_ORPHAN_MIN_AGE_SECONDS", 86_400);

        let llm_disabled = env_truthy("LLM_DISABLED");
        let titles_reconciler_enabled =
            env_bool("LONGHOUSE_TITLES_RECONCILER_ENABLED", prod_or_e2e);
        let ai_titles_enabled = titles_enabled(env_str);
        let openrouter_api_key =
            env_str("OPENROUTER_API_KEY").or_else(|| env_str("OPENAI_API_KEY"));
        let openrouter_base_url = env_str("OPENROUTER_BASE_URL")
            .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_string())
            .trim_end_matches('/')
            .to_string();
        let title_model =
            env_str("LONGHOUSE_TITLE_MODEL").unwrap_or_else(|| "openai/gpt-4o-mini".to_string());
        let title_timeout_secs = env_u64("LONGHOUSE_TITLE_TIMEOUT_SECS", 15).clamp(1, 60);

        let control_plane_url = env_str("CONTROL_PLANE_URL")
            .map(|u| u.trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        let control_plane_internal_secret = env_str("INTERNAL_API_SECRET");

        let apns_key_path = env_str("APNS_KEY_PATH").map(PathBuf::from);
        let apns_private_key_p8 = env_str("APNS_PRIVATE_KEY_P8").map(|raw| {
            if raw.contains("\\n") && !raw.contains('\n') {
                raw.replace("\\n", "\n")
            } else {
                raw
            }
        });
        let apns_key_id = env_str("APNS_KEY_ID");
        let apns_team_id = env_str("APNS_TEAM_ID");
        let apns_bundle_id = env_str("APNS_TOPIC")
            .or_else(|| env_str("APNS_BUNDLE_ID"))
            .unwrap_or_else(|| "ai.longhouse.ios".to_string());
        let apns_use_sandbox = env_truthy("APNS_USE_SANDBOX");
        let apns_enabled = env_bool("APNS_ENABLED", !testing);

        let storage_telemetry_enabled = env_bool("LONGHOUSE_STORAGE_TELEMETRY_ENABLED", !testing);
        let storage_telemetry_interval_secs =
            // A full physical census can touch millions of files. Ingest
            // accounts for writes between samples without walking the tree.
            env_u64("LONGHOUSE_STORAGE_TELEMETRY_REFRESH_SECONDS", 300).max(1);

        let io_ledger_enabled = env_bool("LONGHOUSE_IO_LEDGER_ENABLED", !testing);
        let io_ledger_interval_secs = env_u64("LONGHOUSE_IO_LEDGER_INTERVAL_SECONDS", 600).max(10);
        let io_ledger_boot_quiet_secs = env_u64("LONGHOUSE_IO_LEDGER_BOOT_QUIET_SECONDS", 120);

        let speed_ledger_enabled = env_bool("LONGHOUSE_SPEED_LEDGER_ENABLED", !testing);

        Self {
            testing,
            e2e_mode,
            runtime_boot_id,
            search_projector_enabled,
            search_lease_secs: env_i64("LONGHOUSE_SEARCH_PROJECTOR_LEASE_SECONDS", 3_600)
                .clamp(60, 3_600),
            semantic_projector_enabled,
            semantic_lease_secs: 3_600,
            embeddings_projector_disabled,
            embedding_batch_size: env_usize("EMBEDDING_BATCH_SIZE", 32).clamp(1, 256),
            // A request stops at this many characters as well as at the batch size:
            // with 4 daemon threads one 2048-token episode takes 2.9 s, so a
            // 32-episode request took 93 s against the 60 s document timeout and
            // failed on every retry (the three largest sessions failed 34-41
            // times in a row).
            embedding_batch_chars: env_usize("LONGHOUSE_EMBEDDING_BATCH_CHARS", 16_384)
                .clamp(512, 512_000),
            embedding_max_chunks_per_pass: env_usize("EMBEDDING_MAX_CHUNKS_PER_PASS", 128)
                .clamp(1, 2_048),
            embedding_claim_batch: env_i64("LONGHOUSE_EMBEDDING_PROJECTOR_CLAIM_BATCH", 4)
                .clamp(1, 32),
            embedding_lease_secs: env_i64("LONGHOUSE_EMBEDDING_PROJECTOR_LEASE_SECONDS", 900)
                .clamp(300, 3_600),
            render_shadow_enabled,
            host_render_enabled,
            render_shadow_boot_quiet_secs,
            render_shadow_idle_secs: 60,
            render_reclaim_enabled,
            render_reclaim_start_delay_secs,
            render_reclaim_interval_secs,
            render_reclaim_check_secs,
            render_reclaim_min_age_days,
            render_reclaim_orphan_min_age_secs,
            llm_disabled,
            titles_reconciler_enabled,
            ai_titles_enabled,
            openrouter_api_key,
            openrouter_base_url,
            title_model,
            title_timeout_secs,
            title_reconcile_idle_secs: 30,
            control_plane_url,
            control_plane_internal_secret,
            apns_enabled,
            apns_key_path,
            apns_private_key_p8,
            apns_key_id,
            apns_team_id,
            apns_bundle_id,
            apns_use_sandbox,
            storage_telemetry_enabled,
            storage_telemetry_interval_secs,
            io_ledger_enabled,
            io_ledger_interval_secs,
            io_ledger_boot_quiet_secs,
            speed_ledger_enabled,
            event_loop_lag_interval_ms: 50,
            idle_poll_ms: 5_000,
        }
    }

    pub fn title_relay_enabled(&self) -> bool {
        self.control_plane_url.is_some()
            && self.control_plane_internal_secret.is_some()
            && (self.llm_disabled || self.openrouter_api_key.is_none())
    }

    pub fn title_generation_off_reason(
        &self,
        relay_unconfigured_active: bool,
    ) -> Option<&'static str> {
        if self.llm_disabled && !self.title_relay_enabled() {
            return Some("llm_disabled");
        }
        if !self.ai_titles_enabled {
            return Some("transcript_egress_not_enabled");
        }
        if self.title_relay_enabled() && relay_unconfigured_active {
            return Some("relay_unconfigured");
        }
        if !self.title_relay_enabled() && self.openrouter_api_key.is_none() {
            return Some("no_api_key");
        }
        None
    }

    pub fn apns_direct_configured(&self) -> bool {
        self.apns_key_id.is_some()
            && self.apns_team_id.is_some()
            && (self.apns_private_key_p8.is_some() || self.apns_key_path.is_some())
    }

    pub fn apns_relay_configured(&self) -> bool {
        self.control_plane_url.is_some() && self.control_plane_internal_secret.is_some()
    }

    pub fn apns_transport_ready(&self) -> bool {
        !self.testing
            && self.apns_enabled
            && (self.apns_direct_configured() || self.apns_relay_configured())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_titles_use_the_configured_relay_even_with_general_llm_calls_disabled() {
        let cfg = ProjectorsConfig {
            llm_disabled: true,
            ai_titles_enabled: titles_enabled(|key| {
                (key == "AI_TITLES_AND_SUMMARIES_ENABLED").then(|| "1".to_string())
            }),
            control_plane_url: Some("https://control.example".into()),
            control_plane_internal_secret: Some("test".into()),
            ..Default::default()
        };
        assert!(cfg.title_relay_enabled());
        assert_eq!(cfg.title_generation_off_reason(false), None);
        assert_eq!(
            cfg.title_generation_off_reason(true),
            Some("relay_unconfigured")
        );
    }

    #[test]
    fn title_generation_requires_opt_in_and_respects_an_explicit_off_switch() {
        assert!(!titles_enabled(|_| None));
        assert!(titles_enabled(
            |key| (key == "AI_TITLES_ENABLED").then(|| "yes".into())
        ));
        assert!(!titles_enabled(|key| match key {
            "AI_TITLES_AND_SUMMARIES_ENABLED" => Some("0".into()),
            "LONGHOUSE_TRANSCRIPT_EGRESS_ENABLED" => Some("1".into()),
            _ => None,
        }));
    }
}
