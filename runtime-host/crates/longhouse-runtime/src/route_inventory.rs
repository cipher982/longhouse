//! Rust route registry and frozen FastAPI contract checker for `longhouse-runtime`.
//!
//! Tracks every `(method, path)` endpoint served natively in Rust and audits it against
//! the frozen canonical route inventory in `schemas/routes.json` so route typos, method
//! mismatches, and migration progress are checked mechanically on every `cargo test`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// Non-FastAPI paths explicitly permitted in `longhouse-runtime`.
///
/// - `/_rust/metrics`: Rust runtime host telemetry endpoint.
/// - `/api/agents/search/coverage`: Pre-existing Rust-native search coverage endpoint
///   exercised by `scripts/qa/smoke-prod.sh` and `test_rust_runtime_inprocess.py`
///   (FastAPI exposes `read_search_coverage` internally without an HTTP route).
#[allow(dead_code)]
pub const ALLOWED_RUST_ONLY_PATHS: &[&str] = &["/_rust/metrics", "/api/agents/search/coverage"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RouteEntry {
    pub method: String,
    pub path: String,
}

impl RouteEntry {
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            method: method.into().trim().to_ascii_uppercase(),
            path: path.into(),
        }
    }
}

/// Lightweight registry of `(method, path)` routes served natively by `longhouse-runtime`.
#[derive(Debug, Clone, Default)]
pub struct RouteInventory {
    entries: BTreeSet<RouteEntry>,
}

#[allow(dead_code)]
impl RouteInventory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, method: impl Into<String>, path: impl Into<String>) -> &mut Self {
        self.entries.insert(RouteEntry::new(method, path));
        self
    }

    pub fn register_methods(&mut self, methods: &[&str], path: impl Into<String>) -> &mut Self {
        let path = path.into();
        for &method in methods {
            self.entries.insert(RouteEntry::new(method, path.clone()));
        }
        self
    }

    pub fn with_route(mut self, method: impl Into<String>, path: impl Into<String>) -> Self {
        self.register(method, path);
        self
    }

    pub fn with_methods(mut self, methods: &[&str], path: impl Into<String>) -> Self {
        self.register_methods(methods, path);
        self
    }

    pub fn all_routes(&self) -> Vec<RouteEntry> {
        self.entries.iter().cloned().collect()
    }

    pub fn contains(&self, method: &str, path: &str) -> bool {
        self.entries.contains(&RouteEntry::new(method, path))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct FrozenRoute {
    pub path: String,
    pub methods: Vec<String>,
    pub kind: String,
    #[serde(default)]
    pub include_in_schema: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct FrozenRouteContract {
    pub schema_version: u32,
    pub api_routes: Vec<FrozenRoute>,
    #[serde(default)]
    pub root_routes: Vec<FrozenRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ContractAudit {
    pub total_contract_endpoints: usize,
    pub native_matched_endpoints: usize,
    pub proxied_remaining_endpoints: usize,
    pub unknown_rust_routes: Vec<RouteEntry>,
}

/// Compare a Rust `RouteInventory` against the frozen FastAPI contract (`schemas/routes.json`).
///
/// Every `(method, path)` in `inventory` must appear in `contract` unless its path is listed
/// in `allowed_extra_paths`. WebSocket routes (`kind == "websocket"` / method `"WS"`) match
/// either `"WS"` or `"GET"` since Axum registers WebSocket upgrade endpoints with `get(...)`.
#[allow(dead_code)]
pub fn audit_against_frozen(
    inventory: &RouteInventory,
    contract: &FrozenRouteContract,
    allowed_extra_paths: &[&str],
) -> ContractAudit {
    let mut frozen_by_path: HashMap<&str, (HashSet<String>, bool)> = HashMap::new();
    let mut total_contract_endpoints = 0usize;

    for route in contract.api_routes.iter().chain(contract.root_routes.iter()) {
        let entry = frozen_by_path
            .entry(route.path.as_str())
            .or_insert_with(|| (HashSet::new(), false));
        if route.kind == "websocket" {
            entry.1 = true;
        }
        for method in &route.methods {
            let normalized = method.trim().to_ascii_uppercase();
            if entry.0.insert(normalized) {
                total_contract_endpoints += 1;
            }
        }
    }

    let allowed: HashSet<&str> = allowed_extra_paths.iter().copied().collect();
    let mut matched: HashSet<(String, String)> = HashSet::new();
    let mut unknown_rust_routes = Vec::new();

    for entry in inventory.all_routes() {
        if let Some((methods, is_ws)) = frozen_by_path.get(entry.path.as_str()) {
            if methods.contains(&entry.method) {
                matched.insert((entry.method.clone(), entry.path.clone()));
            } else if *is_ws && (entry.method == "GET" || entry.method == "WS") {
                matched.insert(("WS".to_string(), entry.path.clone()));
            } else if !allowed.contains(entry.path.as_str()) {
                unknown_rust_routes.push(entry);
            }
        } else if !allowed.contains(entry.path.as_str()) {
            unknown_rust_routes.push(entry);
        }
    }

    let native_matched_endpoints = matched.len();
    let proxied_remaining_endpoints =
        total_contract_endpoints.saturating_sub(native_matched_endpoints);

    ContractAudit {
        total_contract_endpoints,
        native_matched_endpoints,
        proxied_remaining_endpoints,
        unknown_rust_routes,
    }
}

/// Canonical inventory of routes implemented natively in `longhouse-runtime`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn native_rust_routes() -> RouteInventory {
    RouteInventory::new()
        // Strangler + single-binary native read/search/storage/presence routes
        .with_route("GET", "/api/timeline/sessions/summary")
        .with_route("GET", "/api/timeline/sessions/{session_id}/turn-index")
        .with_route("GET", "/api/timeline/filters")
        .with_route("GET", "/api/timeline/machines/{device_id}/workspaces")
        .with_route("GET", "/api/agents/machines/{device_id}/workspaces")
        .with_route("GET", "/api/agents/sessions/archive-manifest")
        .with_route("GET", "/api/agents/sessions/{session_id}/turn-index")
        .with_route("GET", "/api/agents/sessions/{session_id}/subagents")
        .with_route("GET", "/api/agents/search/coverage")
        .with_route("GET", "/api/agents/recall/context")
        .with_route("GET", "/api/agents/worklog/day")
        .with_route("GET", "/api/agents/storage/v2/capabilities")
        .with_route("POST", "/api/agents/storage/v2/sources/resume")
        .with_route(
            "GET",
            "/api/agents/storage/v2/source-epochs/{source_epoch}/manifest",
        )
        .with_route("GET", "/api/agents/machine-presence/policy")
        .with_route("POST", "/api/agents/machine-presence")
        .with_route("POST", "/api/agents/machine-sleeps")
        .with_route("GET", "/_rust/metrics")
        // Health parity routes (`routes_health.rs`)
        .with_methods(&["GET", "HEAD"], "/api/livez")
        .with_methods(&["GET", "HEAD"], "/api/readyz")
        .with_methods(&["GET", "HEAD"], "/api/health")
        .with_route("GET", "/api/health/served")
        .with_route("GET", "/api/health/db")
        // Wave 2A: Auth, Devices, APNs & Users (`routes_auth.rs`, `routes_devices.rs`)
        .with_route("GET", "/api/auth/methods")
        .with_route("GET", "/api/auth/status")
        .with_route("POST", "/api/auth/password")
        .with_route("POST", "/api/auth/google")
        .with_route("POST", "/api/auth/logout")
        .with_route("GET", "/api/auth/start-handoff")
        .with_route("GET", "/api/auth/accept-handoff")
        .with_route("POST", "/api/auth/accept-native-handoff")
        .with_methods(&["GET", "POST"], "/api/devices/tokens")
        .with_methods(&["GET", "DELETE"], "/api/devices/tokens/{token_id}")
        .with_route("POST", "/api/devices/tokens/revoke-all")
        .with_route("POST", "/api/devices/machines/{device_id}/revoke")
        .with_route("POST", "/api/devices/connect-codes")
        .with_route("POST", "/api/devices/connect-codes/redeem")
        .with_route("POST", "/api/devices/apns-register")
        .with_route("POST", "/api/devices/apns-live-activity/register")
        .with_route("POST", "/api/devices/apns-live-activity/end")
        .with_route("DELETE", "/api/agents/device-token")
        .with_methods(&["GET", "PUT"], "/api/users/me")
        .with_route("POST", "/api/users/me/avatar")
        .with_route("POST", "/api/users/me/client-presence")
        .with_methods(&["GET", "PATCH"], "/api/users/me/notifications")
        // Wave 2B: Frontend & Root routes (`routes_frontend.rs`)
        .with_methods(&["GET", "HEAD"], "/")
        .with_route("GET", "/config.js")
        .with_methods(&["GET", "HEAD"], "/robots.txt")
        .with_methods(&["GET", "HEAD"], "/sitemap.xml")
        .with_route("GET", "/download/macos")
        .with_route("GET", "/s/{prefix}")
        .with_route("GET", "/s/{prefix}/preview")
        // Wave 2C: Complete Read Path, Workspace & Machine routes (`routes_workspace.rs`)
        .with_route("GET", "/api/timeline/sessions")
        .with_route("GET", "/api/timeline/sessions/{session_id}")
        .with_route("GET", "/api/agents/sessions/{session_id}")
        .with_route("GET", "/api/timeline/sessions/{session_id}/workspace")
        .with_route("GET", "/api/agents/sessions/{session_id}/workspace")
        .with_route("GET", "/api/timeline/sessions/{session_id}/projection")
        .with_route("GET", "/api/agents/sessions/{session_id}/projection")
        .with_route("POST", "/api/timeline/sessions/{session_id}/transcript")
        .with_route("POST", "/api/agents/sessions/{session_id}/transcript")
        .with_route("GET", "/api/timeline/sessions/{session_id}/events")
        .with_route("GET", "/api/agents/sessions/{session_id}/events")
        .with_route("GET", "/api/timeline/sessions/{session_id}/event-bodies")
        .with_route("GET", "/api/agents/sessions/{session_id}/event-bodies")
        .with_route("GET", "/api/timeline/sessions/{session_id}/mobile-tail")
        .with_route("GET", "/api/agents/sessions/{session_id}/tail")
        .with_route("GET", "/api/timeline/sessions/{session_id}/thread")
        .with_route("GET", "/api/agents/sessions/{session_id}/thread")
        .with_route("GET", "/api/timeline/sessions/{session_id}/subagents")
        .with_route("GET", "/api/timeline/sessions/{session_id}/export")
        .with_route("GET", "/api/agents/sessions/{session_id}/export")
        .with_route("GET", "/api/agents/sessions/{session_id}/archive-bundle")
        .with_route("GET", "/api/agents/sessions/{session_id}/objects/manifest")
        .with_route("GET", "/api/agents/sessions/{session_id}/objects/{envelope_id}")
        .with_route("GET", "/api/agents/sessions/{session_id}/state-diagnostics")
        .with_route("GET", "/api/agents/sessions/wall")
        .with_route("GET", "/api/agents/sessions/startup-context")
        .with_route("GET", "/api/timeline/sessions/{session_id}/preview")
        .with_route("GET", "/api/timeline/file-sandbox")
        .with_route("GET", "/api/timeline/machines")
        .with_route("GET", "/api/agents/machines")
        .with_route("GET", "/api/agents/machines/health")
        .with_route("GET", "/api/timeline/machines/summary")
        .with_route("GET", "/api/agents/machines/summary")
        .with_route("GET", "/api/timeline/machines/import-status")
        .with_route("GET", "/api/agents/machines/import-status")
        .with_route("GET", "/api/timeline/machines/{device_id}/models")
        .with_route("POST", "/api/timeline/machines/{device_id}/models/refresh")
        .with_route("POST", "/api/timeline/machines/{device_id}/models/probe")
        .with_route("PUT", "/api/timeline/model-preferences")
        .with_route("GET", "/api/agents/machines/{device_id}/archive-backlog")
        .with_route("PATCH", "/api/timeline/sessions/{session_id}/config")
        .with_route("PATCH", "/api/agents/sessions/{session_id}/config")
        .with_route("PATCH", "/api/timeline/sessions/{session_id}/preferences")
        .with_route("PATCH", "/api/agents/sessions/{session_id}/preferences")
        .with_route("POST", "/api/timeline/sessions/{session_id}/resume-intent")
        .with_route("POST", "/api/agents/sessions/{session_id}/resume-intent")
        // Wave 3: Storage-v2 Ingest, Media, Native State & Ingest Health (`routes_ingest.rs`)
        .with_route("POST", "/api/agents/storage/v2/envelopes")
        .with_route("POST", "/api/agents/storage/v2/media/claims")
        .with_methods(&["HEAD", "PUT"], "/api/agents/storage/v2/media/{media_hash}")
        .with_route("GET", "/api/agents/storage/v2/media/{media_hash}/blob")
        .with_route("HEAD", "/api/media/{sha256}")
        .with_route("GET", "/api/media/{sha256}/blob")
        .with_route("GET", "/api/agents/storage/v2/sessions")
        .with_route("GET", "/api/agents/storage/v2/sessions/{session_id}/events")
        .with_route("GET", "/api/agents/storage/v2/sessions/{session_id}/raw")
        .with_methods(&["GET", "PUT"], "/api/agents/storage/v2/sessions/{session_id}/native-state")
        .with_route("GET", "/api/agents/ingest-health")
        // Wave 4A: Unified Console Turn Dispatcher & Live Control (`control_dispatch.rs`)
        .with_route("POST", "/api/agents/heartbeat")
        .with_route("POST", "/api/agents/presence")
        .with_route("POST", "/api/agents/machines/{device_id}/archive-backlog/control")
        .with_route("POST", "/api/timeline/machines/{device_id}/providers/{provider}/sign-in")
        .with_route("POST", "/api/timeline/machines/{device_id}/sign-in/{attempt_id}/code")
        .with_route("DELETE", "/api/timeline/machines/{device_id}/sign-in/{attempt_id}")
        .with_route("POST", "/api/timeline/sessions/{session_id}/preview-file")
        .with_route("PUT", "/api/agents/preview-streams/{ticket}/{segment}")
        .with_route("POST", "/api/agents/sessions/{session_id}/launch-outcome")
        .with_route("POST", "/api/agents/sessions/{session_id}/coordination-token")
        .with_methods(&["GET", "POST"], "/api/agents/sessions")
        .with_route("GET", "/api/agents/session-state/health")
        // Wave 4B: Live Session Chat, Attachments, Continuations & Interactions (`routes_session_chat.rs`)
        .with_route("POST", "/api/sessions/console")
        .with_route("POST", "/api/sessions/managed-local/this-device")
        .with_route("POST", "/api/sessions/{session_id}/input")
        .with_route("POST", "/api/agents/sessions/{session_id}/input")
        .with_route("POST", "/api/sessions/{session_id}/inputs-multipart")
        .with_route("GET", "/api/sessions/{session_id}/inputs")
        .with_route("DELETE", "/api/sessions/{session_id}/inputs/live/{live_input_id}")
        .with_route("GET", "/api/sessions/{session_id}/input-attachments/{client_request_id}/{index}")
        .with_route("GET", "/api/agents/sessions/{session_id}/inputs/{input_id}/attachments/{attachment_id}/blob")
        .with_route("POST", "/api/sessions/{session_id}/send-live")
        .with_route("POST", "/api/agents/sessions/{session_id}/send-live")
        .with_route("POST", "/api/sessions/{session_id}/interrupt-live")
        .with_route("POST", "/api/agents/sessions/{session_id}/interrupt-live")
        .with_route("POST", "/api/sessions/{session_id}/terminate-live")
        .with_route("POST", "/api/agents/sessions/{session_id}/terminate-live")
        .with_route("POST", "/api/agents/sessions/{session_id}/turns")
        .with_route("POST", "/api/sessions/{session_id}/turns/current/interrupt")
        .with_route("POST", "/api/agents/sessions/{session_id}/turns/current/interrupt")
        .with_route("POST", "/api/sessions/{session_id}/branches")
        .with_route("GET", "/api/sessions/{session_id}/continuation-brief")
        .with_route("GET", "/api/sessions/{session_id}/continuation-targets")
        .with_route("POST", "/api/sessions/{session_id}/continuations")
        .with_methods(&["GET", "DELETE"], "/api/sessions/{session_id}/lock")
        .with_route("GET", "/api/sessions/{session_id}/pause-requests")
        .with_route("GET", "/api/agents/sessions/{session_id}/pause-requests")
        .with_route("POST", "/api/sessions/{session_id}/pause-requests/{pause_request_id}/response")
        .with_route("POST", "/api/agents/sessions/{session_id}/pause-requests/{pause_request_id}/response")
        .with_route("POST", "/api/agents/permission-requests")
        .with_route("GET", "/api/agents/permission-decision")
        .with_route("POST", "/api/agents/permission-requests/{pause_request_id}/expire")
        .with_methods(&["GET", "POST"], "/api/agents/directed-inputs")
        .with_route("POST", "/api/agents/directed-inputs/{directed_input_id}/reply")
        // Wave 4C: Real-Time SSE & WebSocket Streams (`routes_streams.rs`)
        .with_route("GET", "/api/timeline/sessions/stream")
        .with_route("GET", "/api/timeline/machines/stream")
        .with_route("GET", "/api/timeline/sessions/{session_id}/workspace/stream")
        .with_route("GET", "/api/telemetry/canary-stream")
        .with_route("WS", "/api/ws")
        // Wave 5A: Hybrid Recall (`routes_recall.rs`)
        .with_route("GET", "/api/agents/recall")
        .with_route("GET", "/api/timeline/recall")
        .with_route("GET", "/api/timeline/recall/context")
        // Wave 5C: User Data / GDPR, Reports, Telemetry, Admin, Observability, Ops, System, Models, Speed, Internal & Metrics (`routes_utility.rs`)
        .with_route("DELETE", "/api/user-data/account")
        .with_route("DELETE", "/api/user-data/sessions/{session_id}")
        .with_methods(&["GET", "POST"], "/api/user-data/exports")
        .with_methods(&["GET", "DELETE"], "/api/user-data/exports/{export_id}")
        .with_route("GET", "/api/user-data/exports/{export_id}/download")
        .with_route("POST", "/api/reports")
        .with_route("GET", "/api/agents/reports/{report_id}/manifest")
        .with_route("GET", "/api/agents/reports/{report_id}/files/{filename}")
        .with_route("POST", "/api/telemetry/canary-observation")
        .with_route("GET", "/api/telemetry/canary-session")
        .with_route("POST", "/api/telemetry/client-diagnostics")
        .with_route("POST", "/api/telemetry/client-render")
        .with_route("GET", "/api/telemetry/client-render/recent")
        .with_route("GET", "/api/telemetry/latency-summary")
        .with_route("GET", "/api/telemetry/selfcheck")
        .with_route("POST", "/api/telemetry/timeline-paint")
        .with_route("POST", "/api/telemetry/transcript-latency")
        .with_route("POST", "/api/telemetry/usage")
        .with_route("POST", "/api/telemetry/web-vitals")
        .with_route("POST", "/api/admin/reset-database")
        .with_route("GET", "/api/admin/super-admin-status")
        .with_route("POST", "/api/admin/test/sessions/{session_id}/runtime")
        .with_route("GET", "/api/agents/observability/checks/session_titles")
        .with_route("GET", "/api/agents/observability/sessions/{session_id}/pushes")
        .with_route("GET", "/api/observability/machines/health")
        .with_route("POST", "/api/ops/beacon")
        .with_route("GET", "/api/ops/errors")
        .with_route("GET", "/api/agents/providers/action-coverage")
        .with_route("GET", "/api/models/")
        .with_route("GET", "/api/speed")
        .with_route("GET", "/api/system/capabilities")
        .with_route("GET", "/api/system/info")
        .with_route("POST", "/api/system/reset-sessions")
        .with_route("POST", "/api/system/seed-demo-sessions")
        .with_route("GET", "/api/internal/funnel")
        .with_route("POST", "/api/internal/auth/sessions")
        .with_route("POST", "/api/internal/auth/sign-out-everywhere")
        .with_route("POST", "/api/internal/machine-summary-token")
        .with_route("GET", "/metrics")
        // Existing single-binary control/stream routes
        .with_route("POST", "/api/agents/runtime/events/batch")
        .with_route("GET", "/api/agents/sessions/stream")
        .with_route("WS", "/api/agents/control/ws")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn load_frozen_contract() -> FrozenRouteContract {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../schemas/routes.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!("failed to read frozen route contract at {}: {err}", path.display())
        });
        serde_json::from_str(&raw).expect("schemas/routes.json must parse as FrozenRouteContract")
    }

    #[test]
    fn inventory_normalizes_methods_and_deduplicates() {
        let mut inv = RouteInventory::new();
        assert!(inv.is_empty());
        inv.register("get", "/api/livez")
            .register("GET", "/api/livez")
            .register_methods(&["head", "GET"], "/api/livez");
        assert_eq!(inv.len(), 2);
        assert!(inv.contains("GET", "/api/livez"));
        assert!(inv.contains("head", "/api/livez"));
        let all = inv.all_routes();
        assert_eq!(
            all,
            vec![
                RouteEntry::new("GET", "/api/livez"),
                RouteEntry::new("HEAD", "/api/livez"),
            ]
        );
    }

    #[test]
    fn frozen_contract_audit_reports_progress_and_zero_unknown_routes() {
        let contract = load_frozen_contract();
        assert_eq!(contract.schema_version, 1);
        assert!(!contract.api_routes.is_empty());
        assert!(!contract.root_routes.is_empty());

        let inventory = native_rust_routes();
        let audit = audit_against_frozen(&inventory, &contract, ALLOWED_RUST_ONLY_PATHS);

        let pct = if audit.total_contract_endpoints > 0 {
            (audit.native_matched_endpoints as f64) * 100.0
                / (audit.total_contract_endpoints as f64)
        } else {
            0.0
        };
        eprintln!(
            "longhouse-runtime migration progress: {}/{} endpoints native in Rust ({:.1}%), {} proxied",
            audit.native_matched_endpoints,
            audit.total_contract_endpoints,
            pct,
            audit.proxied_remaining_endpoints,
        );

        assert!(
            audit.unknown_rust_routes.is_empty(),
            "Rust registered routes not present in schemas/routes.json: {:?}",
            audit.unknown_rust_routes
        );
        assert!(audit.total_contract_endpoints >= 200);
        assert_eq!(
            audit.proxied_remaining_endpoints, 0,
            "100% of schemas/routes.json endpoints must be served natively in Rust"
        );
        assert_eq!(
            audit.native_matched_endpoints + audit.proxied_remaining_endpoints,
            audit.total_contract_endpoints
        );
    }

    #[test]
    fn audit_catches_typo_paths_and_wrong_methods() {
        let contract = load_frozen_contract();
        let mut inv = RouteInventory::new();
        inv.register("GET", "/api/livez")
            .register("GET", "/api/timeline/sesssions")
            .register("DELETE", "/api/livez")
            .register("GET", "/_rust/metrics")
            .register("GET", "/api/agents/control/ws");

        let audit = audit_against_frozen(&inv, &contract, &["/_rust/metrics"]);
        assert_eq!(audit.native_matched_endpoints, 2); // GET /api/livez + WS /api/agents/control/ws
        assert_eq!(
            audit.unknown_rust_routes,
            vec![
                RouteEntry::new("DELETE", "/api/livez"),
                RouteEntry::new("GET", "/api/timeline/sesssions"),
            ]
        );
    }

    #[tokio::test]
    async fn live_build_router_serves_every_native_route_without_405_or_api_fallback() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use std::sync::Arc;
        use tower::ServiceExt;

        let tmp = std::env::temp_dir().join(format!(
            "longhouse-route-probe-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let host = Arc::new(
            crate::context::HostContext::new(crate::context::HostContextConfig {
                build_info: crate::routes_health::load_build_info().clone(),
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: crate::normalizer_pool::NormalizerPoolConfig::default(),
                embedder: crate::embedder::EmbedderConfig::default(),
            })
            .unwrap(),
        );
        let cfg = crate::context::TenantConfig {
            shares_process: false,
            tenant_id: "route-probe".to_string(),
            stored_bytes_ceiling: 0,
            catalog: crate::context::CatalogConfig::InProcess {
                database_path: tmp.join("live.db"),
                runtime_boot_id: Some("boot-probe".to_string()),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: crate::context::SearchConfig::Disabled,
            objects_root: tmp.join("objects-v2"),
            data_dir: tmp.join("data"),
            auth: crate::auth::AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(["route", "probe", "secret", "0123456789"].join("-")),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            agents_rate_limit_max_requests: 10_000,
            default_list_days_back: 14,
            internal_api_secret: Some(["route", "probe", "internal", "0123456789"].join("-")),
            public_origin_configured: true,
            projectors: crate::projectors::ProjectorsConfig::default(),
            utility: crate::routes_utility::UtilityConfig::default(),
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
            client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
        };
        let tenant = crate::context::TenantContext::open(host, cfg).unwrap();
        let router = crate::build_router(tenant.app_state(), false);

        let mut failures = Vec::new();
        for entry in native_rust_routes().all_routes() {
            // Skip SSE infinite streams during synchronous oneshot probing (covered by routes_streams tests),
            // but still verify WS endpoints (which fail pre-upgrade with 400/401/403 instead of 405/404).
            if entry.path.ends_with("/stream") || entry.path == "/api/telemetry/canary-stream" {
                continue;
            }
            let method = if entry.method == "WS" {
                Method::GET
            } else {
                Method::from_bytes(entry.method.as_bytes()).unwrap()
            };
            let concrete_path = entry
                .path
                .replace("{session_id}", "00000000-0000-0000-0000-000000000001")
                .replace("{device_id}", "dev-probe")
                .replace("{token_id}", "1")
                .replace("{prefix}", "deadbeef")
                .replace("{envelope_id}", "env-1")
                .replace("{media_hash}", &"a".repeat(64))
                .replace("{sha256}", &"a".repeat(64))
                .replace("{source_epoch}", "epoch-1")
                .replace("{provider}", "claude")
                .replace("{attempt_id}", "attempt-1")
                .replace("{input_id}", "1")
                .replace("{live_input_id}", "1")
                .replace("{client_request_id}", "req-1")
                .replace("{index}", "0")
                .replace("{attachment_id}", "1")
                .replace("{pause_request_id}", "1")
                .replace("{directed_input_id}", "1")
                .replace("{export_id}", "00000000000000000000000000000001")
                .replace("{report_id}", "00000000-0000-0000-0000-000000000001")
                .replace("{filename}", "manifest.json");

            let req = Request::builder()
                .method(method)
                .uri(&concrete_path)
                .body(Body::empty())
                .unwrap();
            let resp = router.clone().oneshot(req).await.unwrap();
            if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
                failures.push(format!(
                    "{} {} returned 405 Method Not Allowed (not mounted on build_router!)",
                    entry.method, entry.path
                ));
            }
            // `/api/*` routes must never silently fall through to SPA HTML fallback.
            if entry.path.starts_with("/api/") {
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if ct.starts_with("text/html") {
                    failures.push(format!(
                        "{} {} fell through to SPA text/html fallback!",
                        entry.method, entry.path
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "mounted build_router diverged from native_rust_routes():\n{}",
            failures.join("\n")
        );

        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
