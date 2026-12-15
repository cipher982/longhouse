//! Tenant-scoped background projectors, push delivery worker, render maintenance,
//! title reconciler, storage telemetry, IO ledger, and speed/event-loop telemetry.
//!
//! Architectural invariants:
//! - **Tenant-scoped lifecycle & clean drop:** every background task is owned by a
//!   `TenantContext` via `state.lifecycle.cancel` (`TenantCancel`) and holds an RAII
//!   [`TaskCountGuard`]. Every sleep, channel recv, RPC, HTTP call, and blocking
//!   hand-off races against `cancel.cancelled()`, ensuring dropping a `TenantContext`
//!   terminates every background task promptly with zero leaked tasks and zero `Arc`
//!   drop cycles.
//! - **Typed startup config:** environment variables are resolved ONCE inside
//!   [`ProjectorsConfig::from_env`]. No background loop or runtime handler reads
//!   `std::env::var`.
//! - **Zero process-global mutable tenant state:** all runtime projector metrics,
//!   push logs, speed ring buffers, title health snapshots, storage telemetry
//!   snapshots, IO ledger samples, and APNs provider JWT caches live inside
//!   per-tenant [`ProjectorsRuntimeState`] (owned by `AppState` as
//!   `pub projectors: Arc<projectors::ProjectorsRuntimeState>`).
//! - **Bounded queues & ring buffers:** every queue, push ring, latency buffer,
//!   exemplar heap, backoff map, and batch size enforces an explicit hard cap.
//! - **Non-blocking async:** all filesystem traversal, object reads/writes/deletes,
//!   zstd work, PEM parsing, and spool IO run inside `tokio::task::spawn_blocking`.

#![allow(dead_code)]

mod apns;
mod config;
mod embeddings;
mod render_reclaim;
mod render_shadow;
mod search_v2;
mod semantic_v2;
mod spawn;
mod state;
mod telemetry;
mod titles;

#[cfg(test)]
pub(crate) mod tests;

#[allow(unused_imports)]
pub use apns::*;
pub use config::*;
#[allow(unused_imports)]
pub use embeddings::*;
pub use render_reclaim::*;
pub use render_shadow::*;
#[allow(unused_imports)]
pub use search_v2::*;
#[allow(unused_imports)]
pub use semantic_v2::*;
pub use spawn::*;
pub use state::*;
#[allow(unused_imports)]
pub use telemetry::*;
#[allow(unused_imports)]
pub use titles::*;

use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use chrono::Utc;
use longhouse_catalog_core::writer_policy::EMBEDDING_PROJECTOR_ID;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::context::TenantCancel;
use crate::transcript_render::{RenderObjectSpec, RenderRecord};
use crate::AppState;

// ---------------------------------------------------------------------------
// Shared protocol & bounding constants
// ---------------------------------------------------------------------------

pub const SEARCH_PROJECTOR_ID: &str = "search-v2";
pub const SEMANTIC_PROJECTOR_ID: &str = "semantic-v2";
pub const DEFAULT_EMBEDDING_PROJECTOR_ID: &str = EMBEDDING_PROJECTOR_ID;

pub const APNS_QUEUE_CAPACITY: usize = 256;
pub const PUSH_RING_SESSIONS: usize = 512;
pub const PUSH_RING_PER_SESSION: usize = 20;

const STORE_BINDING_RECHECK_SECS: u64 = 60;
const RENDER_RECLAIM_MARKER_FILE: &str = ".render-reclaim.json";
const MAX_TITLE_QUEUE_ENTRIES: usize = 1_024;
const PREVIEW_MAX_CHARS: usize = 2_000;
const MAX_LATENCY_SAMPLES_PER_ROUTE: usize = 2_048;

// ---------------------------------------------------------------------------
// Cancellation helper & Store binding cache
// ---------------------------------------------------------------------------

async fn cancel_sleep(cancel: &TenantCancel, duration: Duration) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    if duration.is_zero() {
        tokio::task::yield_now().await;
        return cancel.is_cancelled();
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

async fn race_cancel<F, T>(cancel: &TenantCancel, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    if cancel.is_cancelled() {
        return None;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = fut => Some(res),
    }
}

#[derive(Debug, Default, Clone)]
pub struct StoreBindingCache {
    bound_store_id: Option<String>,
    checked_at: Option<Instant>,
}

impl StoreBindingCache {
    pub fn invalidate(&mut self) {
        self.checked_at = None;
    }
}

async fn ensure_store_binding(
    state: &AppState,
    projector: &str,
    cache: &mut StoreBindingCache,
) -> Result<bool> {
    if cache.bound_store_id.is_some()
        && cache
            .checked_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(STORE_BINDING_RECHECK_SECS))
    {
        return Ok(true);
    }
    let cancel = &state.lifecycle.cancel;
    let Some(ping_res) = race_cancel(cancel, state.search.call("search.ping.v2", json!({}))).await
    else {
        return Ok(false);
    };
    let ping = ping_res.map_err(|e| anyhow!("search.ping.v2 failed: {e}"))?;
    let store_id = require_uuid_str(ping.get("store_id"), "store_id")?;
    let schema_generation = ping
        .get("schema_generation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("searchd omitted schema_generation"))?
        .to_string();

    if cache.bound_store_id.as_deref() != Some(store_id.as_str()) {
        let Some(bind_res) = race_cancel(
            cancel,
            state.catalog.call(
                "projector.store.bind.v2",
                json!({
                    "projector": projector,
                    "store_id": store_id,
                    "schema_generation": schema_generation,
                    "observed_at": Utc::now().to_rfc3339(),
                }),
            ),
        )
        .await
        else {
            return Ok(false);
        };
        bind_res.map_err(|e| anyhow!("projector.store.bind.v2 failed: {e}"))?;
        cache.bound_store_id = Some(store_id);
    }
    cache.checked_at = Some(Instant::now());
    Ok(true)
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

fn parse_i64_or_str(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn require_uuid_str(val: Option<&Value>, field: &str) -> Result<String> {
    let raw = val
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("{field} must be a UUID string"))?;
    let parsed = Uuid::parse_str(raw).map_err(|_| anyhow!("{field} is not a valid UUID"))?;
    let canonical = parsed.hyphenated().to_string();
    if canonical != raw {
        anyhow::bail!("{field} is not canonical UUID");
    }
    Ok(canonical)
}

fn render_order_key_json_array(spec: &RenderObjectSpec, rec: &RenderRecord) -> Value {
    json!([
        rec.order_time_us,
        spec.machine_id,
        spec.provider,
        spec.opaque_source_id,
        spec.source_epoch.to_string(),
        rec.source_position,
        rec.event_subordinal,
    ])
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn sorted_f64(iter: impl IntoIterator<Item = f64>) -> Vec<f64> {
    let mut v: Vec<f64> = iter.into_iter().filter(|x| x.is_finite()).collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v
}

fn percentile_ms(sorted: &[f64], q: f64, min_samples: usize) -> Option<f64> {
    if sorted.len() < min_samples || sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    Some(round2(sorted[idx.min(sorted.len() - 1)]))
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
