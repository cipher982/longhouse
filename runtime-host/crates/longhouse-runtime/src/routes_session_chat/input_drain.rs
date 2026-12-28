//! Delivery of queued Helm input.
//!
//! A send that reaches a Helm session holds the session's send lock until the
//! turn it opened ends, so a second send in that window parks as a `queued`
//! receipt instead of racing into the provider. This module frees that lock
//! from live runtime truth ([`schedule_release_after_send`]) and then delivers
//! the next queued receipt ([`wake_next_queued_input`]). A recovery loop
//! ([`spawn_queued_input_recovery`]) wakes every session that still has queued
//! input, so a receipt whose wake was missed (host restart, machine offline)
//! still goes out.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use longhouse_catalog_core::control::drain_attempt_request_id;
use longhouse_catalogd::events::{CatalogEventKind, CatalogStreamItem};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::http_util::str_field;
use crate::AppState;

use super::attachments::queued_attachment_refs;
use super::inputs::{command_reply, helm_command};
use super::{
    dispatch_managed_control_command, load_owned_session,
    INPUT_STATUS_DELIVERED, INPUT_STATUS_FAILED, INPUT_STATUS_QUEUED,
    MANAGED_CONTROL_COMMAND_SEND_TEXT, SESSION_LOCK_TTL_SECS,
};

const RELEASE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RELEASE_EVENT_FALLBACK_INTERVAL: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(SESSION_LOCK_TTL_SECS);
/// A slash command that could not say whether it opened a turn frees the lock
/// once the session has shown no active phase for this long.
const SLASH_COMMAND_IDLE_GRACE: Duration = Duration::from_secs(6);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(5);
const RECOVERY_LIST_LIMIT: i64 = 100;

const ACTIVE_PHASES: &[&str] = &["thinking", "running", "streaming", "tool_calling"];
const TERMINAL_PHASES: &[&str] = &["idle", "needs_user", "blocked"];

/// Refusals a later attempt can satisfy: the control path has not converged
/// yet, or the provider's turn started after the observed boundary. The
/// receipt goes back to the queue; every other refusal fails it.
const RETRYABLE_SEND_PRECONDITIONS: &[&str] = &[
    "control_unavailable",
    "connection_unavailable",
    "control_head_missing",
    "lease_expired",
    "identity_unbound",
    "turn_active",
    "input_not_claimed",
    "machine_offline",
];

/// Free the send lock `holder` took for a delivered send, by what the send started.
///
/// A message opens a turn: the lock is freed when that turn ends. A slash
/// command reports whether it opened one (`turn_started`); one that did not is
/// freed now, and one that could not tell is freed after a short idle grace.
pub(super) fn schedule_release_after_send(
    state: &AppState,
    owner_id: i64,
    session_id: &str,
    holder: &str,
    dispatched_at: DateTime<Utc>,
    data: &Value,
) {
    let is_command = data
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| !c.trim().is_empty());
    let turn_started = data.get("turn_started").and_then(Value::as_bool);
    let task_state = state.clone();
    let session_id = session_id.to_string();
    let holder = holder.to_string();
    if is_command && turn_started == Some(false) {
        state.lifecycle.spawn_task(async move {
            release_and_wake(&task_state, &session_id, &holder).await;
        });
        return;
    }
    let idle_grace = (is_command && turn_started.is_none()).then_some(SLASH_COMMAND_IDLE_GRACE);
    state.lifecycle.spawn_task(async move {
        release_after_turn_end(
            &task_state,
            owner_id,
            &session_id,
            &holder,
            dispatched_at,
            idle_grace,
        )
        .await;
    });
}

async fn release_and_wake(state: &AppState, session_id: &str, holder: &str) {
    if state.session_chat.locks.release(session_id, Some(holder)) {
        wake_next_queued_input(state, session_id).await;
    }
}

fn parse_ts(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = value?.as_str()?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// When the runtime facts last changed: the later of the phase start and the
/// last runtime signal, else the row's update time.
fn runtime_observed_at(runtime: &Value) -> Option<DateTime<Utc>> {
    let phase = parse_ts(runtime.get("phase_started_at"));
    let signal = parse_ts(runtime.get("last_runtime_signal_at"));
    match (phase, signal) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => parse_ts(runtime.get("updated_at")),
    }
}

/// What one poll of the runtime facts says about the lock.
#[derive(Debug, PartialEq, Eq)]
enum TurnWatch {
    Wait { went_active: bool },
    Release,
}

fn judge_runtime(
    runtime: &Value,
    dispatched_at: DateTime<Utc>,
    went_active: bool,
    idle_grace_elapsed: bool,
) -> TurnWatch {
    let phase = str_field(runtime, "phase").map(str::trim).unwrap_or("");
    let terminal = str_field(runtime, "terminal_state")
        .map(str::trim)
        .unwrap_or("");
    let fresh = runtime_observed_at(runtime).is_some_and(|at| at >= dispatched_at);
    let went_active = went_active || (fresh && ACTIVE_PHASES.contains(&phase));
    let quiet_command = idle_grace_elapsed && !went_active && TERMINAL_PHASES.contains(&phase);
    if quiet_command || (fresh && (TERMINAL_PHASES.contains(&phase) || !terminal.is_empty())) {
        TurnWatch::Release
    } else {
        TurnWatch::Wait { went_active }
    }
}

async fn release_after_turn_end(
    state: &AppState,
    owner_id: i64,
    session_id: &str,
    holder: &str,
    dispatched_at: DateTime<Utc>,
    idle_grace: Option<Duration>,
) {
    let started = Instant::now();
    let mut went_active = false;
    // Subscribe BEFORE the first read so no runtime commit is missed between
    // check and wait; fall back to 1s polling only when no event bus exists.
    let mut catalog_events = state.catalog.subscribe_events();
    let cancel = state.lifecycle.cancel.clone();
    while started.elapsed() < RELEASE_TIMEOUT {
        let still_held = state
            .session_chat
            .locks
            .get_lock_info(session_id)
            .is_some_and(|lock| lock.holder == holder);
        if !still_held || cancel.is_cancelled() {
            return;
        }
        // A failed read (a busy catalog lane) is retried until the deadline;
        // giving up would hold the lock for its whole TTL.
        if let Ok(snapshot) = state
            .catalog
            .call(
                "session.read.v2",
                json!({ "session_id": session_id, "owner_id": owner_id }),
            )
            .await
        {
            if let Some(runtime) = snapshot.pointer("/facts/runtime").filter(|v| v.is_object()) {
                let grace_elapsed = idle_grace.is_some_and(|g| started.elapsed() >= g);
                match judge_runtime(runtime, dispatched_at, went_active, grace_elapsed) {
                    TurnWatch::Release => {
                        release_and_wake(state, session_id, holder).await;
                        return;
                    }
                    TurnWatch::Wait { went_active: seen } => went_active = seen,
                }
            }
        }
        let mut wait_budget = if catalog_events.is_some() {
            RELEASE_EVENT_FALLBACK_INTERVAL
        } else {
            RELEASE_POLL_INTERVAL
        };
        if let Some(grace) = idle_grace {
            if let Some(rem) = grace.checked_sub(started.elapsed()) {
                wait_budget = wait_budget.min(rem.max(Duration::from_millis(50)));
            }
        }
        if let Some(rem) = RELEASE_TIMEOUT.checked_sub(started.elapsed()) {
            wait_budget = wait_budget.min(rem);
        } else {
            break;
        }
        let sleep = tokio::time::sleep(wait_budget);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = &mut sleep => break,
                item = async {
                    match catalog_events.as_mut() {
                        Some(stream) => stream.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match item {
                        Some(CatalogStreamItem::Event(ev)) => {
                            let same_session = ev.session_id.is_none()
                                || ev.session_id.as_deref() == Some(session_id);
                            let relevant = matches!(
                                ev.kind,
                                CatalogEventKind::RuntimeStateUpdated
                                    | CatalogEventKind::SessionUpdated
                            );
                            if same_session && relevant {
                                break;
                            }
                        }
                        Some(CatalogStreamItem::Lagged { .. }) => break,
                        None => {
                            catalog_events = None;
                            break;
                        }
                    }
                }
            }
        }
    }
    release_and_wake(state, session_id, holder).await;
}

/// Requeue or fail a receipt this delivery owns. Returns the updated receipt DTO if present.
pub(super) async fn finish_receipt(
    state: &AppState,
    receipt_id: &str,
    delivery_request_id: &str,
    status: &str,
    error: Option<String>,
) -> Option<Value> {
    state
        .catalog
        .call(
            "session.input.finish.v2",
            json!({
                "receipt_id": receipt_id,
                "delivery_request_id": delivery_request_id,
                "status": status,
                "error": error,
                "durable_event_id": Value::Null,
                "command": Value::Null,
            }),
        )
        .await
        .ok()
        .and_then(|v| v.get("receipt").filter(|r| r.is_object()).cloned())
}

/// Mark a receipt delivered from the Machine Agent's reply `data`: the
/// transcript event it became, and a slash command's answer, which the
/// receipt keeps so every reader (a queued row, a reload) shows it.
/// Returns the updated receipt DTO when catalogd confirms it.
pub(super) async fn finish_delivered(
    state: &AppState,
    receipt_id: &str,
    delivery_request_id: &str,
    data: &Value,
) -> Option<Value> {
    let event_id =
        str_field(data, "transcript_event_id").filter(|s| !s.is_empty() && s.len() <= 128);
    state
        .catalog
        .call(
            "session.input.finish.v2",
            json!({
                "receipt_id": receipt_id,
                "delivery_request_id": delivery_request_id,
                "status": INPUT_STATUS_DELIVERED,
                "error": Value::Null,
                "durable_event_id": event_id,
                "command": command_reply(data),
            }),
        )
        .await
        .ok()
        .and_then(|v| v.get("receipt").filter(|r| r.is_object()).cloned())
}

/// Claim and deliver one queued receipt of `session_id`. True when one was delivered.
pub(crate) async fn wake_next_queued_input(state: &AppState, session_id: &str) -> bool {
    let holder = Uuid::new_v4().simple().to_string();
    let locks = &state.session_chat.locks;
    if locks
        .acquire(session_id, &holder, SESSION_LOCK_TTL_SECS)
        .is_none()
    {
        return false;
    }
    // The catalog refuses the claim while a turn runs, so a wake never
    // injects into the middle of one.
    let claimed = match state
        .catalog
        .call(
            "session.input.claim.v2",
            json!({ "session_id": session_id, "delivery_request_id": holder }),
        )
        .await
    {
        Ok(v) if v.get("claimed").and_then(Value::as_bool) == Some(true) => v,
        _ => {
            locks.release(session_id, Some(&holder));
            return false;
        }
    };
    let receipt = claimed.get("receipt").cloned().unwrap_or(Value::Null);
    let receipt_id = str_field(&receipt, "id").unwrap_or("").to_string();
    let owner_id = receipt.get("owner_id").and_then(Value::as_i64);
    let (Some(owner_id), false) = (owner_id, receipt_id.is_empty()) else {
        locks.release(session_id, Some(&holder));
        return false;
    };
    let session = match load_owned_session(state, session_id, owner_id).await {
        Ok(s) => s,
        Err(_) => {
            finish_receipt(
                state,
                &receipt_id,
                &holder,
                INPUT_STATUS_QUEUED,
                Some("session could not be loaded".into()),
            )
            .await;
            locks.release(session_id, Some(&holder));
            return false;
        }
    };

    let refs = if receipt["payload_digest"].is_null() {
        Vec::new()
    } else {
        let dir = state.data_dir.clone();
        let claimed = receipt.clone();
        let Ok(Some(refs)) = tokio::task::spawn_blocking(move || {
            queued_attachment_refs(&dir, &claimed)
        }).await else {
            finish_receipt(
                state,
                &receipt_id,
                &holder,
                INPUT_STATUS_FAILED,
                Some("Queued attachments are missing or changed. Nothing was sent.".into()),
            )
            .await;
            locks.release(session_id, Some(&holder));
            return false;
        };
        refs
    };
    let (payload, timeout_secs) = helm_command(
        &session.provider,
        receipt["text"].as_str().unwrap_or_default(),
        receipt["client_request_id"].as_str(),
        refs,
        false,
    );
    // The command id comes from the durable receipt, one per requeue, so a
    // replay of the same attempt is idempotent and a retry is not answered with
    // the engine's remembered refusal of the last one.
    let seed = drain_attempt_request_id(&receipt_id, str_field(&receipt, "error_json"));
    let dispatched_at = Utc::now();
    let result = dispatch_managed_control_command(
        state,
        owner_id,
        &session,
        MANAGED_CONTROL_COMMAND_SEND_TEXT,
        "send",
        payload,
        &seed,
        timeout_secs,
    )
    .await;
    let exit_code = result
        .data
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(if result.ok { 0 } else { 1 });

    if result.ok && exit_code == 0 {
        finish_delivered(state, &receipt_id, &holder, &result.data).await;
        schedule_release_after_send(
            state,
            owner_id,
            session_id,
            &holder,
            dispatched_at,
            &result.data,
        );
        return true;
    }

    if result.failure_reason.as_deref() == Some("indeterminate") {
        // The provider may have taken it: keep the receipt delivering, never replay.
        locks.release(session_id, Some(&holder));
        return false;
    }
    let error: String = result
        .error
        .clone()
        .or_else(|| str_field(&result.data, "stderr").map(String::from))
        .unwrap_or_else(|| "queued send failed".into())
        .chars()
        .take(500)
        .collect();
    let retryable = result
        .failure_reason
        .as_deref()
        .is_some_and(|r| RETRYABLE_SEND_PRECONDITIONS.contains(&r));
    let status = if retryable {
        INPUT_STATUS_QUEUED
    } else {
        INPUT_STATUS_FAILED
    };
    finish_receipt(state, &receipt_id, &holder, status, Some(error)).await;
    locks.release(session_id, Some(&holder));
    false
}

async fn recover_queued_inputs(state: &AppState) {
    let Ok(queued) = state
        .catalog
        .call(
            "session.input.queued.list.v2",
            json!({ "limit": RECOVERY_LIST_LIMIT }),
        )
        .await
    else {
        return;
    };
    if queued
        .get("stale_delivering_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
    {
        let _ = state
            .catalog
            .call(
                "session.input.sweep_stale.v2",
                json!({ "limit": RECOVERY_LIST_LIMIT }),
            )
            .await;
    }
    let ids: Vec<String> = queued
        .get("session_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    for sid in ids {
        if state.lifecycle.cancel.is_cancelled() {
            return;
        }
        wake_next_queued_input(state, &sid).await;
    }
}

/// Every few seconds, deliver queued input whose wake was missed.
pub fn spawn_queued_input_recovery(state: AppState) {
    let lifecycle = std::sync::Arc::clone(&state.lifecycle);
    lifecycle.spawn_task(async move {
        let cancel = state.lifecycle.cancel.clone();
        let mut ticker = tokio::time::interval(RECOVERY_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => recover_queued_inputs(&state).await,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    const SENT: &str = "2026-12-15T08:00:00+00:00";

    #[test]
    fn waits_while_the_runtime_still_shows_the_idle_before_the_send() {
        let runtime = json!({"phase": "idle", "phase_started_at": "2026-12-15T07:59:00+00:00"});
        assert_eq!(
            judge_runtime(&runtime, at(SENT), false, false),
            TurnWatch::Wait { went_active: false }
        );
    }

    #[test]
    fn waits_while_the_turn_runs_then_releases_when_it_ends() {
        let running = json!({"phase": "running", "phase_started_at": "2026-12-15T08:00:01+00:00"});
        assert_eq!(
            judge_runtime(&running, at(SENT), false, false),
            TurnWatch::Wait { went_active: true }
        );
        let idle = json!({"phase": "idle", "phase_started_at": "2026-12-15T08:00:09+00:00"});
        assert_eq!(
            judge_runtime(&idle, at(SENT), true, false),
            TurnWatch::Release
        );
    }

    #[test]
    fn a_terminal_state_after_the_send_releases() {
        let ended = json!({
            "phase": "running",
            "terminal_state": "exited",
            "last_runtime_signal_at": "2026-12-15T08:00:05Z",
        });
        assert_eq!(
            judge_runtime(&ended, at(SENT), true, false),
            TurnWatch::Release
        );
    }

    #[test]
    fn a_quiet_slash_command_releases_after_its_grace() {
        let stale_idle = json!({"phase": "idle", "updated_at": "2026-12-15T07:59:00+00:00"});
        assert_eq!(
            judge_runtime(&stale_idle, at(SENT), false, true),
            TurnWatch::Release
        );
        assert_eq!(
            judge_runtime(&stale_idle, at(SENT), true, true),
            TurnWatch::Wait { went_active: true }
        );
    }

    #[test]
    fn observed_at_takes_the_later_signal_and_falls_back_to_updated_at() {
        let both = json!({
            "phase_started_at": "2026-12-15T08:00:01+00:00",
            "last_runtime_signal_at": "2026-12-15T08:00:03+00:00",
        });
        assert_eq!(runtime_observed_at(&both), Some(at("2026-12-15T08:00:03Z")));
        let fallback = json!({"updated_at": "2026-12-15T08:00:02Z"});
        assert_eq!(
            runtime_observed_at(&fallback),
            Some(at("2026-12-15T08:00:02Z"))
        );
    }
}
