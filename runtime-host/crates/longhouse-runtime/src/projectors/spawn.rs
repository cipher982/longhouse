//! Tenant background task spawner (`spawn_tenant_projectors`) and loop runners.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalogd::events::{CatalogEventStream, CatalogTryRecv};
use serde_json::{json, Value};

use crate::context::TenantCancel;
use crate::AppState;

use super::apns::deliver_apns_push_once;
use super::config::ProjectorsConfig;
use super::embeddings::step_embeddings_v2_once;
use super::render_reclaim::step_render_reclaim_once;
use super::render_shadow::step_render_shadow_once;
use super::search_v2::step_search_v2_once;
use super::semantic_v2::step_semantic_v2_once;
use super::telemetry::{step_io_ledger_once, step_storage_telemetry_once};
use super::titles::step_storage_titles_once;
use super::{cancel_sleep, race_cancel, StoreBindingCache, RENDER_RECLAIM_MARKER_FILE};

// ---------------------------------------------------------------------------
// 9. Tenant Background Task Spawner (`spawn_tenant_projectors`)
// ---------------------------------------------------------------------------

const PROJECTOR_IDLE_BACKOFF_MAX: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Cancelled,
    CatalogEvent,
    Timeout,
}

/// Wait for `duration` while racing against tenant cancellation and in-process
/// catalog commit notifications.
///
/// Wakes immediately (<1ms) when a catalog mutation commits or lags, draining any
/// queued events so the caller runs one fresh projection pass without busy-looping.
async fn cancel_or_catalog_wait(
    cancel: &TenantCancel,
    bus_rx: Option<&mut CatalogEventStream>,
    duration: Duration,
) -> WaitOutcome {
    if cancel.is_cancelled() {
        return WaitOutcome::Cancelled;
    }
    if duration.is_zero() {
        tokio::task::yield_now().await;
        return if cancel.is_cancelled() {
            WaitOutcome::Cancelled
        } else {
            WaitOutcome::Timeout
        };
    }
    match bus_rx {
        Some(rx) => {
            let mut saw_event = false;
            loop {
                match rx.try_recv() {
                    CatalogTryRecv::Item(_) => saw_event = true,
                    CatalogTryRecv::Empty | CatalogTryRecv::Closed => break,
                }
            }
            if saw_event {
                return WaitOutcome::CatalogEvent;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => WaitOutcome::Cancelled,
                maybe_item = rx.recv() => {
                    match maybe_item {
                        Some(_) => {
                            while matches!(rx.try_recv(), CatalogTryRecv::Item(_)) {}
                            WaitOutcome::CatalogEvent
                        }
                        None => {
                            if cancel_sleep(cancel, duration).await {
                                WaitOutcome::Cancelled
                            } else {
                                WaitOutcome::Timeout
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(duration) => WaitOutcome::Timeout,
            }
        }
        None => {
            if cancel_sleep(cancel, duration).await {
                WaitOutcome::Cancelled
            } else {
                WaitOutcome::Timeout
            }
        }
    }
}

/// Start all applicable background projector, reconciler, push, telemetry, and
/// speed-ledger loops owned by this tenant.
///
/// Every spawned task is owned by `state.lifecycle.tasks` (`TenantTasks`), holds an
/// RAII [`TaskCountGuard`] constructed synchronously before spawn, and exits promptly
/// when `state.lifecycle.cancel` fires.
pub fn spawn_tenant_projectors(state: AppState) {
    let cfg = state.projectors.config().clone();
    spawn_tenant_projectors_with_config(state, cfg);
}

/// Start tenant background loops using an explicit [`ProjectorsConfig`] override
/// (useful for deterministic multi-tenant lifecycle tests).
pub fn spawn_tenant_projectors_with_config(state: AppState, cfg: ProjectorsConfig) {
    let idle_poll = Duration::from_millis(cfg.idle_poll_ms.max(10));
    let max_idle_wait = idle_poll.max(PROJECTOR_IDLE_BACKOFF_MAX);

    // 1. Search v2 projector loop (event-driven + exponential idle backoff)
    if cfg.search_projector_enabled && state.search.is_enabled() {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            let mut binding = StoreBindingCache::default();
            let mut bus_rx = st.catalog.subscribe_events();
            let mut current_wait = idle_poll;
            while !cancel.is_cancelled() {
                if st.ingest.budget.pause_derived(st.stored_bytes_ceiling) {
                    if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                        break;
                    }
                    continue;
                }
                if let Some(rx) = bus_rx.as_mut() {
                    while matches!(rx.try_recv(), CatalogTryRecv::Item(_)) {}
                }
                match step_search_v2_once(&st, &mut binding, 4).await {
                    Ok(claimed) => {
                        if claimed > 0 {
                            current_wait = idle_poll;
                            if cancel_sleep(&cancel, Duration::ZERO).await {
                                break;
                            }
                        } else {
                            match cancel_or_catalog_wait(&cancel, bus_rx.as_mut(), current_wait)
                                .await
                            {
                                WaitOutcome::Cancelled => break,
                                WaitOutcome::CatalogEvent => {
                                    current_wait = idle_poll;
                                }
                                WaitOutcome::Timeout => {
                                    current_wait =
                                        current_wait.saturating_mul(2).min(max_idle_wait);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            tenant = %st.lifecycle.tenant_id,
                            error = %err,
                            "search-v2 projector tick failed"
                        );
                        if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 2. Semantic v2 projector loop (event-driven + exponential idle backoff)
    if cfg.semantic_projector_enabled {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            let mut bus_rx = st.catalog.subscribe_events();
            let mut current_wait = idle_poll;
            while !cancel.is_cancelled() {
                if st.ingest.budget.pause_derived(st.stored_bytes_ceiling) {
                    if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                        break;
                    }
                    continue;
                }
                if let Some(rx) = bus_rx.as_mut() {
                    while matches!(rx.try_recv(), CatalogTryRecv::Item(_)) {}
                }
                match step_semantic_v2_once(&st, 4).await {
                    Ok(claimed) => {
                        if claimed > 0 {
                            current_wait = idle_poll;
                            if cancel_sleep(&cancel, Duration::ZERO).await {
                                break;
                            }
                        } else {
                            match cancel_or_catalog_wait(&cancel, bus_rx.as_mut(), current_wait)
                                .await
                            {
                                WaitOutcome::Cancelled => break,
                                WaitOutcome::CatalogEvent => {
                                    current_wait = idle_poll;
                                }
                                WaitOutcome::Timeout => {
                                    current_wait =
                                        current_wait.saturating_mul(2).min(max_idle_wait);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            tenant = %st.lifecycle.tenant_id,
                            error = %err,
                            "semantic-v2 projector tick failed"
                        );
                        if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3. Embeddings v2 projector loop (event-driven + exponential idle backoff)
    if !cfg.embeddings_projector_disabled
        && state.search.is_enabled()
        && state.host.embedder.is_configured()
    {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let batch = cfg.embedding_claim_batch;
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            let mut binding = StoreBindingCache::default();
            let mut bus_rx = st.catalog.subscribe_events();
            let mut current_wait = idle_poll;
            while !cancel.is_cancelled() {
                if st.ingest.budget.pause_derived(st.stored_bytes_ceiling) {
                    if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                        break;
                    }
                    continue;
                }
                if let Some(rx) = bus_rx.as_mut() {
                    while matches!(rx.try_recv(), CatalogTryRecv::Item(_)) {}
                }
                match step_embeddings_v2_once(&st, &mut binding, batch).await {
                    Ok(claimed) => {
                        if claimed > 0 {
                            current_wait = idle_poll;
                            if cancel_sleep(&cancel, Duration::ZERO).await {
                                break;
                            }
                        } else {
                            match cancel_or_catalog_wait(&cancel, bus_rx.as_mut(), current_wait)
                                .await
                            {
                                WaitOutcome::Cancelled => break,
                                WaitOutcome::CatalogEvent => {
                                    current_wait = idle_poll;
                                }
                                WaitOutcome::Timeout => {
                                    current_wait =
                                        current_wait.saturating_mul(2).min(max_idle_wait);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            tenant = %st.lifecycle.tenant_id,
                            error = %err,
                            "embeddings-v2 projector tick failed"
                        );
                        if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 4. Render shadow loop
    if cfg.render_shadow_enabled && state.host.normalizer.is_available() {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let boot_quiet = Duration::from_secs(cfg.render_shadow_boot_quiet_secs);
        let idle_wait = Duration::from_secs(cfg.render_shadow_idle_secs.max(1));
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            if cancel_sleep(&cancel, boot_quiet).await {
                return;
            }
            let mut backoff: HashMap<String, Instant> = HashMap::new();
            while !cancel.is_cancelled() {
                if st.ingest.budget.pause_derived(st.stored_bytes_ceiling) {
                    if cancel_sleep(&cancel, Duration::from_secs(1)).await {
                        break;
                    }
                    continue;
                }
                let wait = match step_render_shadow_once(&st, &mut backoff).await {
                    Ok(n) if n > 0 => Duration::from_secs(2),
                    Ok(_) => idle_wait,
                    Err(err) => {
                        tracing::debug!(
                            tenant = %st.lifecycle.tenant_id,
                            error = %err,
                            "render shadow tick failed"
                        );
                        idle_wait
                    }
                };
                // Ingest wakes the loop for a session the timeline does not serve yet.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = st.projectors.shadow_wake.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        });
    }

    // 5. Render reclaim loop
    if cfg.render_reclaim_enabled {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let start_delay = Duration::from_secs(cfg.render_reclaim_start_delay_secs);
        let check_interval = Duration::from_secs(cfg.render_reclaim_check_secs.max(1));
        let reclaim_interval = ChronoDuration::seconds(cfg.render_reclaim_interval_secs as i64);
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            if cancel_sleep(&cancel, start_delay).await {
                return;
            }
            while !cancel.is_cancelled() {
                let marker_root = st.objects_root.clone();
                let due = match race_cancel(
                    &cancel,
                    tokio::task::spawn_blocking(move || read_last_reclaim_time(&marker_root)),
                )
                .await
                {
                    None => break,
                    Some(Ok(Some(last))) => Utc::now() - last >= reclaim_interval,
                    Some(_) => true,
                };
                if due {
                    if let Err(err) = step_render_reclaim_once(&st).await {
                        tracing::warn!(
                            tenant = %st.lifecycle.tenant_id,
                            error = %err,
                            "render reclaim pass failed"
                        );
                    }
                }
                if cancel_sleep(&cancel, check_interval).await {
                    break;
                }
            }
        });
    }

    // 6. Storage session titles reconciler loop
    if cfg.titles_reconciler_enabled {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let idle_secs = Duration::from_secs(cfg.title_reconcile_idle_secs.max(1));
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            while !cancel.is_cancelled() {
                if let Err(err) = step_storage_titles_once(&st).await {
                    tracing::debug!(
                        tenant = %st.lifecycle.tenant_id,
                        error = %err,
                        "storage title reconciler tick failed"
                    );
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = st.projectors.title_wake.notified() => {
                        if cancel_sleep(&cancel, Duration::from_millis(250)).await {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(idle_secs) => {}
                }
            }
        });
    }

    // 7. APNs push delivery worker (consumes tenant's bounded mpsc receiver)
    let maybe_rx = state
        .projectors
        .apns_rx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(mut rx) = maybe_rx {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    maybe_req = rx.recv() => {
                        match maybe_req {
                            Some(req) => {
                                let _ = deliver_apns_push_once(&st, &req).await;
                            }
                            None => break,
                        }
                    }
                }
            }
        });
    }

    // 8. Storage telemetry snapshot loop
    if cfg.storage_telemetry_enabled || state.stored_bytes_ceiling != 0 {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let interval = Duration::from_secs(cfg.storage_telemetry_interval_secs.max(1));
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            while !cancel.is_cancelled() {
                let delay = match step_storage_telemetry_once(&st).await {
                    Ok(sample) if !sample.is_null() && sample["last_error"].is_null() => interval,
                    _ => interval.min(Duration::from_secs(30)),
                };
                if cancel_sleep(&cancel, delay).await {
                    break;
                }
            }
        });
    }

    // 9. IO ledger sampling loop
    if cfg.io_ledger_enabled {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let boot_quiet = Duration::from_secs(cfg.io_ledger_boot_quiet_secs);
        let interval = Duration::from_secs(cfg.io_ledger_interval_secs.max(10));
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            if cancel_sleep(&cancel, boot_quiet).await {
                return;
            }
            while !cancel.is_cancelled() {
                let _ = step_io_ledger_once(&st).await;
                if cancel_sleep(&cancel, interval).await {
                    break;
                }
            }
        });
    }

    // 10. Event-loop lag sampler & speed ledger writer-stats refresher
    if cfg.speed_ledger_enabled {
        let guard = state.projectors.acquire_task_guard();
        let st = state.clone();
        let lag_interval = Duration::from_millis(cfg.event_loop_lag_interval_ms.max(10));
        state.lifecycle.spawn_task(async move {
            let _guard = guard;
            let cancel = st.lifecycle.cancel.clone();
            let mut last_stats_refresh = Instant::now() - Duration::from_secs(60);
            while !cancel.is_cancelled() {
                let before = Instant::now();
                if cancel_sleep(&cancel, lag_interval).await {
                    break;
                }
                let elapsed = before.elapsed();
                let lag_ms = elapsed
                    .checked_sub(lag_interval)
                    .unwrap_or(Duration::ZERO)
                    .as_secs_f64()
                    * 1000.0;
                st.projectors.record_event_loop_lag_ms(lag_ms);

                if last_stats_refresh.elapsed() >= Duration::from_secs(30) {
                    last_stats_refresh = Instant::now();
                    if let Some(Ok(stats)) =
                        race_cancel(&cancel, st.catalog.call("writer.stats.v2", json!({}))).await
                    {
                        st.projectors.record_writer_stats(stats);
                    }
                }
            }
        });
    }
}

fn read_last_reclaim_time(objects_root: &Path) -> Option<DateTime<Utc>> {
    let raw = fs::read_to_string(objects_root.join(RENDER_RECLAIM_MARKER_FILE)).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let finished = val.get("finished_at")?.as_str()?;
    DateTime::parse_from_rfc3339(finished)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}
