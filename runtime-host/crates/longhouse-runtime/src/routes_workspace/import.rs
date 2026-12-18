//! Machine import status endpoints and per-tenant `ImportRateTracker`.

use std::collections::HashMap;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use longhouse_core::state_projector::format_utc;
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::{bool_field, i64_field, json_err, str_field};
use crate::AppState;

use super::machines::derive_machine_health;
use super::{
    authorize_browser, DEFAULT_HEARTBEAT_STALE_SECS, IMPORT_RATE_MAX_SAMPLES,
    IMPORT_RATE_WINDOW_SECS,
};

/// Per-tenant bounded in-memory import rate tracker (replaces process-global static).
const IMPORT_RATE_MAX_KEYS: usize = 256;

#[derive(Default)]
pub struct ImportRateTracker {
    samples: Mutex<HashMap<(i64, String), Vec<(f64, i64)>>>,
}

impl ImportRateTracker {
    pub fn observe(
        &self,
        owner_id: i64,
        device_id: &str,
        reported_at: f64,
        shipped_bytes: i64,
    ) -> Option<f64> {
        let mut guard = self.samples.lock();
        let key = (owner_id, device_id.to_string());
        if !guard.contains_key(&key) && guard.len() >= IMPORT_RATE_MAX_KEYS {
            if let Some(evict_key) = guard
                .iter()
                .min_by(|a, b| {
                    let ta = a.1.last().map_or(f64::NEG_INFINITY, |&(t, _)| t);
                    let tb = b.1.last().map_or(f64::NEG_INFINITY, |&(t, _)| t);
                    ta.total_cmp(&tb)
                })
                .map(|(k, _)| k.clone())
            {
                guard.remove(&evict_key);
            }
        }
        let samples = guard.entry(key).or_default();
        if let Some(&(_, prev_bytes)) = samples.last() {
            if shipped_bytes < prev_bytes {
                samples.clear();
            }
        }
        if samples
            .last()
            .is_none_or(|&(prev_t, _)| reported_at > prev_t)
        {
            samples.push((reported_at, shipped_bytes));
            if samples.len() > IMPORT_RATE_MAX_SAMPLES {
                let drain = samples.len() - IMPORT_RATE_MAX_SAMPLES;
                samples.drain(0..drain);
            }
        }
        while samples.len() > 1 && (reported_at - samples[0].0) > IMPORT_RATE_WINDOW_SECS {
            samples.remove(0);
        }
        if samples.len() < 2 {
            return None;
        }
        let first = samples[0];
        let last = *samples.last()?;
        let span = last.0 - first.0;
        if span > 0.0 {
            Some((last.1 - first.1) as f64 / span)
        } else {
            None
        }
    }
}

/// First import is a visible, resumable state: a machine with tens of
/// thousands of past sessions (one owner had about 25,000, 8.5 GB) backfills for
/// hours, and the Machine Agent ships the newest seven days first so recent
/// sessions are usable at once. History counts as complete only when the
/// machine reports `current`. A machine that stopped reporting (`away`) reads
/// `waiting_for_machine` (asleep), never stuck or broken, and a backfilling
/// tenant reads healthy in machine health and deploy readiness. The rate comes
/// from successive heartbeats held in process memory (`ImportRateTracker`) and
/// refills within two reports after a restart.
fn map_import_state(history_state: &str, away: bool) -> &'static str {
    if history_state == "current" {
        return "current";
    }
    if history_state == "unavailable" || history_state.is_empty() {
        return "unknown";
    }
    if away {
        return "waiting_for_machine";
    }
    match history_state {
        "discovering" => "discovering",
        "inventory_ready" | "importing" => "running",
        "paused" => "paused",
        "backpressured" => "backpressured",
        "blocked_source" => "blocked",
        "offline" => "waiting_for_machine",
        _ => "unknown",
    }
}

async fn machines_import_status_impl(state: AppState, owner_id: i64) -> Response {
    let enrollments = match state
        .catalog
        .call(
            "machine.enrollment.list.v2",
            json!({"owner_id": owner_id, "include_tokenless": false}),
        )
        .await
    {
        Ok(v) => v
            .get("enrollments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd enrolled machines read failed: {err}"),
            );
        }
    };

    let name_by_device: HashMap<String, String> = enrollments
        .iter()
        .filter_map(|e| {
            let did = str_field(e, "device_id")?;
            let name = str_field(e, "machine_name")
                .or_else(|| str_field(e, "device_name"))
                .unwrap_or(did);
            Some((did.to_string(), name.to_string()))
        })
        .collect();

    let heartbeats_payload = match state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": owner_id,
                "device_id": Value::Null,
                "recent_after": Value::Null,
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd machine health read failed: {err}"),
            );
        }
    };

    let now = Utc::now();
    let mut machines = Vec::new();
    let mut any_active = false;

    for row in heartbeats_payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let h = derive_machine_health(row, DEFAULT_HEARTBEAT_STALE_SECS, now);
        let machine_name = name_by_device
            .get(&h.device_id)
            .cloned()
            .unwrap_or_else(|| h.device_id.clone());
        let hi = &h.history_import;
        let progress = hi.get("progress").filter(|v| v.is_object());
        let inventory = hi.get("inventory").filter(|v| v.is_object());

        let (sessions_found, sessions_shipped) = if let Some(provs) = progress
            .and_then(|p| p.get("providers"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let mut found_sum = 0_i64;
            let mut shipped_sum = 0_i64;
            for p in provs {
                let inv_c = i64_field(p, "inventory_source_count").unwrap_or(0);
                let trk_c = i64_field(p, "tracked_source_count").unwrap_or(0);
                let cmp_c = i64_field(p, "complete_source_count").unwrap_or(0);
                let denom = inv_c.max(trk_c);
                found_sum += denom;
                shipped_sum += cmp_c.min(denom);
            }
            (Some(found_sum), Some(shipped_sum))
        } else {
            (
                inventory.and_then(|inv| i64_field(inv, "source_count")),
                progress.map(|_| 0_i64),
            )
        };

        let shipped = progress.and_then(|p| i64_field(p, "acknowledged_source_bytes"));
        let remaining = progress.and_then(|p| i64_field(p, "remaining_source_bytes"));
        let total = match (shipped, remaining) {
            (Some(s), Some(r)) => Some(s + r),
            _ => None,
        };
        let mut rate = shipped.and_then(|s| {
            state.import_rate_tracker.observe(
                owner_id,
                &h.device_id,
                h.last_heartbeat_at.timestamp() as f64,
                s,
            )
        });
        let raw_hist_state = hi
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unavailable");
        let away = h.is_stale || h.is_offline;
        let import_state = map_import_state(raw_hist_state, away);
        if import_state != "running" {
            rate = None;
        }
        if matches!(
            import_state,
            "discovering"
                | "running"
                | "waiting_for_machine"
                | "paused"
                | "backpressured"
                | "blocked"
        ) {
            any_active = true;
        }
        let eta = match (rate, remaining) {
            (Some(r), Some(rem)) if r > 0.0 && rem > 0 => Some((rem as f64 / r) as i64),
            _ => None,
        };
        let raw_pct = match (shipped, total) {
            (Some(s), Some(t)) if t > 0 => Some(((1000.0 * s as f64 / t as f64).round()) / 10.0),
            _ => None,
        };
        let percent = if import_state == "current" {
            if total.is_some_and(|t| t > 0) {
                Some(100.0)
            } else {
                raw_pct
            }
        } else if raw_pct.is_some_and(|p| p >= 100.0) {
            Some(99.9)
        } else {
            raw_pct
        };
        let last_error = if matches!(import_state, "current" | "unknown") {
            None
        } else {
            progress
                .and_then(|p| {
                    str_field(p, "latest_block_message")
                        .or_else(|| str_field(p, "latest_block_kind"))
                })
                .map(String::from)
        };

        machines.push(json!({
            "device_id": h.device_id,
            "machine_name": machine_name,
            "state": import_state,
            "sessions_found": sessions_found,
            "sessions_shipped": sessions_shipped,
            "bytes_total": total,
            "bytes_shipped": shipped,
            "bytes_remaining": remaining,
            "percent": percent,
            "rate_bytes_per_second": rate.map(|r| (r * 10.0).round() / 10.0),
            "eta_seconds": eta,
            "last_error": last_error,
            "last_seen_at": format_utc(h.last_heartbeat_at),
            "report_age_seconds": h.heartbeat_age_seconds,
        }));
    }

    let indexing = state
        .search
        .call(
            "search.coverage.v2",
            json!({"owner_id": owner_id.to_string()}),
        )
        .await
        .ok()
        .map(|cov| {
            let indexed = i64_field(&cov, "indexed_sessions").unwrap_or(0);
            let lagging = i64_field(&cov, "lagging_sessions")
                .or_else(|| i64_field(&cov, "pending_sessions"))
                .unwrap_or(0);
            json!({
                "indexed_sessions": indexed,
                "lagging_sessions": lagging,
                "complete": lagging == 0,
                "paused": bool_field(&cov, "paused"),
            })
        });

    (
        StatusCode::OK,
        Json(json!({
            "generated_at": format_utc(now),
            "active": any_active,
            "machines": machines,
            "indexing": indexing,
        })),
    )
        .into_response()
}

pub async fn timeline_machines_import_status_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    machines_import_status_impl(state, owner_id).await
}

pub async fn agents_machines_import_status_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    machines_import_status_impl(state, principal.owner_id).await
}
