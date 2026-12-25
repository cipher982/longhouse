//! Hosted routing. Only the operator's tenant manifest can bind a hostname
//! to an identity, a data directory and the credentials for that account.
//!
//! The manifest is the whole tenant list and is followed while the server runs:
//! adding, suspending or removing an account is a rewrite of the file (write a
//! new file, rename it over the old one). A hostname that has left the list
//! answers 503 while its databases close and 421 once they are closed, so a 421
//! means the account's files are no longer in use. A list that cannot be read
//! changes nothing.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, uri::Authority, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::StreamExt;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::json;
use tower::ServiceExt;

use crate::auth::AuthConfig;
use crate::cli::ServeArgs;
use crate::context::{CatalogConfig, HostContext, TenantConfig};
use crate::routes_auth::AuthRuntimeConfig;
use crate::tenant_manager::TenantManager;
use crate::{
    build_router, control_dispatch, projectors, routes_session_chat, shutdown_signal, AppState,
};

/// How often the running server looks for a new tenant list.
const MANIFEST_POLL: Duration = Duration::from_secs(1);

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    idle_seconds: u64,
    tenants: Vec<Entry>,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Entry {
    host: String,
    subdomain: String,
    instance_id: String,
    owner_email: String,
    jwt_secret: String,
    internal_api_secret: String,
    metrics_token: Option<String>,
    #[serde(default)]
    stored_bytes_ceiling: u64,
    #[serde(default)]
    funnel_facts: bool,
    #[serde(default)]
    funnel_usage: bool,
    ai_titles_enabled: Option<bool>,
}

fn dns_label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Manifest {
    fn read(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "tenant manifest must be a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            ensure!(
                meta.permissions().mode() & 0o077 == 0 && meta.nlink() == 1,
                "tenant manifest must be private"
            );
        }
        // Avoid echoing secret values in serde's type errors.
        let bytes = fs::read(path)?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|e| {
            anyhow!(
                "invalid tenant manifest at line {}, column {}",
                e.line(),
                e.column()
            )
        })?;
        ensure!(manifest.idle_seconds > 0, "idle_seconds must be positive");
        let mut ids = HashSet::new();
        let mut secrets = HashSet::new();
        for entry in &manifest.tenants {
            let id = entry.subdomain.as_str();
            ensure!(
                dns_label(id) && entry.instance_id == id && ids.insert(id),
                "invalid or duplicate tenant identity"
            );
            ensure!(
                entry.host.len() <= 253
                    && entry.host.split('.').all(dns_label)
                    && entry
                        .host
                        .split_once('.')
                        .is_some_and(|(label, _)| label == id),
                "invalid tenant host"
            );
            ensure!(
                !entry.owner_email.trim().is_empty()
                    && entry.owner_email.trim() == entry.owner_email,
                "invalid tenant owner"
            );
            for key in [&entry.jwt_secret, &entry.internal_api_secret]
                .into_iter()
                .chain(entry.metrics_token.iter())
            {
                ensure!(
                    key.trim().len() >= 32 && key.trim() == key && secrets.insert(key),
                    "weak or reused tenant credential"
                );
            }
        }
        Ok(manifest)
    }
}

fn validate_dir(dir: &Path) -> Result<()> {
    ensure!(
        dir.is_dir() && dir.canonicalize()? == dir,
        "invalid tenant directory"
    );
    for file in fs::read_dir(dir)? {
        let meta = fs::symlink_metadata(file?.path())?;
        ensure!(!meta.is_symlink(), "tenant storage cannot use symlinks");
        #[cfg(unix)]
        if meta.is_file() {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.nlink() == 1, "tenant storage cannot use hard links");
        }
    }
    Ok(())
}

impl Entry {
    fn config(&self, root: &Path, control: &str, host: &HostContext) -> Result<TenantConfig> {
        let dir = root.join(&self.subdomain);
        validate_dir(&dir)?;
        let origin = format!("https://{}", self.host);
        // Existing single-file tenants use longhouse.db directly. Never
        // shadow their history with an empty database on first pool startup.
        let live = dir.join("longhouse-live.db");
        let single = dir.join("longhouse.db");
        let catalog = if live.try_exists()? || !single.try_exists()? {
            live
        } else {
            single
        };
        let mut cfg = TenantConfig::from_cli_and_env(
            Some(catalog),
            None,
            None,
            Some(dir.join("search.db")),
            None,
            Some(dir.join("objects-v2")),
            None,
            AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(self.jwt_secret.clone()),
                default_owner_id: 1,
                control_plane_auth: true,
            },
        )?;
        ensure!(
            !cfg.utility.testing && !cfg.utility.e2e_reset_enabled && !cfg.utility.demo_mode,
            "test and demo modes cannot serve shared tenants"
        );
        if let CatalogConfig::InProcess {
            embedding_projector_id,
            e2e_reset_enabled,
            ..
        } = &mut cfg.catalog
        {
            *embedding_projector_id = Some(host.embedder.projector_id().to_string());
            *e2e_reset_enabled = false;
        }
        cfg.shares_process = true;
        cfg.tenant_id = self.instance_id.clone();
        cfg.data_dir = dir;
        cfg.stored_bytes_ceiling = self.stored_bytes_ceiling;
        cfg.storage.archive_tenant_id = self.instance_id.clone();
        cfg.auth_runtime = AuthRuntimeConfig {
            control_plane_url: Some(control.to_owned()),
            owner_email: Some(self.owner_email.clone()),
            admin_emails: vec![self.owner_email.to_ascii_lowercase()],
            instance_id: Some(self.instance_id.clone()),
            app_public_url: Some(origin.clone()),
            public_site_url: Some(origin.clone()),
            allowed_cors_origins: Some(origin.clone()),
            // The hosted Caddy projection replaces X-Forwarded-For with
            // {client_ip}. The listener must only be reachable by that proxy.
            trusted_proxy_hops: 1,
            cookie_secure_override: true,
            ..Default::default()
        };
        cfg.internal_api_secret = Some(self.internal_api_secret.clone());
        cfg.public_origin_configured = true;
        cfg.projectors.llm_disabled = true;
        cfg.projectors.openrouter_api_key = None;
        cfg.projectors.ai_titles_enabled = self.ai_titles_enabled.unwrap_or(true);
        cfg.utility.ai_titles_enabled = cfg.projectors.ai_titles_enabled;
        cfg.projectors.control_plane_url = Some(control.to_owned());
        cfg.projectors.control_plane_internal_secret = cfg.internal_api_secret.clone();
        cfg.utility.instance_id = Some(self.instance_id.clone());
        cfg.utility.single_tenant = true;
        cfg.utility.admin_emails = cfg.auth_runtime.admin_emails.clone();
        cfg.utility.app_public_url = Some(origin.clone());
        cfg.utility.public_site_url = Some(origin.clone());
        cfg.utility.public_api_url = Some(origin.clone());
        cfg.utility.control_plane_url = Some(control.to_owned());
        cfg.utility.google_client_id = None;
        cfg.utility.metrics_token = self.metrics_token.clone();
        cfg.utility.funnel_facts_enabled = self.funnel_facts;
        cfg.utility.funnel_usage_enabled = self.funnel_facts && self.funnel_usage;
        cfg.utility.export_root_override = None;
        cfg.utility.bug_report_root_override = None;
        cfg.frontend.single_tenant = true;
        cfg.frontend.app_public_url = Some(origin.clone());
        cfg.frontend.public_site_url = Some(origin.clone());
        cfg.frontend.control_plane_url = Some(control.to_owned());
        cfg.frontend.google_client_id = None;
        cfg.client_ws_hub.allowed_origins = vec![origin];
        Ok(cfg)
    }
}

struct SharedHost {
    root: PathBuf,
    control: String,
    /// The current list, by hostname.
    tenants: RwLock<HashMap<String, Arc<Entry>>>,
    manager: TenantManager,
    draining: crate::context::TenantCancel,
}

impl SharedHost {
    fn new(host: Arc<HostContext>, root: &Path, control: &str, manifest: Manifest) -> Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
            control: control.to_owned(),
            tenants: RwLock::new(by_host(manifest)),
            manager: TenantManager::new(host),
            draining: Default::default(),
        })
    }

    /// Serve a new tenant list. Accounts that left it or changed are closed; a
    /// changed one reopens with its new entry on its next request.
    async fn apply(&self, tenants: HashMap<String, Arc<Entry>>) {
        let old = std::mem::replace(&mut *self.tenants.write(), tenants);
        let closing: Vec<_> = {
            let new = self.tenants.read();
            old.iter()
                .filter(|(name, entry)| new.get(*name) != Some(*entry))
                .map(|(_, entry)| entry.instance_id.clone())
                .collect()
        };
        tracing::info!(
            tenants = self.tenants.read().len(),
            closing = closing.len(),
            "tenant list changed"
        );
        futures_util::future::join_all(closing.iter().map(|id| self.manager.close(id))).await;
    }

    /// Follow the manifest file until the server drains.
    async fn follow(&self, path: &Path) {
        let mut last_error = String::new();
        loop {
            tokio::select! {
                _ = self.draining.cancelled() => return,
                _ = tokio::time::sleep(MANIFEST_POLL) => {}
            }
            match Manifest::read(path) {
                Ok(manifest) => {
                    last_error.clear();
                    let tenants = by_host(manifest);
                    if tenants != *self.tenants.read() {
                        self.apply(tenants).await;
                    }
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    if error != last_error {
                        tracing::error!(%error, "tenant list unreadable; keeping the current one");
                        last_error = error;
                    }
                }
            }
        }
    }

    fn router(self: &Arc<Self>) -> Router {
        Router::new().fallback(dispatch).with_state(self.clone())
    }

    async fn drain(&self) {
        self.draining.cancel();
        for tenant in self.manager.loaded() {
            tenant.begin_drain().await;
        }
    }
}

fn by_host(manifest: Manifest) -> HashMap<String, Arc<Entry>> {
    manifest
        .tenants
        .into_iter()
        .map(|entry| (entry.host.clone(), Arc::new(entry)))
        .collect()
}

// Never route on forwarded headers. For HTTP/2 the authority can replace
// Host; conflicting authorities or more than one Host are ambiguous.
fn request_host(req: &Request) -> Option<String> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let host = hosts.next().map(|v| v.to_str()).transpose().ok()?;
    let authority = req.uri().authority().map(Authority::as_str);
    if hosts.next().is_some()
        || host
            .zip(authority)
            .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
    {
        return None;
    }
    let raw = authority.or(host)?;
    let parsed = raw.parse::<Authority>().ok()?;
    if raw.contains('@') || (raw.contains(':') && parsed.port_u16().is_none()) {
        return None;
    }
    Some(parsed.host().to_ascii_lowercase())
}

async fn start_router(state: AppState) -> Result<Router> {
    let owner = state.catalog.call("auth.single_tenant.ensure.v2", json!({
        "email": state.auth_runtime.config.owner_email, "provider":"google", "provider_user_id":null
    })).await.map_err(|_| anyhow!("tenant owner unavailable"))?;
    ensure!(owner.get("conflict").is_none(), "tenant owner mismatch");
    projectors::spawn_tenant_projectors(state.clone());
    control_dispatch::spawn_console_background_tasks(state.clone());
    routes_session_chat::spawn_queued_input_recovery(state.clone());
    Ok(build_router(state, false))
}

fn restarting() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "2")],
        axum::Json(serde_json::json!({
            "code": "runtime_restarting", "admission": "draining", "retryable": true
        })),
    ).into_response()
}

async fn dispatch(State(host): State<Arc<SharedHost>>, mut req: Request) -> Response {
    let Some(name) = request_host(&req) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if host.draining.is_cancelled() {
        return restarting();
    }
    // The runtime image probes localhost from inside the container. This
    // checks the listener and manifest without opening any tenant databases.
    // A probe with a tenant Host must still pass that tenant's real /readyz.
    if name == "localhost"
        && req.method() == Method::GET
        && req.uri().path() == "/api/readyz"
        && crate::routes_health::is_trusted_health_request_with(
            req.headers(),
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|p| p.0),
            None,
            false,
        )
    {
        return StatusCode::OK.into_response();
    }
    let Some(tenant_id) = host
        .tenants
        .read()
        .get(&name)
        .map(|e| e.instance_id.clone())
    else {
        // A tenant id is the first label of its hostname.
        let closing = name
            .split_once('.')
            .is_some_and(|(id, _)| host.manager.holds(id));
        return if closing {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::MISDIRECTED_REQUEST
        }
        .into_response();
    };
    // Auth and origin checks must see the same canonical hostname, including
    // for HTTP/2 requests carrying only :authority.
    req.headers_mut().insert(
        header::HOST,
        HeaderValue::from_str(&name).expect("validated DNS name"),
    );
    let opening = Arc::clone(&host);
    let opening_name = name.clone();
    let result = host
        .manager
        .get_or_open(&tenant_id, move || {
            // Read the list only now that this open owns the tenant's slot: `apply`
            // swaps the list before it closes slots, so a removed or changed account
            // can never be opened from its old entry.
            let entry = opening.tenants.read().get(&opening_name).cloned();
            entry.context("tenant left the list")?.config(
                &opening.root,
                &opening.control,
                opening.manager.host(),
            )
        })
        .await;
    let tenant = match result {
        Ok(tenant) => tenant,
        Err(error) => {
            tracing::error!(tenant = %name, %error, "tenant open failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let router = match tenant
        .shared_router
        .get_or_try_init(|| start_router(tenant.app_state()))
        .await
    {
        Ok(router) => router.clone(),
        Err(error) => {
            tracing::error!(tenant = %name, %error, "tenant startup failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    if host.draining.is_cancelled() {
        return restarting();
    }
    let response = router.oneshot(req).await.unwrap();
    // Keep the tenant leased until the last SSE event or streamed byte.
    // Upgraded websockets hold their own guard after the response ends.
    response.map(|body| {
        Body::from_stream(body.into_data_stream().map(move |item| {
            let _lease = &tenant;
            item
        }))
    })
}

pub async fn serve(addr: SocketAddr, args: &ServeArgs, path: &Path) -> Result<()> {
    ensure!(
        !args.auth_disabled && !args.allow_public_no_auth && !args.demo && !args.demo_fresh,
        "shared hosting requires authentication"
    );
    let control = args
        .control_plane_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("shared hosting requires --control-plane-url")?
        .trim_end_matches('/');
    let root = args
        .data_dir
        .as_deref()
        .context("shared hosting requires --data-dir")?;
    let manifest = Manifest::read(path)?;
    let idle = Duration::from_secs(manifest.idle_seconds);
    // Semantic search and the realtime canary's token are settings of the server
    // (LONGHOUSE_EMBEDDINGS_ENABLED=1, LONGHOUSE_CANARY_TOKEN): they hold for every
    // account in the list.
    let host = Arc::new(HostContext::from_env()?);
    let shared = Arc::new(SharedHost::new(host.clone(), root, control, manifest)?);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let shutdown = shared.clone();
    let eviction = shared.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = eviction.draining.cancelled() => break,
                _ = tokio::time::sleep(idle.min(Duration::from_secs(30))) => {
                    eviction.manager.evict_idle(idle).await;
                }
            }
        }
    });
    let following = shared.clone();
    let manifest_path = path.to_owned();
    let follow = tokio::spawn(async move { following.follow(&manifest_path).await });
    tracing::info!(bind = %addr, tenants = shared.tenants.read().len(), "shared runtime listening");
    let result = axum::serve(
        listener,
        shared
            .router()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown.drain().await;
    })
    .await;
    shared.draining.cancel();
    task.await?;
    follow.await?;
    let open = shared.manager.loaded();
    futures_util::future::join_all(
        open.iter()
            .map(|tenant| tenant.shutdown_and_join(Duration::from_secs(2))),
    )
    .await;
    shared.manager.shutdown_all();
    host.embedder.shutdown();
    host.normalizer.shutdown();
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use serde_json::Value;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("shared-host-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            for account in ["alpha", "bravo"] {
                fs::create_dir(root.join(account)).unwrap();
            }
            Self { root }
        }

        fn entry(name: &str) -> Value {
            json!({
                "host": format!("{name}.example.org"),
                "subdomain": name,
                "instance_id": name,
                "owner_email": format!("{name}@example.org"),
                "jwt_secret": format!("jwt-{name}").repeat(6),
                "internal_api_secret": format!("internal-{name}").repeat(4),
                "stored_bytes_ceiling": 4096,
                "ai_titles_enabled": false,
            })
        }

        fn manifest(&self, tenants: Vec<Value>) -> Result<Manifest> {
            let path = self.root.join("manifest.json");
            fs::write(
                &path,
                json!({"idle_seconds":60,"tenants":tenants}).to_string(),
            )?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
            Manifest::read(&path)
        }

        fn host(&self) -> Arc<SharedHost> {
            let manifest = self
                .manifest(vec![Self::entry("alpha"), Self::entry("bravo")])
                .unwrap();
            let host = Arc::new(HostContext::from_env().unwrap());
            Arc::new(
                SharedHost::new(host, &self.root, "https://control.example.org", manifest).unwrap(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn mint(name: &str, credential: &str) -> Request {
        Request::post("/api/internal/auth/sessions")
            .header(header::HOST, format!("{name}.example.org:443"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                "x-internal-token",
                format!("internal-{credential}").repeat(4),
            )
            .body(Body::from(r#"{"kind":"web"}"#))
            .unwrap()
    }

    async fn json_response(app: &Router, req: Request) -> Value {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let data = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice(&data).unwrap()
    }

    fn signed_in(host: &str, token: &str, uri: &str) -> Request {
        Request::get(uri)
            .header(header::HOST, format!("{host}.example.org"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-forwarded-host", "alpha.example.org")
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn overlapping_owners_are_isolated_and_credentials_survive_cold_reopen() {
        let fixture = Fixture::new();
        let host = fixture.host();
        let router = host.router();
        let (a, b) = tokio::join!(
            json_response(&router, mint("alpha", "alpha")),
            json_response(&router, mint("bravo", "bravo"))
        );
        assert_eq!(host.manager.active_count(), 2);
        assert_ne!(a["token"], b["token"]);
        for (name, other, token) in [("alpha", "bravo", &a), ("bravo", "alpha", &b)] {
            let token = token["token"].as_str().unwrap();
            let user = json_response(&router, signed_in(name, token, "/api/auth/status")).await;
            assert_eq!(user["user"]["email"], format!("{name}@example.org"));
            assert_eq!(user["user"]["id"], 1);
            assert_eq!(
                router
                    .clone()
                    .oneshot(mint(name, other))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                router
                    .clone()
                    .oneshot(signed_in(other, token, "/api/timeline/sessions"))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }

        let token = a["token"].as_str().unwrap();
        let pending = router
            .clone()
            .oneshot(signed_in("alpha", token, "/api/auth/status"))
            .await
            .unwrap();
        assert_eq!(host.manager.evict_idle(Duration::ZERO).await, vec!["bravo"]);
        drop(pending);
        assert_eq!(host.manager.evict_idle(Duration::ZERO).await, vec!["alpha"]);
        let user = json_response(&router, signed_in("ALPHA", token, "/api/auth/status")).await;
        assert_eq!(user["user"]["email"], "alpha@example.org");
        assert_eq!(host.manager.active_count(), 1);
        let state = host.manager.loaded()[0].app_state();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.42"));
        assert_eq!(
            crate::routes_auth::get_client_ip(
                &headers,
                None,
                state.auth_runtime.config.trusted_proxy_hops
            ),
            "192.0.2.42"
        );
        assert_eq!(state.stored_bytes_ceiling, 4096);
        assert_eq!(state.storage.archive_tenant_id, "alpha");
        assert_eq!(
            state.auth_runtime.config.instance_id.as_deref(),
            Some("alpha")
        );
        assert_eq!(state.utility.config.instance_id.as_deref(), Some("alpha"));
        assert_eq!(
            state.objects_root,
            fixture
                .root
                .canonicalize()
                .unwrap()
                .join("alpha/objects-v2")
        );
        host.drain().await;
        host.manager.shutdown_all();
    }

    #[tokio::test]
    async fn local_container_probe_does_not_wake_tenants_or_trust_forwarded_requests() {
        let fixture = Fixture::new();
        let host = fixture.host();
        let app = host.router();
        let probe = |peer: &str| {
            Request::get("/api/readyz")
                .header(header::HOST, "localhost:8000")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        };
        for (request, expected) in [
            (probe("127.0.0.1:1234"), StatusCode::OK),
            (probe("192.0.2.12:1234"), StatusCode::MISDIRECTED_REQUEST),
            (
                probe("127.0.0.1:1234").header("x-forwarded-for", "127.0.0.1"),
                StatusCode::MISDIRECTED_REQUEST,
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), expected);
        }
        assert_eq!(host.manager.active_count(), 0);
        host.drain().await;
        let resp = app
            .oneshot(probe("127.0.0.1:1234").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers()[header::RETRY_AFTER], "2");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn unknown_or_conflicting_authorities_never_open_an_account() {
        let fixture = Fixture::new();
        let host = fixture.host();
        let app = host.router();
        for request in [
            Request::get("/api/health").header("x-forwarded-host", "alpha.example.org"),
            Request::get("/api/health").header(header::HOST, "unknown.example.org"),
            Request::get("/api/health").header(header::HOST, "user@alpha.example.org"),
            Request::get("/api/health")
                .header(header::HOST, "alpha.example.org")
                .header(header::HOST, "bravo.example.org"),
            Request::get("https://alpha.example.org/api/health")
                .header(header::HOST, "bravo.example.org"),
        ] {
            let resp = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(resp.status().is_client_error());
        }
        assert_eq!(host.manager.active_count(), 0);
    }

    /// Wait for the following server to answer `status` for this account.
    async fn becomes(app: &Router, name: &str, status: StatusCode) {
        for _ in 0..200 {
            let probe = Request::get("/api/readyz")
                .header(header::HOST, format!("{name}.example.org"))
                .body(Body::empty())
                .unwrap();
            if app.clone().oneshot(probe).await.unwrap().status() == status {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{name} never answered {status}");
    }

    #[tokio::test]
    async fn the_running_server_follows_its_tenant_list() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("carol")).unwrap();
        let host = fixture.host();
        let app = host.router();
        let path = fixture.root.join("manifest.json");
        let follower = {
            let (host, path) = (host.clone(), path.clone());
            tokio::spawn(async move { host.follow(&path).await })
        };

        // Both accounts have a stream open.
        let mut streams = Vec::new();
        for name in ["alpha", "bravo"] {
            let session = json_response(&app, mint(name, name)).await;
            let token = session["token"].as_str().unwrap();
            let stream = app
                .clone()
                .oneshot(signed_in(name, token, "/api/timeline/sessions/stream"))
                .await
                .unwrap();
            assert_eq!(stream.status(), StatusCode::OK);
            streams.push((token.to_owned(), stream.into_body().into_data_stream()));
        }
        let (bravo_token, mut bravo) = streams.pop().unwrap();
        let (_, mut alpha) = streams.pop().unwrap();

        // A list that does not parse changes nothing.
        fs::write(&path, "{").unwrap();
        tokio::time::sleep(MANIFEST_POLL * 2).await;
        becomes(&app, "alpha", StatusCode::OK).await;

        // Alpha leaves while carol joins. Alpha's stream ends and its files are free
        // before the hostname answers 421.
        fixture
            .manifest(vec![Fixture::entry("bravo"), Fixture::entry("carol")])
            .unwrap();
        becomes(&app, "alpha", StatusCode::MISDIRECTED_REQUEST).await;
        assert!(!host.manager.holds("alpha"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(_)) = alpha.next().await {}
        })
        .await
        .expect("a removed account's stream must end");
        longhouse_catalogd::writer_runtime::CatalogFileLock::acquire(
            &fixture.root.join("alpha/longhouse-live.db"),
        )
        .expect("the removed account's database lock must be free");
        becomes(&app, "carol", StatusCode::OK).await;

        // Bravo never noticed: same open stream, same login.
        let quiet = tokio::time::timeout(Duration::from_millis(200), async {
            while let Some(item) = bravo.next().await {
                item.unwrap();
            }
        });
        assert!(quiet.await.is_err(), "bravo's stream must stay open");
        json_response(&app, signed_in("bravo", &bravo_token, "/api/auth/status")).await;

        // A changed entry applies without a restart, and the login survives it.
        let mut bigger = Fixture::entry("bravo");
        bigger["stored_bytes_ceiling"] = json!(8192);
        fixture.manifest(vec![bigger]).unwrap();
        becomes(&app, "carol", StatusCode::MISDIRECTED_REQUEST).await;
        json_response(&app, signed_in("bravo", &bravo_token, "/api/auth/status")).await;
        let state = host.manager.loaded()[0].app_state();
        assert_eq!(state.stored_bytes_ceiling, 8192);

        host.drain().await;
        follower.await.unwrap();
        host.manager.shutdown_all();
    }

    #[test]
    fn existing_single_file_and_split_catalogs_keep_their_paths() {
        let fixture = Fixture::new();
        for account in ["alpha", "bravo"] {
            fs::write(fixture.root.join(account).join("longhouse.db"), []).unwrap();
        }
        fs::write(fixture.root.join("bravo/longhouse-live.db"), []).unwrap();
        let host = fixture.host();
        for (name, filename) in [("alpha", "longhouse.db"), ("bravo", "longhouse-live.db")] {
            let entry = host.tenants.read()[&format!("{name}.example.org")].clone();
            let cfg = entry
                .config(&host.root, &host.control, host.manager.host())
                .unwrap();
            let CatalogConfig::InProcess { database_path, .. } = &cfg.catalog else {
                panic!("expected in-process catalog")
            };
            assert_eq!(database_path, &cfg.data_dir.join(filename));
        }
    }

    #[test]
    fn reject_aliased_paths_and_credentials() {
        let fixture = Fixture::new();
        for (field, value) in [
            ("host", "alpha.example.org"),
            ("instance_id", "alpha"),
            ("subdomain", ".."),
        ] {
            let mut b = Fixture::entry("bravo");
            b[field] = json!(value);
            assert!(fixture.manifest(vec![Fixture::entry("alpha"), b]).is_err());
        }
        let a = Fixture::entry("alpha");
        let mut b = Fixture::entry("bravo");
        b["internal_api_secret"] = a["jwt_secret"].clone();
        assert!(fixture.manifest(vec![a, b]).is_err());
        #[cfg(unix)]
        {
            let root = fixture.root.canonicalize().unwrap();
            let real = root.join("alpha/longhouse-live.db");
            fs::write(&real, []).unwrap();
            let bravo = root.join("bravo");
            std::os::unix::fs::symlink(&real, bravo.join("longhouse-live.db")).unwrap();
            assert!(validate_dir(&bravo).is_err());
            let alias = root.join("other");
            std::os::unix::fs::symlink(root.join("alpha"), &alias).unwrap();
            assert!(validate_dir(&alias).is_err());
            fs::hard_link(&real, root.join("alias.db")).unwrap();
            assert!(validate_dir(&root.join("alpha")).is_err());
        }
    }
}
