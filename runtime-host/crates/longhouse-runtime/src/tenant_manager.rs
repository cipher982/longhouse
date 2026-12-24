//! Multi-tenant lifecycle manager with single-flight async opening and idle TTL eviction.
//!
//! Architectural invariants:
//! - Opening a [`TenantContext`] (which acquires `flock`s and initializes SQLite) always runs
//!   inside `tokio::task::spawn_blocking`, never on a Tokio worker thread.
//! - Concurrent `get_or_open` calls for the same `tenant_id` coalesce behind a single
//!   `TenantSlot::Opening(Arc<Notify>)` flight; waiters wake without polling and never hang
//!   even if the opening task fails or is cancelled.
//! - Eviction refuses to tear down any tenant with `in_flight_count() > 0` and always invokes
//!   [`TenantContext::shutdown`] outside the manager lock so writer-thread joins never stall
//!   unrelated tenants.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::context::{HostContext, TenantConfig, TenantContext};

enum TenantSlot {
    Opening(Arc<Notify>),
    Active(Arc<TenantContext>),
}

/// Cleanup guard ensuring an `Opening` slot is removed and waiters are woken if the
/// opening task returns an error or is cancelled mid-flight.
struct OpeningGuard {
    tenants: Arc<Mutex<HashMap<String, TenantSlot>>>,
    tenant_id: String,
    notify: Arc<Notify>,
}

impl OpeningGuard {
    fn publish(self, tenant: TenantContext) -> Result<Arc<TenantContext>> {
        let mut map = self.tenants.lock();
        if !matches!(
            map.get(&self.tenant_id),
            Some(TenantSlot::Opening(cur)) if Arc::ptr_eq(cur, &self.notify)
        ) {
            return Err(anyhow!("tenant opening interrupted by shutdown"));
        }
        let tenant = Arc::new(tenant);
        tenant.lifecycle().touch_activity();
        map.insert(
            self.tenant_id.clone(),
            TenantSlot::Active(Arc::clone(&tenant)),
        );
        Ok(tenant)
    }
}

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        let mut map = self.tenants.lock();
        if matches!(
            map.get(&self.tenant_id),
            Some(TenantSlot::Opening(cur)) if Arc::ptr_eq(cur, &self.notify)
        ) {
            map.remove(&self.tenant_id);
        }
        drop(map);
        self.notify.notify_waiters();
    }
}

/// Process-wide registry managing active [`TenantContext`] instances sharing one [`HostContext`].
pub struct TenantManager {
    host: Arc<HostContext>,
    tenants: Arc<Mutex<HashMap<String, TenantSlot>>>,
}

impl TenantManager {
    pub fn new(host: Arc<HostContext>) -> Self {
        Self {
            host,
            tenants: Arc::default(),
        }
    }

    pub fn host(&self) -> &Arc<HostContext> {
        &self.host
    }

    /// Return an active [`TenantContext`] or open it once on a blocking thread with
    /// single-flight deduplication across concurrent callers.
    pub async fn get_or_open<F>(
        &self,
        tenant_id: &str,
        make_config: F,
    ) -> Result<Arc<TenantContext>>
    where
        F: FnOnce() -> Result<TenantConfig> + Send + 'static,
    {
        let mut make_config = Some(make_config);

        loop {
            let maybe_wait_or_open = {
                let mut map = self.tenants.lock();
                match map.get(tenant_id) {
                    Some(TenantSlot::Active(tenant)) => {
                        tenant.lifecycle().touch_activity();
                        return Ok(Arc::clone(tenant));
                    }
                    Some(TenantSlot::Opening(notify)) => Err(Arc::clone(notify)),
                    None => {
                        let notify = Arc::new(Notify::new());
                        map.insert(
                            tenant_id.to_string(),
                            TenantSlot::Opening(Arc::clone(&notify)),
                        );
                        Ok(notify)
                    }
                }
            };

            match maybe_wait_or_open {
                Err(notify) => self.wait_for_slot(tenant_id, &notify).await,
                Ok(notify) => {
                    let guard = OpeningGuard {
                        tenants: Arc::clone(&self.tenants),
                        tenant_id: tenant_id.to_string(),
                        notify,
                    };
                    let host = Arc::clone(&self.host);
                    let cfg_fn = make_config
                        .take()
                        .expect("make_config must only be consumed once");

                    // A disconnected caller drops the JoinHandle but cannot
                    // stop SQLite startup. The blocking task owns the slot
                    // until it publishes the tenant or finishes unwinding.
                    return tokio::task::spawn_blocking(move || {
                        let cfg = cfg_fn()?;
                        guard.publish(TenantContext::open(host, cfg)?)
                    })
                    .await
                    .map_err(|e| anyhow!("tenant open task panicked or was cancelled: {e}"))?;
                }
            }
        }
    }

    /// Wait until the open or close that owns this slot is over.
    async fn wait_for_slot(&self, tenant_id: &str, notify: &Arc<Notify>) {
        // Register before re-checking the slot to eliminate any lost-wakeup race.
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let still_owned = {
            let map = self.tenants.lock();
            matches!(
                map.get(tenant_id),
                Some(TenantSlot::Opening(cur)) if Arc::ptr_eq(cur, notify)
            )
        };
        if still_owned {
            notified.await;
        }
    }

    /// Close one tenant now, whatever it is doing: end its streams and requests, then
    /// release its databases. Returns once it is closed; a concurrent open waits.
    pub async fn close(&self, tenant_id: &str) {
        let (guard, tenant) = loop {
            let opening = {
                let mut map = self.tenants.lock();
                match map.remove(tenant_id) {
                    None => return,
                    Some(TenantSlot::Active(tenant)) => {
                        let notify = Arc::new(Notify::new());
                        map.insert(
                            tenant_id.to_string(),
                            TenantSlot::Opening(Arc::clone(&notify)),
                        );
                        let guard = OpeningGuard {
                            tenants: Arc::clone(&self.tenants),
                            tenant_id: tenant_id.to_string(),
                            notify,
                        };
                        break (guard, tenant);
                    }
                    Some(TenantSlot::Opening(notify)) => {
                        map.insert(
                            tenant_id.to_string(),
                            TenantSlot::Opening(Arc::clone(&notify)),
                        );
                        notify
                    }
                }
            };
            self.wait_for_slot(tenant_id, &opening).await;
        };
        tenant.begin_drain().await;
        tenant.shutdown_and_join(Duration::from_secs(5)).await;
        let _ = tokio::task::spawn_blocking(move || drop(tenant)).await;
        drop(guard);
    }

    /// True while the tenant is open, opening or closing.
    pub fn holds(&self, tenant_id: &str) -> bool {
        self.tenants.lock().contains_key(tenant_id)
    }

    /// Evict every loaded tenant with zero in-flight operations and `idle_duration() >= idle_ttl`.
    ///
    /// Shuts down each evicted tenant outside the manager mutex and returns their IDs.
    pub async fn evict_idle(&self, idle_ttl: Duration) -> Vec<String> {
        let victims = {
            let mut map = self.tenants.lock();
            let victim_ids: Vec<String> = map
                .iter()
                .filter_map(|(id, slot)| match slot {
                    TenantSlot::Active(tenant) => {
                        let lc = tenant.lifecycle();
                        // A caller gets an Arc under this mutex before its request guard exists.
                        if Arc::strong_count(tenant) == 1
                            && lc.in_flight_count() == 0
                            && lc.idle_duration() >= idle_ttl
                        {
                            Some(id.clone())
                        } else {
                            None
                        }
                    }
                    TenantSlot::Opening(_) => None,
                })
                .collect();

            let mut removed = Vec::with_capacity(victim_ids.len());
            for id in victim_ids {
                if let Some(TenantSlot::Active(tenant)) = map.remove(&id) {
                    // Readers racing eviction must wait for SQLite to release its
                    // locks before reopening the same database.
                    let notify = Arc::new(Notify::new());
                    map.insert(id.clone(), TenantSlot::Opening(Arc::clone(&notify)));
                    let guard = OpeningGuard {
                        tenants: Arc::clone(&self.tenants),
                        tenant_id: id,
                        notify,
                    };
                    removed.push((guard, tenant));
                }
            }
            removed
        };

        futures_util::future::join_all(victims.into_iter().map(|(guard, tenant)| async move {
            // Projectors hold catalog/search handles. Aborting without waiting for
            // their futures to drop leaves database locks held during reopen.
            tenant.lifecycle().cancel.cancel();
            tenant
                .lifecycle()
                .tasks
                .shutdown_and_join(Duration::from_secs(2))
                .await;
            let _ = tokio::task::spawn_blocking(move || drop(tenant)).await;
            guard.tenant_id.clone()
        }))
        .await
    }

    pub fn loaded(&self) -> Vec<Arc<TenantContext>> {
        self.tenants
            .lock()
            .values()
            .filter_map(|slot| match slot {
                TenantSlot::Active(t) => Some(Arc::clone(t)),
                TenantSlot::Opening(_) => None,
            })
            .collect()
    }

    /// Number of currently active (opened) tenants.
    #[cfg(test)]
    pub fn active_count(&self) -> usize {
        self.tenants
            .lock()
            .values()
            .filter(|slot| matches!(slot, TenantSlot::Active(_)))
            .count()
    }

    /// Shut down and remove every managed tenant.
    pub fn shutdown_all(&self) {
        let slots: Vec<TenantSlot> = {
            let mut map = self.tenants.lock();
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            match slot {
                TenantSlot::Opening(notify) => notify.notify_waiters(),
                TenantSlot::Active(tenant) => {
                    tenant.shutdown();
                    drop(tenant);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Method, Request, StatusCode};
    use serde_json::{json, Value};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    use crate::auth::AuthConfig;
    use crate::context::{CatalogConfig, HostContextConfig, SearchConfig};
    use crate::embedder::EmbedderConfig;
    use crate::normalizer_pool::NormalizerPoolConfig;
    use crate::projectors::ProjectorsConfig;
    use crate::routes_auth::AuthRuntimeConfig;
    use crate::routes_frontend::FrontendConfig;
    use crate::routes_health::BuildInfo;
    use crate::routes_storage::StorageConfig;
    use crate::routes_streams::ClientWsHubConfig;
    use crate::routes_utility::UtilityConfig;

    fn make_test_host() -> Arc<HostContext> {
        Arc::new(
            HostContext::new(HostContextConfig {
                build_info: BuildInfo {
                    version: "0.2.0-test".to_string(),
                    commit: "12345678".to_string(),
                    commit_short: "12345678".to_string(),
                    dirty: false,
                    built_at: "2026-12-14T12:00:00Z".to_string(),
                    channel: "dev".to_string(),
                },
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: NormalizerPoolConfig::default(),
                embedder: EmbedderConfig::default(),
            })
            .unwrap(),
        )
    }

    fn make_tenant_config(root: &Path, tenant_id: &str) -> TenantConfig {
        let dir = root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        std::fs::create_dir_all(&objects_root).unwrap();
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = dir.join("live.db");
        let search_db_path = dir.join("search.db");
        TenantConfig {
            shares_process: false,
            tenant_id: tenant_id.to_string(),
            stored_bytes_ceiling: 0,
            catalog: CatalogConfig::InProcess {
                database_path: db_path,
                runtime_boot_id: Some(format!("boot-{tenant_id}")),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::InProcess {
                database_path: search_db_path,
                objects_root: objects_root.clone(),
                e2e_reset_enabled: false,
            },
            objects_root,
            data_dir,
            auth: AuthConfig {
                auth_disabled: true,
                jwt_secret: Some(format!("jwt-secret-{tenant_id}-0123456789")),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            auth_runtime: AuthRuntimeConfig::default(),
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some(format!("internal-{tenant_id}-secret")),
            public_origin_configured: false,
            projectors: ProjectorsConfig::default(),
            utility: UtilityConfig::default(),
            frontend: FrontendConfig::default(),
            storage: StorageConfig::default(),
            client_ws_hub: ClientWsHubConfig::default(),
        }
    }

    fn seed_overlapping_session(
        db_path: &Path,
        session_id: &str,
        project: &str,
        cwd: &str,
        email: &str,
    ) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let now = chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S.000000")
            .to_string();
        let thread_id = uuid::Uuid::new_v4().hyphenated().to_string();
        let run_id = uuid::Uuid::new_v4().hyphenated().to_string();
        conn.execute(
            "INSERT OR REPLACE INTO users (id, email, is_active, created_at) VALUES (1, ?1, 1, ?2)",
            rusqlite::params![email, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions \
             (session_id, tenant_id, owner_id, provider, machine_id, environment, project, cwd, \
              render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
             VALUES (?1, 'default', '1', 'claude', 'dev-a', 'production', ?2, ?3, 'ready', 1, ?4, ?4, 1, ?4, ?4)",
            rusqlite::params![session_id, project, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_catalog \
             (session_id, provider, environment, device_id, project, cwd, primary_thread_id, origin_kind, \
              user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) \
             VALUES (?1, 'claude', 'production', 'dev-a', ?2, ?3, ?4, 'managed', 1, ?5, ?5, ?5, 0)",
            rusqlite::params![session_id, project, cwd, thread_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_timeline_cards \
             (session_id, provider, environment, device_id, project, cwd, parser_revision, \
              user_messages, started_at, last_activity_at, updated_at) \
             VALUES (?1, 'claude', 'production', 'dev-a', ?2, ?3, 'v1', 1, ?4, ?4, ?4)",
            rusqlite::params![session_id, project, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_sessions \
             (session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) \
             VALUES (?1, '1', 'claude', 'dev-a', 'running', ?2, ?2, ?2)",
            rusqlite::params![session_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_threads \
             (id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) \
             VALUES (?1, ?2, 'claude', 'dev-a', ?3, 1, ?4, ?4)",
            rusqlite::params![thread_id, session_id, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, 'claude', 'dev-a', ?3, 'managed', ?4)",
            rusqlite::params![run_id, thread_id, cwd, now],
        )
        .unwrap();
    }

    async fn get_json(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
        (status, body)
    }

    #[tokio::test]
    async fn disconnect_does_not_release_the_slot_while_sqlite_is_opening() {
        let root = std::env::temp_dir().join(format!("tenant-disconnect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let manager = Arc::new(TenantManager::new(make_test_host()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let first = tokio::spawn({
            let manager = manager.clone();
            let root = root.clone();
            async move {
                manager
                    .get_or_open("tenant", move || {
                        entered.send(()).unwrap();
                        paused.recv_timeout(Duration::from_secs(5))?;
                        Ok(make_tenant_config(&root, "tenant"))
                    })
                    .await
            }
        });
        started.await.unwrap();
        first.abort();
        assert!(first.await.is_err());
        resume.send(()).unwrap();
        let tenant = tokio::time::timeout(
            Duration::from_secs(5),
            manager.get_or_open("tenant", || Err(anyhow!("duplicate tenant open"))),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(tenant.lifecycle().tenant_id, "tenant");
        drop(tenant);
        manager.shutdown_all();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn concurrent_get_or_open_is_single_flight_and_cleans_up_on_error() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-tm-singleflight-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_root).unwrap();

        let manager = Arc::new(TenantManager::new(make_test_host()));
        let open_count = Arc::new(AtomicUsize::new(0));

        // 8 concurrent callers for the same tenant must execute open exactly once.
        let mut handles = Vec::new();
        for _ in 0..8 {
            let mgr = Arc::clone(&manager);
            let root = tmp_root.clone();
            let counter = Arc::clone(&open_count);
            handles.push(tokio::spawn(async move {
                mgr.get_or_open("tenant-sf", move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(40));
                    Ok(make_tenant_config(&root, "tenant-sf"))
                })
                .await
            }));
        }

        let mut results = Vec::new();
        for h in handles {
            results.push(h.await.unwrap().expect("get_or_open must succeed"));
        }

        assert_eq!(
            open_count.load(Ordering::SeqCst),
            1,
            "single-flight open must run make_config/open exactly once"
        );
        assert_eq!(manager.active_count(), 1);
        for ctx in &results[1..] {
            assert!(
                Arc::ptr_eq(&results[0], ctx),
                "all concurrent callers must receive the exact same Arc<TenantContext>"
            );
        }

        // Verify a failed open removes the Opening slot and wakes concurrent waiters cleanly.
        let fail_mgr = Arc::clone(&manager);
        let fail_a = tokio::spawn({
            let mgr = Arc::clone(&fail_mgr);
            async move {
                mgr.get_or_open("tenant-fail", || {
                    std::thread::sleep(Duration::from_millis(30));
                    Err(anyhow!("simulated config error"))
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        let fail_b = tokio::spawn({
            let mgr = Arc::clone(&fail_mgr);
            let root = tmp_root.clone();
            async move {
                mgr.get_or_open("tenant-fail", move || {
                    Ok(make_tenant_config(&root, "tenant-fail"))
                })
                .await
            }
        });

        assert!(fail_a.await.unwrap().is_err());
        let recovered = tokio::time::timeout(Duration::from_secs(3), fail_b)
            .await
            .expect("waiter must wake after opener failure")
            .unwrap()
            .expect("subsequent open after failure must succeed");
        assert_eq!(recovered.lifecycle().tenant_id, "tenant-fail");
        assert_eq!(manager.active_count(), 2);

        drop(results);
        drop(recovered);
        manager.shutdown_all();
        assert_eq!(manager.active_count(), 0);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn two_tenants_in_flight_blocks_eviction_while_idle_evicts_and_reopens() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-tm-evict-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_root).unwrap();

        let host = make_test_host();
        let manager = TenantManager::new(Arc::clone(&host));
        let shared_session_id = "22222222-2222-4222-8222-222222222222";

        let root_a = tmp_root.clone();
        let tenant_a = manager
            .get_or_open("tenant-a", move || {
                Ok(make_tenant_config(&root_a, "tenant-a"))
            })
            .await
            .unwrap();
        let root_b = tmp_root.clone();
        let tenant_b = manager
            .get_or_open("tenant-b", move || {
                Ok(make_tenant_config(&root_b, "tenant-b"))
            })
            .await
            .unwrap();
        assert_eq!(manager.active_count(), 2);

        seed_overlapping_session(
            &tmp_root.join("tenant-a").join("live.db"),
            shared_session_id,
            "proj-a",
            "/repo/a",
            "a@test.local",
        );
        seed_overlapping_session(
            &tmp_root.join("tenant-b").join("live.db"),
            shared_session_id,
            "proj-b",
            "/repo/b",
            "b@test.local",
        );

        // Both serve concurrently with overlapping local IDs.
        {
            let router_a = crate::build_router(tenant_a.app_state(), false);
            let router_b = crate::build_router(tenant_b.app_state(), false);
            let (sa, ba) = get_json(&router_a, "/api/timeline/sessions").await;
            let (sb, bb) = get_json(&router_b, "/api/timeline/sessions").await;
            assert_eq!(sa, StatusCode::OK);
            assert_eq!(sb, StatusCode::OK);
            assert_eq!(ba["sessions"][0]["head"]["project"], "proj-a");
            assert_eq!(bb["sessions"][0]["head"]["project"], "proj-b");
        }

        // Hold an InFlightGuard on tenant A, drop local Arc to tenant B so B is dormant.
        let in_flight_a = tenant_a.lifecycle().acquire_in_flight();
        assert_eq!(tenant_a.lifecycle().in_flight_count(), 1);
        assert_eq!(tenant_b.lifecycle().in_flight_count(), 0);
        drop(tenant_b);

        tokio::time::sleep(Duration::from_millis(40)).await;

        // evict_idle must evict dormant B while keeping busy A alive.
        let evicted = manager.evict_idle(Duration::from_millis(20)).await;
        assert_eq!(evicted, vec!["tenant-b".to_string()]);
        assert_eq!(manager.active_count(), 1);

        // Tenant A keeps serving normally.
        {
            let router_a = crate::build_router(tenant_a.app_state(), false);
            let (sa, ba) = get_json(&router_a, "/api/timeline/sessions").await;
            assert_eq!(sa, StatusCode::OK);
            assert_eq!(ba["sessions"][0]["head"]["project"], "proj-a");
        }

        // Reopen tenant B on the exact same DB paths — proves flocks & SQLite threads were released.
        let root_b2 = tmp_root.clone();
        let tenant_b2 = manager
            .get_or_open("tenant-b", move || {
                Ok(make_tenant_config(&root_b2, "tenant-b"))
            })
            .await
            .unwrap();
        assert_eq!(manager.active_count(), 2);
        {
            let router_b2 = crate::build_router(tenant_b2.app_state(), false);
            let (sb2, bb2) = get_json(&router_b2, "/api/timeline/sessions").await;
            assert_eq!(sb2, StatusCode::OK);
            assert_eq!(bb2["sessions"][0]["head"]["project"], "proj-b");
        }

        // Host-wide metrics reflect all 4 timeline requests across both tenants.
        assert_eq!(host.metrics.rust_requests_total.load(Ordering::Relaxed), 4);

        // Release in-flight guard on A and drop local Arcs, then evict all idle tenants.
        drop(in_flight_a);
        assert_eq!(tenant_a.lifecycle().in_flight_count(), 0);
        drop(tenant_a);
        drop(tenant_b2);

        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut evicted_all = manager.evict_idle(Duration::from_millis(20)).await;
        evicted_all.sort();
        assert_eq!(
            evicted_all,
            vec!["tenant-a".to_string(), "tenant-b".to_string()]
        );
        assert_eq!(manager.active_count(), 0);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
