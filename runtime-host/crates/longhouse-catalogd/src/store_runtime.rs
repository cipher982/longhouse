//! SQLite write implementation for `session.runtime.apply.v2`
//! (Cut W8k-b2-b — the 158th and final catalogd RPC).
//!
//! Mirrors `LiveCatalogStore.apply_session_runtime`,
//! `zerg.services.session_runtime.ingest_live_runtime_events`,
//! `_settle_console_turns_from_runtime`, `_runtime_activity_facts`,
//! `_runtime_delegation_facts`, and `_runtime_meta_facts`.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::heads::{canonical_evidence_hash, canonical_value_json};
use longhouse_catalog_core::inputs::CONTROL_LEASE_TTL_SECS;
use longhouse_catalog_core::runtime_events::{
    console_terminal_failure, console_turn_outcome_for_run_terminal, copy_delegation_item_metadata,
    delegation_active_summary, delegation_freshness_window, exit_status_for_terminal,
    invocation_close_notice, is_attention_phase, is_claude_print_live_text_event,
    is_explicit_closed_terminal, is_known_runtime_event_kind, is_managed_codex_runtime_source,
    is_omp_print_stream_event, is_pi_print_stream_event, is_run_end_terminal, is_run_terminal,
    is_stateless_runtime_event_kind, is_working_raw_phase,
    live_preview_publication_from_runtime_event, managed_lease_refresh_at,
    merge_recent_delegation_items, normalize_delegation_item,
    normalize_task_notification_terminal_status, payload_timestamp, phase_freshness_ms,
    phase_reanchors, phase_signal_freshness_ms, sanitize_delegation_progress,
    sanitize_runtime_crons, sanitize_runtime_failure, sanitize_runtime_usage,
    stale_managed_lease_observed_at, terminal_delegation_record, wake_trigger_summary,
    RuntimeEventInput, DELEGATION_COUNT_LIMIT, DELEGATION_DEFAULT_FRESHNESS_MS,
    DELEGATION_KIND_LIMIT, DELEGATION_TERMINAL_CLOCK_SKEW_SECS, PROMPT_DELIVERED_PROGRESS_KIND,
    RUNTIME_FAILURES_KEPT,
};
use longhouse_catalog_core::state_reducer::{
    ReducerFact, MAX_DELEGATION_VALUE_JSON_BYTES, MAX_VALUE_JSON_BYTES,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso as format_iso_utc, format_sqlite_naive_utc,
    parse_sqlite_utc as parse_iso_utc, parse_sqlite_utc,
};
use longhouse_core::state_contract::SessionLiveWork;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::store::StoreError;
use crate::store_console_turns::{
    mark_console_prompt_delivered, record_console_command_answer, settle_console_turn,
    starting_console_turn_dto, thread_has_active_helm_ownership,
};
use crate::store_directed_prefs::{resolve_session_owner_id, session_explicitly_belongs_to_owner};
use crate::store_input_admission::refuse_automated_input;
use crate::store_runtime_interactions::{
    apply_live_interaction_event, expire_live_interactions_for_terminal, load_runtime_state,
    maybe_expire_pending_interaction_after_phase_or_progress, save_runtime_state,
    touch_live_sessions_from_runtime_events, upsert_live_session_live_preview, RuntimeStateRow,
};
use crate::store_state_writer::{apply_state_from_facts, StateWriteResult};
use crate::store_visibility_ws::{console_turn_from_row, ConsoleTurnRow, CONSOLE_TURN_COLS};
use crate::writer_runtime::CatalogWriteStore;

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    format!("{:x}", h.finalize())
}

fn latest_ts(vals: &[Option<DateTime<Utc>>]) -> Option<DateTime<Utc>> {
    vals.iter().flatten().copied().max()
}

/// Snapshot of reducer-owned columns on `live_runtime_state` for change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StateSnapshot {
    session_id: Option<String>,
    thread_id: Option<String>,
    run_id: Option<String>,
    provider: String,
    device_id: Option<String>,
    phase: String,
    phase_source: String,
    active_tool: Option<String>,
    phase_started_at: Option<DateTime<Utc>>,
    execution_started_at: Option<DateTime<Utc>>,
    last_runtime_signal_at: Option<DateTime<Utc>>,
    last_progress_at: Option<DateTime<Utc>>,
    last_live_at: Option<DateTime<Utc>>,
    timeline_anchor_at: Option<DateTime<Utc>>,
    freshness_expires_at: Option<DateTime<Utc>>,
    terminal_state: Option<String>,
    terminal_reason: Option<String>,
    terminal_source: Option<String>,
    terminal_at: Option<DateTime<Utc>>,
}

impl StateSnapshot {
    fn from_row(s: &RuntimeStateRow) -> Self {
        Self {
            session_id: s.session_id.clone(),
            thread_id: s.thread_id.clone(),
            run_id: s.run_id.clone(),
            provider: s.provider.clone(),
            device_id: s.device_id.clone(),
            phase: s.phase.clone(),
            phase_source: s.phase_source.clone(),
            active_tool: s.active_tool.clone(),
            phase_started_at: s.phase_started_at,
            execution_started_at: s.execution_started_at,
            last_runtime_signal_at: s.last_runtime_signal_at,
            last_progress_at: s.last_progress_at,
            last_live_at: s.last_live_at,
            timeline_anchor_at: s.timeline_anchor_at,
            freshness_expires_at: s.freshness_expires_at,
            terminal_state: s.terminal_state.clone(),
            terminal_reason: s.terminal_reason.clone(),
            terminal_source: s.terminal_source.clone(),
            terminal_at: s.terminal_at,
        }
    }
}

fn ensure_runtime_state(
    conn: &Connection,
    event: &RuntimeEventInput,
    now_ts: &str,
) -> Result<RuntimeStateRow, StoreError> {
    if let Some(existing) = load_runtime_state(conn, &event.runtime_key)? {
        return Ok(existing);
    }
    let phase = event
        .phase
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("idle")
        .to_string();
    let exec_started = if is_working_raw_phase(&phase) {
        Some(event.occurred_at)
    } else {
        None
    };
    let row = RuntimeStateRow {
        runtime_key: event.runtime_key.clone(),
        session_id: event.session_id.clone(),
        thread_id: event.thread_id.clone(),
        run_id: event.run_id.clone(),
        provider: event.provider.clone(),
        device_id: event.device_id.clone(),
        phase,
        phase_source: "fallback".to_string(),
        active_tool: None,
        phase_started_at: Some(event.occurred_at),
        execution_started_at: exec_started,
        last_runtime_signal_at: None,
        last_progress_at: None,
        last_live_at: None,
        timeline_anchor_at: Some(event.occurred_at),
        freshness_expires_at: None,
        terminal_state: None,
        terminal_reason: None,
        terminal_source: None,
        terminal_at: None,
        runtime_version: 0,
        last_asserted_at: None,
        pending_interaction_id: None,
        pending_interaction_kind: None,
        pending_interaction_opened_at: None,
        pending_interaction_updated_at: None,
        pending_interaction_can_respond: 0,
        pending_interaction_projection_json: None,
        updated_at: None,
    };
    save_runtime_state(conn, &row, now_ts)?;
    Ok(row)
}

fn apply_run_terminal_event(
    conn: &Connection,
    event: &RuntimeEventInput,
    state: &RuntimeStateRow,
    occurred_at: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let Some(session_id) = event.session_id.as_deref().or(state.session_id.as_deref()) else {
        return Ok(false);
    };
    let occ_ts = format_sqlite_naive_utc(occurred_at);
    let run_id_filter = event.run_id.as_deref().or(state.run_id.as_deref());
    let thread_id_filter = event.thread_id.as_deref().or(state.thread_id.as_deref());

    let mut candidates: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    if let Some(rid) = run_id_filter {
        let mut stmt = conn
            .prepare(
                "SELECT r.id, r.thread_id, r.started_at, r.ended_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND r.id = ?4 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        for r in stmt
            .query_map(params![session_id, event.provider, occ_ts, rid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(StoreError::from)?
        {
            candidates.push(r.map_err(StoreError::from)?);
        }
    } else if let Some(tid) = thread_id_filter {
        let mut stmt = conn
            .prepare(
                "SELECT r.id, r.thread_id, r.started_at, r.ended_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND r.thread_id = ?4 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        for r in stmt
            .query_map(params![session_id, event.provider, occ_ts, tid], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(StoreError::from)?
        {
            candidates.push(r.map_err(StoreError::from)?);
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT r.id, r.thread_id, r.started_at, r.ended_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND t.is_primary = 1 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        for r in stmt
            .query_map(params![session_id, event.provider, occ_ts], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(StoreError::from)?
        {
            candidates.push(r.map_err(StoreError::from)?);
        }
    }

    if candidates.is_empty() || (candidates.len() > 1 && candidates[0].2 == candidates[1].2) {
        return Ok(false);
    }
    let (run_id, run_thread_id, _, run_ended_raw) = &candidates[0];
    if let Some(ref esid) = event.session_id {
        let owned: Option<String> = conn
            .query_row(
                "SELECT id FROM live_session_threads WHERE id = ?1 AND session_id = ?2 LIMIT 1",
                params![run_thread_id, esid],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        if owned.is_none() {
            return Ok(false);
        }
    }
    let terminal_state = event
        .payload
        .get("terminal_state")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("finished");
    let run_ended_at = run_ended_raw.as_deref().and_then(parse_sqlite_utc);
    let mut changed = false;
    let conn_released_ts = if let Some(ended) = run_ended_at {
        format_sqlite_naive_utc(ended)
    } else {
        let exit_status = exit_status_for_terminal(terminal_state, &event.payload);
        conn.execute(
            "UPDATE live_session_runs SET ended_at = ?1, exit_status = ?2 WHERE id = ?3",
            params![occ_ts, exit_status, run_id],
        )
        .map_err(StoreError::from)?;
        changed = true;
        occ_ts.clone()
    };
    let released = conn
        .execute(
            "UPDATE live_session_connections \
             SET state = 'ended', released_at = ?1, last_health_at = ?1, \
                 can_send_input = 0, can_interrupt = 0, can_terminate = 0, \
                 can_tail_output = 0, can_resume = 0 \
             WHERE run_id = ?2 AND state IN ('attached', 'degraded', 'detached')",
            params![conn_released_ts, run_id],
        )
        .map_err(StoreError::from)?;
    if released > 0 {
        changed = true;
    }
    Ok(changed)
}

fn reduce_runtime_event(
    conn: &Connection,
    event: &RuntimeEventInput,
    now_ts: &str,
) -> Result<&'static str, StoreError> {
    if !is_known_runtime_event_kind(&event.kind) {
        return Ok("ignored");
    }
    if is_stateless_runtime_event_kind(&event.kind) {
        return Ok("stored_live_overlay");
    }
    if matches!(event.kind.as_str(), "pause_request" | "pause_resolution") {
        let mut state = ensure_runtime_state(conn, event, now_ts)?;
        let changed = apply_live_interaction_event(conn, event, &mut state, now_ts)?;
        return Ok(if changed { "applied" } else { "ignored" });
    }
    if event.kind == "status_assertion" {
        if event.session_id.is_none() {
            return Ok("ignored");
        }
        let Some(mut state) = load_runtime_state(conn, &event.runtime_key)? else {
            return Ok("ignored");
        };
        let existing_term = state.terminal_state.as_deref().unwrap_or("").trim();
        if is_run_end_terminal(existing_term)
            || is_run_terminal(existing_term)
            || is_explicit_closed_terminal(existing_term)
        {
            return Ok("ignored");
        }
        if event.run_id.is_some() && state.run_id.is_some() && event.run_id != state.run_id {
            return Ok("ignored");
        }
        if state
            .last_asserted_at
            .is_some_and(|la| la >= event.occurred_at)
        {
            return Ok("ignored");
        }
        state.last_asserted_at = Some(event.occurred_at);
        state.updated_at = None;
        save_runtime_state(conn, &state, now_ts)?;
        return Ok("applied");
    }
    if event.kind == "binding_signal" {
        let Some(mut state) = load_runtime_state(conn, &event.runtime_key)? else {
            return Ok("ignored");
        };
        let mut changed = false;
        if event.session_id.is_some() && state.session_id.is_none() {
            state.session_id = event.session_id.clone();
            changed = true;
        }
        if event.thread_id.is_some() && state.thread_id.is_none() {
            state.thread_id = event.thread_id.clone();
            changed = true;
        }
        if changed {
            state.runtime_version += 1;
            state.updated_at = None;
            save_runtime_state(conn, &state, now_ts)?;
            return Ok("applied");
        }
        return Ok("ignored");
    }

    let mut state = ensure_runtime_state(conn, event, now_ts)?;
    let before = StateSnapshot::from_row(&state);
    let occurred_at = event.occurred_at;
    let mut pause_changed = false;

    let existing_term = state
        .terminal_state
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let incoming_term = event
        .payload
        .get("terminal_state")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let current_run_id = state.run_id.clone();
    let opens_new_run = event.run_id.is_some() && event.run_id != state.run_id;

    let incoming_run_started: Option<DateTime<Utc>>;
    let mut incoming_run_ended: Option<DateTime<Utc>> = None;
    let mut incoming_run_exists = false;
    let mut superseded_run = false;
    let mut run_order_known = false;
    let mut terminal_from_prior_run = false;

    if let Some(ref erid) = event.run_id {
        if matches!(
            event.kind.as_str(),
            "phase_signal" | "progress_signal" | "terminal_signal"
        ) {
            let run_row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT started_at, ended_at FROM live_session_runs WHERE id = ?1",
                    [erid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((st_raw, en_raw)) = run_row {
                incoming_run_exists = true;
                incoming_run_started = st_raw.as_deref().and_then(parse_sqlite_utc);
                incoming_run_ended = en_raw.as_deref().and_then(parse_sqlite_utc);
                if let (Some(ta), Some(ist)) = (state.terminal_at, incoming_run_started) {
                    terminal_from_prior_run = ta < ist;
                }
                if opens_new_run {
                    if let Some(ref crid) = current_run_id {
                        let cur_started: Option<DateTime<Utc>> = conn
                            .query_row(
                                "SELECT started_at FROM live_session_runs WHERE id = ?1",
                                [crid],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()
                            .map_err(StoreError::from)?
                            .flatten()
                            .as_deref()
                            .and_then(parse_sqlite_utc);
                        if let (Some(ist), Some(cst)) = (incoming_run_started, cur_started) {
                            run_order_known = true;
                            superseded_run = ist <= cst;
                        }
                    }
                }
            }
        }
    }

    let latest_terminal_related = latest_ts(&[
        state.last_runtime_signal_at,
        state.last_progress_at,
        state.terminal_at,
        state.pending_interaction_opened_at,
    ]);
    let terminal_is_for_other_run =
        current_run_id.is_some() && event.run_id.is_some() && event.run_id != current_run_id;
    let terminal_is_older = latest_terminal_related.is_some_and(|lt| occurred_at < lt);

    if event.kind == "terminal_signal"
        && !is_explicit_closed_terminal(&incoming_term)
        && ((terminal_is_for_other_run
            && if run_order_known {
                superseded_run
            } else {
                terminal_is_older
            })
            || (terminal_is_older && (event.run_id.is_none() || current_run_id.is_none())))
    {
        if event.run_id.is_some()
            && (is_run_end_terminal(&incoming_term) || is_run_terminal(&incoming_term))
            && apply_run_terminal_event(conn, event, &state, occurred_at)?
        {
            return Ok("applied");
        }
        return Ok("ignored");
    }

    if matches!(event.kind.as_str(), "phase_signal" | "progress_signal") {
        if incoming_run_exists && incoming_run_ended.is_some() {
            return Ok("protected_terminal");
        }
        if superseded_run || (opens_new_run && terminal_is_older) {
            return Ok("ignored");
        }
    }

    if is_explicit_closed_terminal(&existing_term) {
        return Ok("protected_session_ended");
    }

    let stale_prior_terminal =
        terminal_from_prior_run && incoming_run_exists && incoming_run_ended.is_none();
    if (is_run_end_terminal(&existing_term) || is_run_terminal(&existing_term))
        && !opens_new_run
        && !stale_prior_terminal
    {
        if event.kind == "terminal_signal" && is_run_terminal(&incoming_term) {
            return Ok(
                if apply_run_terminal_event(conn, event, &state, occurred_at)? {
                    "applied"
                } else {
                    "protected_terminal"
                },
            );
        }
        if !(event.kind == "terminal_signal" && is_explicit_closed_terminal(&incoming_term)) {
            return Ok("protected_terminal");
        }
    }

    if event.session_id.is_some() && state.session_id != event.session_id {
        state.session_id = event.session_id.clone();
        if event.thread_id.is_some() {
            state.thread_id = event.thread_id.clone();
        }
    } else if event.thread_id.is_some() && state.thread_id != event.thread_id {
        state.thread_id = event.thread_id.clone();
    }
    if event.run_id.is_some() && state.run_id != event.run_id {
        state.run_id = event.run_id.clone();
    }
    if !event.provider.is_empty() && state.provider != event.provider {
        state.provider = event.provider.clone();
    }
    if event.device_id.is_some() && state.device_id != event.device_id {
        state.device_id = event.device_id.clone();
    }

    if event.kind == "phase_signal" {
        let latest_phase_signal_at = latest_ts(&[
            state.last_runtime_signal_at,
            if state.phase_source == "progress" {
                state.last_progress_at
            } else {
                None
            },
            state.terminal_at,
        ]);
        let next_phase = event
            .phase
            .as_deref()
            .or(Some(state.phase.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("idle")
            .to_string();
        let stale_lease = stale_managed_lease_observed_at(event, latest_phase_signal_at);
        let next_active_tool = if matches!(next_phase.as_str(), "running" | "blocked") {
            event.tool_name.clone().or_else(|| {
                if next_phase == "blocked" {
                    state.active_tool.clone()
                } else {
                    None
                }
            })
        } else {
            None
        };
        if latest_phase_signal_at.is_some_and(|lp| occurred_at < lp) {
            if stale_lease.is_none() {
                return Ok("ignored");
            }
            let current_phase = {
                let p = state.phase.trim();
                if p.is_empty() {
                    "idle"
                } else {
                    p
                }
            };
            if next_phase != current_phase {
                return Ok("ignored");
            }
            let cur_tool = if matches!(next_phase.as_str(), "running" | "blocked") {
                state.active_tool.as_deref()
            } else {
                None
            };
            if next_active_tool.as_deref() != cur_tool {
                return Ok("ignored");
            }
            let refresh_at = managed_lease_refresh_at(event, occurred_at);
            let freshness_ms = phase_signal_freshness_ms(event, &next_phase);
            state.last_live_at = latest_ts(&[state.last_live_at, Some(refresh_at)]);
            state.freshness_expires_at =
                freshness_ms.map(|ms| refresh_at + Duration::milliseconds(ms));
            let ev_src = event.source.trim();
            if is_managed_codex_runtime_source(ev_src) {
                state.phase_source = ev_src.to_string();
            }
            state.terminal_state = None;
            state.terminal_reason = None;
            state.terminal_source = None;
            state.terminal_at = None;
            if StateSnapshot::from_row(&state) != before {
                state.runtime_version += 1;
                state.updated_at = None;
                save_runtime_state(conn, &state, now_ts)?;
                return Ok("applied");
            }
            return Ok("ignored");
        }
        let phase_changed = state.phase != next_phase;
        let tool_phase = matches!(next_phase.as_str(), "running" | "blocked");
        let active_tool_changed = tool_phase && state.active_tool != next_active_tool;
        if phase_changed || active_tool_changed {
            if phase_changed && phase_reanchors(Some(&state.phase), &next_phase) {
                state.timeline_anchor_at = Some(occurred_at);
            }
            state.phase_started_at = Some(occurred_at);
        }
        let previous_phase = {
            let p = state.phase.trim();
            if p.is_empty() {
                "idle".to_string()
            } else {
                p.to_string()
            }
        };
        state.phase = next_phase.clone();
        let ev_src = event.source.trim();
        state.phase_source = if is_managed_codex_runtime_source(ev_src) {
            ev_src.to_string()
        } else {
            "semantic".to_string()
        };
        state.active_tool = if tool_phase { next_active_tool } else { None };
        if is_working_raw_phase(&next_phase) {
            if !is_working_raw_phase(&previous_phase) || state.execution_started_at.is_none() {
                state.execution_started_at = Some(occurred_at);
            }
        } else if !matches!(next_phase.as_str(), "idle" | "needs_user") {
            state.execution_started_at = None;
        }
        state.last_runtime_signal_at = Some(occurred_at);
        let freshness_base = managed_lease_refresh_at(event, occurred_at);
        state.last_live_at = latest_ts(&[Some(occurred_at), Some(freshness_base)]);
        let freshness_ms = phase_signal_freshness_ms(event, &next_phase);
        state.freshness_expires_at =
            freshness_ms.map(|ms| freshness_base + Duration::milliseconds(ms));
        state.terminal_state = None;
        state.terminal_reason = None;
        state.terminal_source = None;
        state.terminal_at = None;
    } else if event.kind == "progress_signal" {
        let latest_prog = latest_ts(&[
            state.last_progress_at,
            state.last_runtime_signal_at,
            state.terminal_at,
        ]);
        if latest_prog.is_some_and(|lp| occurred_at < lp) {
            return Ok("ignored");
        }
        state.last_progress_at = Some(occurred_at);
        state.timeline_anchor_at = Some(occurred_at);
        let progress_kind = event
            .payload
            .get("progress_kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if state.terminal_state.is_none()
            && is_attention_phase(&state.phase)
            && progress_kind == "transcript_append"
        {
            state.phase = "idle".to_string();
            state.active_tool = None;
            state.freshness_expires_at = None;
            state.phase_started_at = Some(occurred_at);
            state.phase_source = "progress".to_string();
            state.execution_started_at = None;
        }
        if state.terminal_state.is_some() && state.terminal_at.is_none_or(|ta| occurred_at >= ta) {
            state.terminal_state = None;
            state.terminal_reason = None;
            state.terminal_source = None;
            state.terminal_at = None;
            state.phase = "idle".to_string();
            state.active_tool = None;
            state.freshness_expires_at = None;
            state.phase_started_at = Some(occurred_at);
            state.phase_source = "progress".to_string();
            state.execution_started_at = None;
        }
        if matches!(state.phase_source.as_str(), "fallback" | "progress") {
            state.phase_source = "progress".to_string();
        }
    } else if event.kind == "terminal_signal" {
        let terminal_state = event
            .payload
            .get("terminal_state")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("finished")
            .to_string();
        let same_run_replay = is_run_terminal(&terminal_state)
            && is_run_terminal(&existing_term)
            && current_run_id.is_some()
            && (event.run_id.is_none() || event.run_id == current_run_id)
            && !terminal_from_prior_run;
        if same_run_replay {
            return Ok(
                if apply_run_terminal_event(conn, event, &state, occurred_at)? {
                    "applied"
                } else {
                    "ignored"
                },
            );
        }
        let mut terminal_reason = event
            .payload
            .get("terminal_reason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if terminal_reason.is_none()
            && matches!(
                terminal_state.as_str(),
                "process_gone" | "host_expired" | "user_closed"
            )
        {
            terminal_reason = Some(terminal_state.clone());
        }
        let terminal_source = event
            .payload
            .get("terminal_source")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let s = event.source.trim();
                if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            });
        state.phase = "finished".to_string();
        state.phase_source = "semantic".to_string();
        state.active_tool = None;
        state.execution_started_at = None;
        state.last_runtime_signal_at = Some(occurred_at);
        state.last_live_at = Some(occurred_at);
        state.freshness_expires_at = Some(occurred_at);
        state.terminal_state = Some(terminal_state.clone());
        state.terminal_reason = terminal_reason;
        state.terminal_source = terminal_source;
        state.terminal_at = Some(occurred_at);
        state.timeline_anchor_at =
            Some(payload_timestamp(&event.payload, "timeline_anchor_at").unwrap_or(occurred_at));
        if state.phase_started_at.is_none_or(|ps| ps < occurred_at) {
            state.phase_started_at = Some(occurred_at);
        }
        if is_explicit_closed_terminal(&terminal_state) {
            if let Some(ref sid) = event.session_id {
                let occ_ts = format_sqlite_naive_utc(occurred_at);
                conn.execute(
                    "UPDATE live_session_catalog \
                     SET closed_at = ?1, close_reason = ?2 \
                     WHERE session_id = ?3 AND closed_at IS NULL",
                    params![occ_ts, terminal_state, sid],
                )
                .map_err(StoreError::from)?;
            }
        }
        // Save state first so expire_live_interactions_for_terminal sees updated terminal_state.
        let after = StateSnapshot::from_row(&state);
        if after != before {
            state.runtime_version += 1;
            state.updated_at = None;
            save_runtime_state(conn, &state, now_ts)?;
        }
        pause_changed = expire_live_interactions_for_terminal(conn, event, now_ts)? > 0;
        if is_run_end_terminal(&terminal_state) || is_run_terminal(&terminal_state) {
            apply_run_terminal_event(conn, event, &state, occurred_at)?;
        }
        return Ok(if after != before || pause_changed {
            "applied"
        } else {
            "ignored"
        });
    }

    let after = StateSnapshot::from_row(&state);
    if after != before {
        state.runtime_version += 1;
        state.updated_at = None;
        save_runtime_state(conn, &state, now_ts)?;
        return Ok("applied");
    }
    if pause_changed {
        return Ok("applied");
    }
    Ok("ignored")
}

fn upsert_binding_aliases(
    conn: &Connection,
    events: &[RuntimeEventInput],
    observed_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    for event in events {
        if event.kind != "binding_signal" {
            continue;
        }
        let provider_session_id = event
            .payload
            .get("provider_session_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let source_path = event
            .payload
            .get("source_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if provider_session_id.is_empty() {
            continue;
        }
        let Some(ref sid) = event.session_id else {
            continue;
        };
        let thread_id = if let Some(ref tid) = event.thread_id {
            tid.clone()
        } else {
            let primary: Option<String> = conn
                .query_row(
                    "SELECT primary_thread_id FROM live_session_catalog WHERE session_id = ?1",
                    [sid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .flatten();
            match primary {
                Some(t) if !t.is_empty() => t,
                _ => continue,
            }
        };
        let ts = format_sqlite_naive_utc(event.occurred_at);
        let _ = observed_at;
        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT id, thread_id FROM live_session_thread_aliases \
                 WHERE provider = ?1 AND alias_kind = 'provider_session_id' AND alias_value = ?2 \
                 ORDER BY id ASC LIMIT 1",
                params![event.provider, provider_session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        match existing {
            None => {
                conn.execute(
                    "INSERT INTO live_session_thread_aliases \
                     (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
                     VALUES (?1, ?2, 'provider_session_id', ?3, ?4, ?4)",
                    params![thread_id, event.provider, provider_session_id, ts],
                )
                .map_err(StoreError::from)?;
            }
            Some((alias_id, alias_tid)) if alias_tid == thread_id => {
                conn.execute(
                    "UPDATE live_session_thread_aliases SET last_seen_at = ?1 WHERE id = ?2",
                    params![ts, alias_id],
                )
                .map_err(StoreError::from)?;
            }
            Some(_) => {
                // Existing thread keeps the native id.
            }
        }
        if !source_path.is_empty() {
            let src_alias: Option<i64> = conn
                .query_row(
                    "SELECT id FROM live_session_thread_aliases \
                     WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'source_path' AND alias_value = ?3 \
                     LIMIT 1",
                    params![thread_id, event.provider, source_path],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            match src_alias {
                None => {
                    conn.execute(
                        "INSERT INTO live_session_thread_aliases \
                         (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
                         VALUES (?1, ?2, 'source_path', ?3, ?4, ?4)",
                        params![thread_id, event.provider, source_path, ts],
                    )
                    .map_err(StoreError::from)?;
                }
                Some(aid) => {
                    conn.execute(
                        "UPDATE live_session_thread_aliases SET last_seen_at = ?1 WHERE id = ?2",
                        params![ts, aid],
                    )
                    .map_err(StoreError::from)?;
                }
            }
        }
    }
    Ok(())
}

fn record_console_invocation_closed_notice(
    conn: &Connection,
    event: &RuntimeEventInput,
) -> Result<(), StoreError> {
    let invocation_id = event
        .payload
        .get("invocation_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let reason = event
        .payload
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let Some(raw_stopped) = event.payload.get("stopped").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let cleanup = event
        .payload
        .get("cleanup")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(ref sid), Some(ref tid), Some(ref rid), Some(ref dev)) = (
        &event.session_id,
        &event.thread_id,
        &event.run_id,
        &event.device_id,
    ) else {
        return Ok(());
    };
    if invocation_id.is_empty()
        || invocation_id.len() > 249
        || !matches!(reason, "user_stop" | "machine_agent_restart")
        || raw_stopped.is_empty()
        || raw_stopped.len() > 256
        || event.dedupe_key != format!("close:{invocation_id}")
    {
        return Ok(());
    }
    let mut stopped: Vec<Map<String, Value>> = Vec::with_capacity(raw_stopped.len());
    for item in raw_stopped {
        let Some(m) = item.as_object() else {
            return Ok(());
        };
        stopped.push(m.clone());
    }
    let cat: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT closed_at, primary_thread_id, origin_kind, provider \
             FROM live_session_catalog WHERE session_id = ?1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((closed_at, primary_tid, origin_kind, cat_provider)) = cat else {
        return Ok(());
    };
    if closed_at.is_some() || primary_tid.as_deref() != Some(tid.as_str()) {
        return Ok(());
    }
    if !origin_kind
        .as_deref()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("console")
    {
        let launch_origin: Option<String> = conn
            .query_row(
                "SELECT launch_origin FROM live_session_runs WHERE id = ?1",
                [rid],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?
            .flatten();
        if launch_origin.as_deref() != Some("console_turn") {
            return Ok(());
        }
    }
    let thread_row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT session_id, device_id FROM live_session_threads WHERE id = ?1",
            [tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let provider = event.provider.trim().to_ascii_lowercase();
    let Some((t_sid, t_dev)) = thread_row else {
        return Ok(());
    };
    if t_sid != *sid
        || t_dev.as_deref() != Some(dev.as_str())
        || !matches!(provider.as_str(), "claude" | "codex" | "omp")
        || provider
            != cat_provider
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
    {
        return Ok(());
    }
    let owner_id = resolve_session_owner_id(conn, sid)?.and_then(|k| k.parse::<i64>().ok());
    let Some(oid) = owner_id else {
        return Ok(());
    };
    if !session_explicitly_belongs_to_owner(conn, sid, oid)? {
        return Ok(());
    }
    let client_request_id = format!("close:{invocation_id}");
    let exists: Option<String> = conn
        .query_row(
            "SELECT id FROM live_session_input_receipts \
             WHERE owner_id = ?1 AND session_id = ?2 AND client_request_id = ?3 LIMIT 1",
            params![oid, sid, client_request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if exists.is_some() {
        return Ok(());
    }
    let latest_run: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT id, ended_at FROM live_session_runs \
             WHERE thread_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 1",
            [tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    if latest_run
        .as_ref()
        .is_none_or(|(id, ended)| id != rid || ended.is_none())
    {
        return Ok(());
    }
    let turn_state: Option<String> = conn
        .query_row(
            "SELECT state FROM live_console_turns \
             WHERE session_id = ?1 AND thread_id = ?2 AND run_id = ?3",
            params![sid, tid, rid],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if !matches!(
        turn_state.as_deref(),
        Some("completed" | "failed" | "cancelled")
    ) {
        return Ok(());
    }
    let occ_ts = format_sqlite_naive_utc(event.occurred_at);
    let notice = invocation_close_notice(reason, &stopped, cleanup);
    conn.execute(
        "INSERT INTO live_session_input_receipts \
         (id, owner_id, session_id, thread_id, provider, device_id, origin, \
          client_request_id, intent, status, text, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'longhouse', ?7, 'auto', 'delivered', ?8, ?9, ?9)",
        params![
            Uuid::new_v4().to_string(),
            oid,
            sid,
            tid,
            provider,
            dev,
            client_request_id,
            notice,
            occ_ts,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn enqueue_console_wake_turn(
    conn: &Connection,
    event: &RuntimeEventInput,
    observed_at: DateTime<Utc>,
) -> Result<Option<Value>, StoreError> {
    let wake_id = event
        .payload
        .get("wake_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let provider_thread_id = event
        .payload
        .get("provider_thread_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let invocation_id = event
        .payload
        .get("invocation_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(ref sid), Some(ref tid)) = (&event.session_id, &event.thread_id) else {
        return Ok(None);
    };
    if wake_id.is_empty()
        || wake_id.len() > 249
        || provider_thread_id.is_empty()
        || provider_thread_id.len() > 1024
        || invocation_id.is_none_or(|id| id.len() > 255)
        || event.dedupe_key != format!("wake:{wake_id}")
    {
        return Ok(None);
    }
    let cat: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT closed_at, primary_thread_id, origin_kind, provider, cwd \
             FROM live_session_catalog WHERE session_id = ?1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((closed_at, primary_tid, origin_kind, cat_provider, cat_cwd)) = cat else {
        return Ok(None);
    };
    if closed_at.is_some() || primary_tid.as_deref() != Some(tid.as_str()) {
        return Ok(None);
    }
    let thread_row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT session_id, device_id, cwd FROM live_session_threads WHERE id = ?1",
            [tid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((t_sid, t_dev, t_cwd)) = thread_row else {
        return Ok(None);
    };
    if t_sid != *sid {
        return Ok(None);
    }
    if !origin_kind
        .as_deref()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("console")
    {
        let latest_origin: Option<String> = conn
            .query_row(
                "SELECT launch_origin FROM live_session_runs \
                 WHERE thread_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 1",
                [tid],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?
            .flatten();
        if latest_origin.as_deref() != Some("console_turn") {
            return Ok(None);
        }
    }
    let provider = event.provider.trim().to_ascii_lowercase();
    if provider
        != cat_provider
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    {
        return Ok(None);
    }
    if let Some(ref dev) = event.device_id {
        if t_dev.as_deref() != Some(dev.as_str()) {
            return Ok(None);
        }
    }
    let alias_tid: Option<String> = conn
        .query_row(
            "SELECT thread_id FROM live_session_thread_aliases \
             WHERE provider = ?1 AND alias_kind = 'provider_session_id' AND alias_value = ?2",
            params![provider, provider_thread_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if alias_tid.as_deref() != Some(tid.as_str()) {
        return Ok(None);
    }
    let owner_id = resolve_session_owner_id(conn, sid)?.and_then(|k| k.parse::<i64>().ok());
    let Some(oid) = owner_id else {
        return Ok(None);
    };
    if !session_explicitly_belongs_to_owner(conn, sid, oid)? {
        return Ok(None);
    }
    let client_request_id = format!("wake:{wake_id}");
    let existing_rec: Option<String> = conn
        .query_row(
            "SELECT id FROM live_session_input_receipts \
             WHERE owner_id = ?1 AND session_id = ?2 AND client_request_id = ?3 LIMIT 1",
            params![oid, sid, client_request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if existing_rec.is_some() {
        return Ok(None);
    }
    let active_turn: Option<String> = conn
        .query_row(
            "SELECT id FROM live_console_turns \
             WHERE thread_id = ?1 AND state IN ('starting', 'active', 'draining') LIMIT 1",
            [tid],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    let has_active_helm = thread_has_active_helm_ownership(conn, tid)?;
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let legacy_floor_ts =
        format_sqlite_naive_utc(observed_at - Duration::seconds(CONTROL_LEASE_TTL_SECS));
    let pending_helm: Option<String> = conn
        .query_row(
            "SELECT id FROM live_session_launch_attempts \
             WHERE session_id = ?1 AND execution_lifetime = 'live_control' \
               AND state IN ('pending', 'dispatched') \
               AND (expires_at > ?2 OR (expires_at IS NULL AND created_at > ?3)) LIMIT 1",
            params![sid, obs_ts, legacy_floor_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if (has_active_helm || pending_helm.is_some()) && active_turn.is_none() {
        return Ok(None);
    }
    let trigger = event
        .payload
        .get("trigger")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let message = wake_trigger_summary(&trigger);
    // The server's own clock, like every other receipt: the transcript places
    // inputs by when the server took them (`input_rows`), never a machine clock.
    let created_ts = format_sqlite_naive_utc(observed_at);
    let device_id = t_dev
        .as_deref()
        .or(event.device_id.as_deref())
        .unwrap_or("");
    let cwd = t_cwd.or(cat_cwd);
    let receipt_id = Uuid::new_v4().to_string();
    // No request waits for an answer here, so the refusal is the wake's own
    // receipt: the session shows why it did not run, and a replayed event
    // finds it and does nothing.
    if let Some(refusal) = refuse_automated_input(conn, sid, observed_at)? {
        conn.execute(
            "INSERT INTO live_session_input_receipts \
             (id, owner_id, session_id, thread_id, provider, device_id, origin, \
              client_request_id, intent, status, text, error_json, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'wake', ?7, 'auto', 'failed', ?8, ?9, ?10, ?10)",
            params![
                receipt_id,
                oid,
                sid,
                tid,
                provider,
                device_id,
                client_request_id,
                message,
                refusal.receipt_error_json(),
                created_ts,
            ],
        )
        .map_err(StoreError::from)?;
        return Ok(None);
    }
    let turn_id = Uuid::new_v4().to_string();
    let (turn_state, run_id, receipt_status) = if active_turn.is_none() {
        let rid = Uuid::new_v4().to_string();
        ("starting", Some(rid), "delivering")
    } else {
        ("queued", None, "queued")
    };
    conn.execute(
        "INSERT INTO live_session_input_receipts \
         (id, owner_id, session_id, thread_id, provider, device_id, origin, \
          client_request_id, intent, status, text, delivery_request_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'wake', ?7, 'auto', ?8, ?9, ?10, ?11, ?11)",
        params![
            receipt_id,
            oid,
            sid,
            tid,
            provider,
            device_id,
            client_request_id,
            receipt_status,
            message,
            run_id,
            created_ts,
        ],
    )
    .map_err(StoreError::from)?;
    // A provider wake runs inside the already-running parked invocation, so
    // it executes on the model and effort of that invocation's previous turn
    // (NOT on any unsent composer dropdown PATCH on the thread).
    let prev_invocation_config: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT model, effort FROM live_console_turns \
             WHERE thread_id = ?1 AND invocation_id = ?2 \
             ORDER BY created_at DESC, id DESC LIMIT 1",
            params![tid, invocation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let (wake_model, wake_effort) = match prev_invocation_config {
        Some((model, effort)) => (model, effort),
        None => {
            let pconf: Option<Value> = conn
                .query_row(
                    "SELECT provider_config_json FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [tid],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .flatten()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let model = pconf
                .as_ref()
                .and_then(|v| v.get("model").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let effort = pconf
                .as_ref()
                .and_then(|v| v.get("effort").and_then(Value::as_str))
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            (model, effort)
        }
    };
    let resume_id = Some(provider_thread_id.to_string());
    conn.execute(
        "INSERT INTO live_console_turns \
         (id, session_id, thread_id, run_id, receipt_id, provider, device_id, cwd, model, effort, \
          origin, state, resume_provider_thread_id, wake_id, invocation_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'wake', ?11, ?12, ?13, ?14, ?15, ?15)",
        params![
            turn_id,
            sid,
            tid,
            run_id,
            receipt_id,
            provider,
            device_id,
            cwd,
            wake_model,
            wake_effort,
            turn_state,
            resume_id,
            wake_id,
            invocation_id,
            created_ts,
        ],
    )
    .map_err(StoreError::from)?;
    if let Some(ref rid) = run_id {
        conn.execute(
            "INSERT INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
            params![rid, tid, provider, device_id, cwd, created_ts],
        )
        .map_err(StoreError::from)?;
        if let Some(dto) = starting_console_turn_dto(conn, tid, observed_at)? {
            return Ok(Some(json!({ "owner_id": oid, "turn": dto })));
        }
    }
    Ok(None)
}

/// Record the turn start in the transcript's clock: the first runtime event a
/// Console run sends comes from the machine before the provider writes any
/// row, and carries that machine's wall clock. Transcript row timestamps come
/// from the same clock, so placement can compare them without mixing server
/// and machine clocks.
fn record_console_transcript_starts(
    conn: &Connection,
    events: &[RuntimeEventInput],
) -> Result<(), StoreError> {
    let mut earliest: HashMap<&str, DateTime<Utc>> = HashMap::new();
    for event in events {
        let Some(run_id) = event.run_id.as_deref().filter(|id| !id.is_empty()) else {
            continue;
        };
        earliest
            .entry(run_id)
            .and_modify(|current| {
                if event.occurred_at < *current {
                    *current = event.occurred_at;
                }
            })
            .or_insert(event.occurred_at);
    }
    for (run_id, at) in earliest {
        let at_ts = format_sqlite_naive_utc(at);
        conn.execute(
            "UPDATE live_console_turns \
             SET transcript_started_at = ?1 \
             WHERE run_id = ?2 \
               AND (transcript_started_at IS NULL OR transcript_started_at > ?1)",
            params![at_ts, run_id],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

pub(crate) fn settle_console_turns_from_runtime(
    conn: &Connection,
    events: &[RuntimeEventInput],
    observed_at: DateTime<Utc>,
) -> Result<Vec<Value>, StoreError> {
    record_console_transcript_starts(conn, events)?;
    let mut dispatch: Vec<Value> = Vec::new();
    for event in events {
        if event.kind == "wake_signal" {
            if let Some(wake_turn) = enqueue_console_wake_turn(conn, event, observed_at)? {
                dispatch.push(wake_turn);
            }
            continue;
        }
        if event.kind == "invocation_closed" {
            record_console_invocation_closed_notice(conn, event)?;
            continue;
        }
        if event.kind == "progress_signal"
            && event.payload.get("progress_kind").and_then(Value::as_str)
                == Some(PROMPT_DELIVERED_PROGRESS_KIND)
        {
            if let (Some(rid), Some(sid), Some(tid), Some(dev)) = (
                &event.run_id,
                &event.session_id,
                &event.thread_id,
                &event.device_id,
            ) {
                mark_console_prompt_delivered(
                    conn,
                    rid,
                    sid,
                    tid,
                    &event.provider,
                    dev,
                    observed_at,
                )?;
                if let Some(command) = event.payload.get("command") {
                    record_console_command_answer(
                        conn,
                        rid,
                        sid,
                        tid,
                        &event.provider,
                        dev,
                        command,
                        observed_at,
                    )?;
                }
            }
            continue;
        }
        let tstate = event
            .payload
            .get("terminal_state")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let Some(outcome) = console_turn_outcome_for_run_terminal(tstate) else {
            continue;
        };
        let (Some(ref rid), Some(ref sid), Some(ref tid), Some(ref dev)) = (
            &event.run_id,
            &event.session_id,
            &event.thread_id,
            &event.device_id,
        ) else {
            continue;
        };
        if event.kind != "terminal_signal" {
            continue;
        }
        let tq = format!(
            "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns \
             WHERE run_id = ?1 AND session_id = ?2 AND thread_id = ?3 \
               AND provider = ?4 AND device_id = ?5"
        );
        let turn: Option<ConsoleTurnRow> = conn
            .query_row(
                &tq,
                params![rid, sid, tid, event.provider, dev],
                console_turn_from_row,
            )
            .optional()
            .map_err(StoreError::from)?;
        let Some(turn) = turn else {
            continue;
        };
        let rec_info: Option<(i64, String)> = match &turn.receipt_id {
            Some(rec_id) => conn
                .query_row(
                    "SELECT owner_id, status FROM live_session_input_receipts WHERE id = ?1",
                    [rec_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?,
            None => None,
        };
        let owner_id = rec_info.as_ref().map(|(oid, _)| *oid);
        let mut rec_status = rec_info.as_ref().map(|(_, st)| st.as_str());
        // The terminal event says whether the provider took the prompt, so the
        // receipt is right however this event and `prompt_delivered` are
        // ordered: a Stop after delivery leaves the message delivered.
        if rec_status == Some("delivering")
            && event
                .payload
                .get("prompt_delivered")
                .and_then(Value::as_bool)
                == Some(true)
            && mark_console_prompt_delivered(
                conn,
                rid,
                sid,
                tid,
                &event.provider,
                dev,
                observed_at,
            )?
        {
            rec_status = Some("delivered");
        }
        let next_turn = if matches!(turn.state.as_str(), "completed" | "failed" | "cancelled") {
            if turn.state == outcome {
                starting_console_turn_dto(conn, &turn.thread_id, observed_at)?
            } else {
                None
            }
        } else {
            // Bind only a receipt owned by this exact run. Link before
            // settling so the run's own failure notice survives delivery.
            if let (Some(receipt), Some(event_id)) = (
                turn.receipt_id.as_deref(),
                event
                    .payload
                    .get("transcript_event_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty() && id.len() <= 128),
            ) {
                crate::store_inputs::link_by_identity(conn, receipt, sid, event_id, observed_at)?;
            }
            let (err_code, err_msg) = console_terminal_failure(
                event.payload.get("terminal_state").and_then(|v| v.as_str()),
                event
                    .payload
                    .get("terminal_reason")
                    .and_then(|v| v.as_str()),
                event.payload.get("stderr_tail").and_then(|v| v.as_str()),
                Some(event.provider.as_str()),
            );
            settle_console_turn(
                conn,
                &turn,
                rec_status,
                outcome,
                true,
                err_msg.as_deref(),
                err_code.as_deref(),
                event.occurred_at,
            )?
        };
        if let (Some(nt), Some(oid)) = (next_turn, owner_id) {
            dispatch.push(json!({ "owner_id": oid, "turn": nt }));
        }
    }
    Ok(dispatch)
}

fn apply_cwd_and_branch_updates(
    conn: &Connection,
    events: &[RuntimeEventInput],
    owner_id: Option<i64>,
) -> Result<(), StoreError> {
    let mut sorted: Vec<&RuntimeEventInput> = events.iter().collect();
    sorted.sort_by_key(|e| e.occurred_at);
    let owner_str = owner_id.map(|id| id.to_string());
    for event in sorted {
        let Some(ref sid) = event.session_id else {
            continue;
        };
        if let Some(ref ostr) = owner_str {
            if session_belongs_to_other_owner(conn, sid, ostr)? {
                continue;
            }
        }
        let new_cwd: String = event
            .payload
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(1024)
            .collect();
        let new_branch: String = event
            .payload
            .get("git_branch")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(255)
            .collect();
        if new_cwd.is_empty() && new_branch.is_empty() {
            continue;
        }
        if !new_cwd.is_empty() {
            conn.execute(
                "UPDATE live_session_catalog SET cwd = ?1 WHERE session_id = ?2 AND (cwd IS NULL OR cwd != ?1)",
                params![new_cwd, sid],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "UPDATE live_timeline_cards SET cwd = ?1 WHERE session_id = ?2 AND (cwd IS NULL OR cwd != ?1)",
                params![new_cwd, sid],
            )
            .map_err(StoreError::from)?;
        }
        if !new_branch.is_empty() {
            conn.execute(
                "UPDATE live_session_catalog SET git_branch = ?1 WHERE session_id = ?2 AND (git_branch IS NULL OR git_branch != ?1)",
                params![new_branch, sid],
            )
            .map_err(StoreError::from)?;
        }
        let is_cwd_changed = event
            .payload
            .get("hook_event_name")
            .and_then(|v| v.as_str())
            == Some("CwdChanged");
        if let Some(ref ostr) = owner_str {
            if is_cwd_changed && !new_cwd.is_empty() && !new_branch.is_empty() {
                conn.execute(
                    "UPDATE sessions SET cwd = ?1, git_branch = ?2 WHERE session_id = ?3 AND owner_id = ?4",
                    params![new_cwd, new_branch, sid, ostr],
                )
                .map_err(StoreError::from)?;
            } else if is_cwd_changed && !new_cwd.is_empty() {
                conn.execute(
                    "UPDATE sessions SET cwd = ?1 WHERE session_id = ?2 AND owner_id = ?3",
                    params![new_cwd, sid, ostr],
                )
                .map_err(StoreError::from)?;
            } else if !new_branch.is_empty() {
                conn.execute(
                    "UPDATE sessions SET git_branch = ?1 WHERE session_id = ?2 AND owner_id = ?3",
                    params![new_branch, sid, ostr],
                )
                .map_err(StoreError::from)?;
            }
        } else if is_cwd_changed && !new_cwd.is_empty() && !new_branch.is_empty() {
            conn.execute(
                "UPDATE sessions SET cwd = ?1, git_branch = ?2 WHERE session_id = ?3",
                params![new_cwd, new_branch, sid],
            )
            .map_err(StoreError::from)?;
        } else if is_cwd_changed && !new_cwd.is_empty() {
            conn.execute(
                "UPDATE sessions SET cwd = ?1 WHERE session_id = ?2",
                params![new_cwd, sid],
            )
            .map_err(StoreError::from)?;
        } else if !new_branch.is_empty() {
            conn.execute(
                "UPDATE sessions SET git_branch = ?1 WHERE session_id = ?2",
                params![new_branch, sid],
            )
            .map_err(StoreError::from)?;
        }
    }
    Ok(())
}

fn session_belongs_to_other_owner(
    conn: &Connection,
    session_id: &str,
    expected_owner: &str,
) -> Result<bool, StoreError> {
    if let Some(existing) = resolve_session_owner_id(conn, session_id)? {
        let trimmed = existing.trim();
        if !trimmed.is_empty() && trimmed != expected_owner {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_run_bound_to_session(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<String> = conn
        .query_row(
            "SELECT r.id FROM live_session_runs r \
             JOIN live_session_threads t ON t.id = r.thread_id \
             WHERE r.id = ?1 AND t.session_id = ?2 LIMIT 1",
            params![run_id, session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(found.is_some())
}

fn build_runtime_activity_facts(
    conn: &Connection,
    events: &[RuntimeEventInput],
    updated_runtime_keys: &HashSet<String>,
) -> Result<Vec<ReducerFact>, StoreError> {
    let mut facts = Vec::new();
    for event in events {
        if !updated_runtime_keys.contains(&event.runtime_key) || event.kind != "phase_signal" {
            continue;
        }
        let (Some(ref sid), Some(ref rid)) = (&event.session_id, &event.run_id) else {
            continue;
        };
        let phase = event
            .phase
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        let freshness_ms = event
            .freshness_ms
            .or_else(|| phase_freshness_ms(Some(&phase)));
        let valid_phase = is_working_raw_phase(&phase)
            || matches!(
                phase.as_str(),
                "blocked" | "stalled" | "needs_user" | "idle"
            );
        let Some(fms) = freshness_ms.filter(|_| valid_phase) else {
            continue;
        };
        if !is_run_bound_to_session(conn, rid, sid)? {
            continue;
        }
        let raw_source = {
            let s = event.source.trim();
            if s.is_empty() {
                "runtime_event"
            } else {
                s
            }
        };
        let valid_until = event.occurred_at + Duration::milliseconds(fms);
        let mut value_map = match json!({
            "authority_class": "provider_runtime",
            "provider": event.provider,
            "session_id": sid,
            "run_id": rid,
            "kind": phase,
            "raw_kind": phase,
            "tool_name": event.tool_name,
            "source": raw_source,
            "observed_at": format_iso_utc(event.occurred_at),
            "valid_until": format_iso_utc(valid_until),
        }) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        if let Some(live_work) = event
            .payload
            .get("live_work")
            .and_then(SessionLiveWork::from_value)
        {
            value_map.insert("live_work".to_string(), json!(live_work));
        }
        let value_json = canonical_value_json(&Value::Object(value_map.clone()));
        let evidence_hash = canonical_evidence_hash(&Value::Object(value_map.clone()));
        let dedupe_key = sha256_hex(&format!(
            "runtime-activity:{raw_source}:{}:{rid}",
            event.dedupe_key
        ));
        let raw_locator: String = format!("runtime:{raw_source}:{}", event.dedupe_key)
            .chars()
            .take(1024)
            .collect();
        facts.push(ReducerFact {
            family: "activity".to_string(),
            subject_key: format!("run:{rid}"),
            source: raw_source.to_string(),
            source_epoch: rid.clone(),
            source_seq: None,
            dedupe_key,
            evidence_hash,
            value: value_map,
            observed_at: Some(event.occurred_at),
            session_id: Some(sid.clone()),
            valid_until: Some(valid_until),
            raw_locator: Some(raw_locator),
            value_json: Some(value_json),
        });
    }
    Ok(facts)
}

fn load_recent_terminal_task_notifications(
    conn: &Connection,
    session_id: &str,
    since: DateTime<Utc>,
) -> Result<
    (
        HashMap<String, (DateTime<Utc>, &'static str, Option<String>)>,
        HashMap<String, (DateTime<Utc>, &'static str, Option<String>)>,
    ),
    StoreError,
> {
    let mut by_task_id = HashMap::new();
    let mut by_tool_use_id = HashMap::new();
    let since_ts = format_sqlite_naive_utc(since);
    let mut stmt = conn
        .prepare(
            "SELECT at, payload_json FROM session_provider_facts \
             WHERE session_id = ?1 AND kind = 'delegation.task_notification' AND at >= ?2 \
             ORDER BY at ASC, id ASC",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params![session_id, since_ts], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
            ))
        })
        .map_err(StoreError::from)?;
    for row in rows {
        let (at_raw, payload_raw) = row.map_err(StoreError::from)?;
        let Some(at) = at_raw.as_deref().and_then(parse_sqlite_utc) else {
            continue;
        };
        let Some(val) = payload_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        let Some(norm_status) =
            normalize_task_notification_terminal_status(obj.get("status").and_then(|v| v.as_str()))
        else {
            continue;
        };
        let summary = obj
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(tid) = obj
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_task_id.insert(tid.to_string(), (at, norm_status, summary.clone()));
        }
        if let Some(tui) = obj
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_tool_use_id.insert(tui.to_string(), (at, norm_status, summary));
        }
    }
    Ok((by_task_id, by_tool_use_id))
}

fn build_runtime_delegation_facts(
    conn: &Connection,
    events: &[RuntimeEventInput],
) -> Result<Vec<ReducerFact>, StoreError> {
    let mut state_cache: HashMap<String, Option<(Option<String>, Option<String>, Option<String>)>> =
        HashMap::new();
    let mut prior_by_run: HashMap<(String, String), Map<String, Value>> = HashMap::new();
    let mut removed_lifecycle: HashMap<(String, String, String), Option<DateTime<Utc>>> =
        HashMap::new();
    let mut lifecycle_by_agent: HashMap<(String, String, String), Map<String, Value>> =
        HashMap::new();
    let mut facts: Vec<ReducerFact> = Vec::new();

    let mut sorted: Vec<&RuntimeEventInput> = events.iter().collect();
    sorted.sort_by_key(|e| e.occurred_at);

    for event in sorted {
        if !matches!(event.kind.as_str(), "phase_signal" | "delegation_signal") {
            continue;
        }
        let (Some(ref sid), Some(ref rid)) = (&event.session_id, &event.run_id) else {
            continue;
        };
        for lane in ["delegation", "delegation_update"] {
            let Some(lane_obj) = event.payload.get(lane).and_then(|v| v.as_object()) else {
                continue;
            };
            if !is_run_bound_to_session(conn, rid, sid)? {
                continue;
            }
            let mut occurred_at = match lane_obj.get("observed_at") {
                Some(Value::String(s)) => match parse_iso_utc(s) {
                    Some(dt) => dt,
                    None => continue,
                },
                None | Some(Value::Null) => event.occurred_at,
                _ => continue,
            };
            // The typed envelope passes through Python datetime (microseconds).
            // The nested JSON keeps the engine's original nanoseconds. Compare
            // at envelope precision so an identical stamp is not future-dated.
            if occurred_at.timestamp_micros() > event.occurred_at.timestamp_micros() {
                continue;
            }
            occurred_at = occurred_at.min(event.occurred_at);
            let raw_source = {
                let s = event.source.trim();
                if s.is_empty() {
                    "runtime_event".to_string()
                } else {
                    s.to_string()
                }
            };
            let coord = (raw_source.clone(), rid.clone());
            if !prior_by_run.contains_key(&coord) {
                let st_row = if let Some(cached) = state_cache.get(sid) {
                    cached.clone()
                } else {
                    let loaded: Option<(Option<String>, Option<String>, Option<String>)> = conn
                        .query_row(
                            "SELECT delegation_run_id, delegation_sources_json, delegation_edges_json \
                             FROM live_session_state WHERE session_id = ?1",
                            [sid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    state_cache.insert(sid.clone(), loaded.clone());
                    loaded
                };
                let mut prior_clip = Map::new();
                if let Some((Some(d_rid), Some(sources_raw), _)) = st_row {
                    if d_rid == *rid {
                        if let Ok(Value::Object(clips)) =
                            serde_json::from_str::<Value>(&sources_raw)
                        {
                            if let Some(Value::Object(clip)) = clips.get(&raw_source) {
                                prior_clip = clip.clone();
                            }
                        }
                    }
                }
                prior_by_run.insert(coord.clone(), prior_clip);
            }
            let prior = prior_by_run.get(&coord).cloned().unwrap_or_default();

            if lane == "delegation_update" {
                if event.provider != "claude" {
                    continue;
                }
                let operation = lane_obj
                    .get("operation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let source_event = lane_obj
                    .get("source_event")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let raw_item = lane_obj.get("item").and_then(|v| v.as_object());

                if source_event == "ClaudeModState" && operation == "sync_agents" {
                    let Some(raw_agent_items) = lane_obj.get("items").and_then(|v| v.as_array())
                    else {
                        continue;
                    };
                    if raw_agent_items.len() > DELEGATION_COUNT_LIMIT {
                        continue;
                    }
                    let prior_obs = prior
                        .get("observed_at")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso_utc);
                    if let Some(po) = prior_obs {
                        if occurred_at < po {
                            continue;
                        }
                        if occurred_at == po {
                            occurred_at = po + Duration::microseconds(1);
                        }
                    }
                    let mut prev_map: HashMap<String, Map<String, Value>> = HashMap::new();
                    if let Some(arr) = prior.get("items").and_then(|v| v.as_array()) {
                        for it in arr {
                            if let Some(m) = it.as_object() {
                                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                                    prev_map.insert(id.to_string(), m.clone());
                                }
                            }
                        }
                    }
                    let allowed: HashSet<&str> = ["subagent", "teammate"].into_iter().collect();
                    let mut incoming_agents: Vec<Map<String, Value>> = Vec::new();
                    let mut seen_ids: HashSet<String> = HashSet::new();
                    let mut invalid = false;
                    for raw in raw_agent_items {
                        let Some(rm) = raw.as_object() else {
                            invalid = true;
                            break;
                        };
                        let Some(item) =
                            normalize_delegation_item(rm, occurred_at, &prev_map, Some(&allowed))
                        else {
                            invalid = true;
                            break;
                        };
                        let iid = item["id"].as_str().unwrap_or("").to_string();
                        if seen_ids.insert(iid) {
                            incoming_agents.push(item);
                        }
                    }
                    if invalid {
                        continue;
                    }
                    let prior_items: Vec<Map<String, Value>> = prior
                        .get("items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
                        .unwrap_or_default();
                    let expiry_cutoff =
                        occurred_at - Duration::milliseconds(DELEGATION_DEFAULT_FRESHNESS_MS);
                    let mut preserved_non_agents: Vec<Map<String, Value>> = Vec::new();
                    let mut retired_agents: Vec<Map<String, Value>> = Vec::new();
                    for it in &prior_items {
                        let k = it.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if matches!(k, "subagent" | "teammate") {
                            let pa_id = it.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            if pa_id.is_empty() || seen_ids.contains(pa_id) {
                                continue;
                            }
                            let reg_or_first = it
                                .get("registered_at")
                                .and_then(|v| v.as_str())
                                .and_then(parse_iso_utc)
                                .or_else(|| {
                                    it.get("first_observed_at")
                                        .and_then(|v| v.as_str())
                                        .and_then(parse_iso_utc)
                                });
                            if reg_or_first.is_some_and(|rf| rf > occurred_at) {
                                incoming_agents.push(it.clone());
                            } else {
                                retired_agents.push(terminal_delegation_record(
                                    it,
                                    "completed",
                                    occurred_at,
                                    None,
                                ));
                            }
                        } else {
                            let item_live = it
                                .get("last_live_observed_at")
                                .and_then(|v| v.as_str())
                                .and_then(parse_iso_utc)
                                .or_else(|| {
                                    it.get("first_observed_at")
                                        .and_then(|v| v.as_str())
                                        .and_then(parse_iso_utc)
                                });
                            if item_live.is_some_and(|il| il < expiry_cutoff) {
                                continue;
                            }
                            preserved_non_agents.push(it.clone());
                        }
                    }
                    let mut merged_items = preserved_non_agents;
                    merged_items.extend(incoming_agents);
                    if merged_items.is_empty()
                        && prior_items.is_empty()
                        && retired_agents.is_empty()
                    {
                        continue;
                    }
                    let active_ids: HashSet<String> = merged_items
                        .iter()
                        .filter_map(|it| it.get("id").and_then(|v| v.as_str()).map(str::to_string))
                        .collect();
                    let prior_recent: Vec<Map<String, Value>> = prior
                        .get("recent_items")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_object().cloned())
                                .filter(|m| {
                                    m.get("id")
                                        .and_then(|v| v.as_str())
                                        .is_none_or(|id| !active_ids.contains(id))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let recent_items =
                        merge_recent_delegation_items(&[&prior_recent, &retired_agents]);
                    let (active_count, kinds) = delegation_active_summary(&merged_items);
                    let fresh_vu =
                        occurred_at + Duration::milliseconds(DELEGATION_DEFAULT_FRESHNESS_MS);
                    let prior_vu = prior
                        .get("valid_until")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso_utc);
                    let valid_until = match prior_vu {
                        Some(pvu) if active_count > 0 && pvu > fresh_vu => pvu,
                        _ => fresh_vu,
                    };
                    let val = json!({
                        "authority_class": "provider_runtime",
                        "provider": event.provider,
                        "session_id": sid,
                        "run_id": rid,
                        "count": active_count,
                        "kinds": kinds,
                        "items": merged_items.into_iter().map(Value::Object).collect::<Vec<_>>(),
                        "recent_items": recent_items,
                        "source": raw_source,
                        "observed_at": format_iso_utc(occurred_at),
                        "valid_until": format_iso_utc(valid_until),
                    });
                    let val_json = canonical_value_json(&val);
                    if val_json.len() > MAX_DELEGATION_VALUE_JSON_BYTES {
                        continue;
                    }
                    let val_map = match val {
                        Value::Object(m) => m,
                        _ => unreachable!(),
                    };
                    prior_by_run.insert(coord.clone(), val_map.clone());
                    facts.retain(|f| {
                        !(f.family == "delegation"
                            && f.subject_key == format!("run:{rid}")
                            && f.source == raw_source
                            && f.source_epoch == *rid)
                    });
                    let evidence_hash = canonical_evidence_hash(&Value::Object(val_map.clone()));
                    facts.push(ReducerFact {
                        family: "delegation".to_string(),
                        subject_key: format!("run:{rid}"),
                        source: raw_source.clone(),
                        source_epoch: rid.clone(),
                        source_seq: None,
                        dedupe_key: sha256_hex(&format!(
                            "runtime-delegation:{raw_source}:{}:{rid}",
                            event.dedupe_key
                        )),
                        evidence_hash,
                        value: val_map,
                        observed_at: Some(occurred_at),
                        session_id: Some(sid.clone()),
                        valid_until: Some(valid_until),
                        raw_locator: Some(
                            format!("runtime:{raw_source}:{}", event.dedupe_key)
                                .chars()
                                .take(1024)
                                .collect(),
                        ),
                        value_json: Some(val_json),
                    });
                    continue;
                }

                if matches!(source_event, "TaskCreated" | "TaskCompleted") {
                    let Some(rm) = raw_item else {
                        continue;
                    };
                    let tid_s = rm
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    let kind_s = rm
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    let st_s = rm
                        .get("status")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if tid_s.is_empty()
                        || tid_s.len() > 256
                        || kind_s.is_empty()
                        || kind_s.len() > 32
                        || st_s.is_empty()
                        || st_s.len() > 32
                    {
                        continue;
                    }
                    let membership = lane_obj
                        .get("membership")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if source_event == "TaskCreated"
                        && (operation != "observe"
                            || !matches!(membership, "upsert" | "existing_exact_link_only"))
                    {
                        continue;
                    }
                    if source_event == "TaskCompleted" && operation != "remove" {
                        continue;
                    }
                    let prior_obs = prior
                        .get("observed_at")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso_utc);
                    if let Some(po) = prior_obs {
                        if occurred_at < po {
                            continue;
                        }
                        if occurred_at == po {
                            occurred_at = po + Duration::microseconds(1);
                        }
                    }
                    let mut current_items: Vec<Map<String, Value>> = prior
                        .get("items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
                        .unwrap_or_default();
                    let mut recent_items: Vec<Map<String, Value>> = prior
                        .get("recent_items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
                        .unwrap_or_default();
                    if source_event == "TaskCreated" {
                        let existing_idx = current_items
                            .iter()
                            .position(|it| it.get("id").and_then(|v| v.as_str()) == Some(tid_s));
                        let prev_item = existing_idx
                            .map(|i| current_items[i].clone())
                            .unwrap_or_default();
                        let desc = rm
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(|s| s.chars().take(512).collect::<String>())
                            .or_else(|| {
                                prev_item
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                            });
                        let first_obs = prev_item
                            .get("first_observed_at")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| format_iso_utc(occurred_at));
                        let mut upserted = Map::new();
                        upserted.insert("id".to_string(), json!(tid_s));
                        upserted.insert("kind".to_string(), json!(kind_s));
                        upserted.insert("status".to_string(), json!(st_s));
                        upserted.insert("description".to_string(), json!(desc));
                        upserted.insert("first_observed_at".to_string(), json!(first_obs));
                        upserted.insert(
                            "last_live_observed_at".to_string(),
                            json!(format_iso_utc(occurred_at)),
                        );
                        if rm.get("internal").and_then(|v| v.as_bool()) == Some(true)
                            || (rm.get("internal").is_none()
                                && prev_item.get("internal").and_then(|v| v.as_bool())
                                    == Some(true))
                        {
                            upserted.insert("internal".to_string(), json!(true));
                        }
                        copy_delegation_item_metadata(&mut upserted, rm, Some(&prev_item));
                        recent_items
                            .retain(|it| it.get("id").and_then(|v| v.as_str()) != Some(tid_s));
                        if let Some(idx) = existing_idx {
                            current_items[idx] = upserted;
                        } else if current_items.len() < DELEGATION_COUNT_LIMIT {
                            current_items.push(upserted);
                        }
                    } else {
                        let matched_idx = current_items
                            .iter()
                            .position(|it| it.get("id").and_then(|v| v.as_str()) == Some(tid_s));
                        let prev_item = matched_idx
                            .map(|i| current_items.remove(i))
                            .unwrap_or_default();
                        let desc = rm
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(|s| s.chars().take(512).collect::<String>())
                            .or_else(|| {
                                prev_item
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                            });
                        let first_obs = prev_item
                            .get("first_observed_at")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| format_iso_utc(occurred_at));
                        let mut terminal = Map::new();
                        terminal.insert("id".to_string(), json!(tid_s));
                        terminal.insert(
                            "kind".to_string(),
                            json!(prev_item
                                .get("kind")
                                .and_then(|v| v.as_str())
                                .unwrap_or(kind_s)),
                        );
                        terminal.insert("status".to_string(), json!("completed"));
                        terminal.insert("description".to_string(), json!(desc));
                        terminal.insert("first_observed_at".to_string(), json!(first_obs));
                        terminal.insert("ended_at".to_string(), json!(format_iso_utc(occurred_at)));
                        if rm.get("internal").and_then(|v| v.as_bool()) == Some(true)
                            || (rm.get("internal").is_none()
                                && prev_item.get("internal").and_then(|v| v.as_bool())
                                    == Some(true))
                        {
                            terminal.insert("internal".to_string(), json!(true));
                        }
                        copy_delegation_item_metadata(&mut terminal, rm, Some(&prev_item));
                        recent_items
                            .retain(|it| it.get("id").and_then(|v| v.as_str()) != Some(tid_s));
                        recent_items.push(terminal);
                        if recent_items.len() > DELEGATION_COUNT_LIMIT {
                            let start = recent_items.len() - DELEGATION_COUNT_LIMIT;
                            recent_items = recent_items.split_off(start);
                        }
                    }
                    let (active_count, kinds) = delegation_active_summary(&current_items);
                    let valid_until =
                        occurred_at + Duration::milliseconds(DELEGATION_DEFAULT_FRESHNESS_MS);
                    let recent_val: Option<Vec<Value>> = if recent_items.is_empty() {
                        None
                    } else {
                        Some(recent_items.into_iter().map(Value::Object).collect())
                    };
                    let val = json!({
                        "authority_class": "provider_runtime",
                        "provider": event.provider,
                        "session_id": sid,
                        "run_id": rid,
                        "count": active_count,
                        "kinds": kinds,
                        "items": current_items.into_iter().map(Value::Object).collect::<Vec<_>>(),
                        "recent_items": recent_val,
                        "source": raw_source,
                        "observed_at": format_iso_utc(occurred_at),
                        "valid_until": format_iso_utc(valid_until),
                    });
                    let val_json = canonical_value_json(&val);
                    if val_json.len() > MAX_DELEGATION_VALUE_JSON_BYTES {
                        continue;
                    }
                    let val_map = match val {
                        Value::Object(m) => m,
                        _ => unreachable!(),
                    };
                    prior_by_run.insert(coord.clone(), val_map.clone());
                    facts.retain(|f| {
                        !(f.family == "delegation"
                            && f.subject_key == format!("run:{rid}")
                            && f.source == raw_source
                            && f.source_epoch == *rid)
                    });
                    let evidence_hash = canonical_evidence_hash(&Value::Object(val_map.clone()));
                    facts.push(ReducerFact {
                        family: "delegation".to_string(),
                        subject_key: format!("run:{rid}"),
                        source: raw_source.clone(),
                        source_epoch: rid.clone(),
                        source_seq: None,
                        dedupe_key: sha256_hex(&format!(
                            "runtime-delegation:{raw_source}:{}:{rid}",
                            event.dedupe_key
                        )),
                        evidence_hash,
                        value: val_map,
                        observed_at: Some(occurred_at),
                        session_id: Some(sid.clone()),
                        valid_until: Some(valid_until),
                        raw_locator: Some(
                            format!("runtime:{raw_source}:{}", event.dedupe_key)
                                .chars()
                                .take(1024)
                                .collect(),
                        ),
                        value_json: Some(val_json),
                    });
                    continue;
                }

                // Subagent lifecycle edge (`delegation_lifecycle`)
                let valid_source_event = if operation == "observe" {
                    matches!(
                        source_event,
                        "SubagentStart" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure"
                    ) || (source_event == "SubagentStop"
                        && raw_item
                            .and_then(|m| m.get("status"))
                            .and_then(|v| v.as_str())
                            == Some("waiting"))
                } else {
                    source_event == "SubagentStop"
                };
                let Some(rm) = raw_item else {
                    continue;
                };
                let agent_id = rm.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let status_s = rm.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if lane_obj.get("membership").and_then(|v| v.as_str())
                    != Some("existing_exact_link_only")
                    || !matches!(operation, "observe" | "remove")
                    || !valid_source_event
                    || agent_id.is_empty()
                    || agent_id.len() > 256
                    || status_s.is_empty()
                    || status_s.len() > 32
                    || rm.get("kind").and_then(|v| v.as_str()) != Some("subagent")
                    || lane_obj.get("source_agent_id").and_then(|v| v.as_str()) != Some(agent_id)
                {
                    continue;
                }
                let mut clean_item = rm.clone();
                clean_item.insert("id".to_string(), json!(agent_id));
                clean_item.insert("kind".to_string(), json!("subagent"));
                clean_item.insert("status".to_string(), json!(status_s));
                if clean_item.get("internal").is_some_and(Value::is_null) {
                    clean_item.remove("internal");
                }
                if let Some(d) = rm.get("description").and_then(|v| v.as_str()) {
                    let trunc: String = d.chars().take(512).collect();
                    clean_item.insert("description".to_string(), json!(trunc));
                }
                copy_delegation_item_metadata(&mut clean_item, rm, None);
                if let Some(tci) = rm.get("parent_tool_call_id") {
                    if let Some(s) = tci.as_str().filter(|s| !s.is_empty() && s.len() <= 256) {
                        clean_item.insert("parent_tool_call_id".to_string(), json!(s));
                    } else {
                        clean_item.remove("parent_tool_call_id");
                    }
                }
                if let Some(prog) = rm.get("native_progress").filter(|v| !v.is_null()) {
                    let Some(pm) = prog.as_object() else {
                        continue;
                    };
                    let Some(validated) =
                        longhouse_catalog_core::runtime_events::validate_delegation_progress(pm)
                    else {
                        continue;
                    };
                    clean_item.insert("native_progress".to_string(), Value::Object(validated));
                }
                let agent_coord = (raw_source.clone(), rid.clone(), agent_id.to_string());
                let subject_key = format!("run:{rid}:agent:{agent_id}");
                if operation == "remove" {
                    removed_lifecycle.insert(agent_coord.clone(), Some(occurred_at));
                    let mut rem = Map::new();
                    rem.insert("operation".to_string(), json!("remove"));
                    rem.insert(
                        "observed_at".to_string(),
                        json!(format_iso_utc(occurred_at)),
                    );
                    lifecycle_by_agent.insert(agent_coord.clone(), rem);
                    facts.retain(|f| {
                        !(f.family == "delegation_lifecycle"
                            && f.subject_key == subject_key
                            && f.source == raw_source
                            && f.source_epoch == *rid
                            && f.value.get("operation").and_then(|v| v.as_str()) == Some("observe")
                            && matches!(
                                f.value.get("source_event").and_then(|v| v.as_str()),
                                Some(
                                    "PreToolUse"
                                        | "PostToolUse"
                                        | "PostToolUseFailure"
                                        | "SubagentStop"
                                )
                            ))
                    });
                } else {
                    if !lifecycle_by_agent.contains_key(&agent_coord) {
                        let mut decoded = Map::new();
                        if let Some(Some((Some(d_rid), _, Some(edges_raw)))) = state_cache.get(sid)
                        {
                            if d_rid == rid {
                                if let Ok(Value::Object(edges)) =
                                    serde_json::from_str::<Value>(edges_raw)
                                {
                                    if let Some(Value::Object(cand)) = edges.get(agent_id) {
                                        let cand_src = cand
                                            .get("source")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or(&raw_source);
                                        if cand_src == raw_source {
                                            decoded = cand.clone();
                                        }
                                    }
                                }
                            }
                        }
                        lifecycle_by_agent.insert(agent_coord.clone(), decoded);
                    }
                    let existing_payload = lifecycle_by_agent
                        .get(&agent_coord)
                        .cloned()
                        .unwrap_or_default();
                    if matches!(
                        source_event,
                        "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "SubagentStop"
                    ) {
                        if !removed_lifecycle.contains_key(&agent_coord) {
                            let rem_at =
                                if existing_payload.get("operation").and_then(|v| v.as_str())
                                    == Some("remove")
                                {
                                    Some(
                                        existing_payload
                                            .get("observed_at")
                                            .and_then(|v| v.as_str())
                                            .and_then(parse_iso_utc)
                                            .unwrap_or(occurred_at),
                                    )
                                } else {
                                    None
                                };
                            removed_lifecycle.insert(agent_coord.clone(), rem_at);
                        }
                        if let Some(Some(rem_at)) = removed_lifecycle.get(&agent_coord) {
                            let prior_obs = prior
                                .get("observed_at")
                                .and_then(|v| v.as_str())
                                .and_then(parse_iso_utc);
                            if prior_obs.is_none_or(|po| po <= *rem_at) {
                                continue;
                            }
                        }
                    }
                    let existing_item: Map<String, Value> =
                        if existing_payload.get("operation").and_then(|v| v.as_str())
                            == Some("observe")
                        {
                            existing_payload
                                .get("item")
                                .and_then(|v| v.as_object())
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            Map::new()
                        };
                    let prior_item: Map<String, Value> = prior
                        .get("items")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| {
                            arr.iter().find_map(|it| {
                                let m = it.as_object()?;
                                if m.get("kind").and_then(|v| v.as_str()) == Some("subagent")
                                    && m.get("id").and_then(|v| v.as_str()) == Some(agent_id)
                                {
                                    Some(m.clone())
                                } else {
                                    None
                                }
                            })
                        })
                        .unwrap_or_default();
                    let mut fallback_item = prior_item.clone();
                    for (k, v) in &existing_item {
                        fallback_item.insert(k.clone(), v.clone());
                    }
                    if !clean_item.get("description").is_some_and(Value::is_string) {
                        if let Some(d) = fallback_item.get("description").and_then(|v| v.as_str()) {
                            let trunc: String = d.chars().take(512).collect();
                            clean_item.insert("description".to_string(), json!(trunc));
                        }
                    }
                    if !clean_item.contains_key("parent_tool_call_id") {
                        if let Some(tci) = fallback_item
                            .get("parent_tool_call_id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty() && s.len() <= 256)
                        {
                            clean_item.insert("parent_tool_call_id".to_string(), json!(tci));
                        }
                    }
                    copy_delegation_item_metadata(&mut clean_item, rm, Some(&fallback_item));

                    let prior_progress = prior_item
                        .get("native_progress")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();
                    let existing_progress = existing_item
                        .get("native_progress")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();
                    let mut merged_progress = prior_progress.clone();
                    let prior_prog_at = prior_progress
                        .get("observed_at")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso_utc);
                    let existing_prog_at = existing_progress
                        .get("observed_at")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso_utc);
                    if !existing_progress.is_empty() {
                        if prior_prog_at
                            .zip(existing_prog_at)
                            .is_some_and(|(pa, ea)| pa > ea)
                        {
                            for key in ["current_tool", "last_intent", "tool_count"] {
                                if let Some(v) = existing_progress.get(key) {
                                    if !prior_progress.contains_key(key) {
                                        merged_progress.insert(key.to_string(), v.clone());
                                    }
                                }
                            }
                        } else {
                            for (k, v) in &existing_progress {
                                merged_progress.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    let raw_progress = rm.get("native_progress").and_then(|v| v.as_object());
                    if let Some(rp) = raw_progress {
                        if rp
                            .get("current_tool")
                            .and_then(|v| v.as_str())
                            .is_none_or(str::is_empty)
                        {
                            merged_progress.remove("current_tool");
                        }
                    }
                    if let Some(incoming_prog) = clean_item
                        .get("native_progress")
                        .and_then(|v| v.as_object())
                    {
                        for (k, v) in incoming_prog {
                            merged_progress.insert(k.clone(), v.clone());
                        }
                    }
                    if source_event == "PreToolUse"
                        && raw_progress
                            .and_then(|rp| rp.get("tool_count"))
                            .is_none_or(Value::is_null)
                    {
                        let prev_count = merged_progress
                            .get("tool_count")
                            .and_then(|v| v.as_i64())
                            .filter(|&n| n >= 0)
                            .unwrap_or(0);
                        merged_progress.insert("tool_count".to_string(), json!(prev_count + 1));
                    }
                    if !merged_progress.is_empty() {
                        clean_item.insert(
                            "native_progress".to_string(),
                            Value::Object(sanitize_delegation_progress(&merged_progress)),
                        );
                    }

                    facts.retain(|f| {
                        !(f.family == "delegation_lifecycle"
                            && f.subject_key == subject_key
                            && f.source == raw_source
                            && f.source_epoch == *rid)
                    });
                }
                let val = json!({
                    "authority_class": "provider_runtime",
                    "provider": event.provider,
                    "session_id": sid,
                    "run_id": rid,
                    "source": raw_source,
                    "observed_at": format_iso_utc(occurred_at),
                    "operation": operation,
                    "item": clean_item,
                    "source_event": source_event,
                });
                let val_json = canonical_value_json(&val);
                if val_json.len() > MAX_VALUE_JSON_BYTES {
                    continue;
                }
                let val_map = match val {
                    Value::Object(m) => m,
                    _ => unreachable!(),
                };
                if operation == "observe" {
                    lifecycle_by_agent.insert(agent_coord, val_map.clone());
                }
                let evidence_hash = canonical_evidence_hash(&Value::Object(val_map.clone()));
                facts.push(ReducerFact {
                    family: "delegation_lifecycle".to_string(),
                    subject_key,
                    source: raw_source.clone(),
                    source_epoch: rid.clone(),
                    source_seq: None,
                    dedupe_key: sha256_hex(&format!(
                        "runtime-delegation-edge:{raw_source}:{}:{rid}",
                        event.dedupe_key
                    )),
                    evidence_hash,
                    value: val_map,
                    observed_at: Some(occurred_at),
                    session_id: Some(sid.clone()),
                    valid_until: None,
                    raw_locator: Some(
                        format!("runtime:{raw_source}:{}", event.dedupe_key)
                            .chars()
                            .take(1024)
                            .collect(),
                    ),
                    value_json: Some(val_json),
                });
                continue;
            }

            // Full delegation registry snapshot (`lane == "delegation"`)
            let mut prev_map: HashMap<String, Map<String, Value>> = HashMap::new();
            if let Some(arr) = prior.get("items").and_then(|v| v.as_array()) {
                for it in arr {
                    if let Some(m) = it.as_object() {
                        if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                            prev_map.insert(id.to_string(), m.clone());
                        }
                    }
                }
            }
            let mut kinds = Map::new();
            let mut items_opt: Option<Vec<Map<String, Value>>> = None;
            let mut retired_from_notifs: Vec<Map<String, Value>> = Vec::new();
            let count: i64;

            if let Some(raw_items) = lane_obj.get("items").and_then(|v| v.as_array()) {
                if raw_items.len() > DELEGATION_COUNT_LIMIT {
                    continue;
                }
                let mut items = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                let mut invalid = false;
                for raw in raw_items {
                    let Some(rm) = raw.as_object() else {
                        invalid = true;
                        break;
                    };
                    let Some(it) = normalize_delegation_item(rm, occurred_at, &prev_map, None)
                    else {
                        invalid = true;
                        break;
                    };
                    let iid = it["id"].as_str().unwrap_or("").to_string();
                    if seen.insert(iid) {
                        items.push(it);
                    }
                }
                if invalid {
                    continue;
                }
                if !items.is_empty() {
                    let (by_tid, by_tui) = load_recent_terminal_task_notifications(
                        conn,
                        sid,
                        occurred_at - Duration::seconds(DELEGATION_TERMINAL_CLOCK_SKEW_SECS),
                    )?;
                    if !by_tid.is_empty() || !by_tui.is_empty() {
                        let mut remaining = Vec::new();
                        for it in items {
                            let hit = it
                                .get("id")
                                .and_then(|v| v.as_str())
                                .and_then(|id| by_tid.get(id))
                                .or_else(|| {
                                    it.get("parent_tool_call_id")
                                        .and_then(|v| v.as_str())
                                        .and_then(|tci| by_tui.get(tci))
                                });
                            if let Some((notif_at, norm_st, summary)) = hit {
                                retired_from_notifs.push(terminal_delegation_record(
                                    &it,
                                    norm_st,
                                    *notif_at,
                                    summary.as_deref(),
                                ));
                            } else {
                                remaining.push(it);
                            }
                        }
                        items = remaining;
                    }
                }
                let (c, km) = delegation_active_summary(&items);
                count = c;
                kinds = km;
                items_opt = Some(items);
            } else {
                let mut sum: i64 = 0;
                if let Some(rk) = lane_obj.get("kinds").and_then(|v| v.as_object()) {
                    for (k, v) in rk.iter().take(DELEGATION_KIND_LIMIT) {
                        if !k.is_empty() {
                            if let Some(amt) = v
                                .as_i64()
                                .filter(|&n| n > 0 && n <= DELEGATION_COUNT_LIMIT as i64)
                            {
                                kinds.insert(k.clone(), json!(amt));
                                sum += amt;
                            }
                        }
                    }
                }
                count = lane_obj
                    .get("count")
                    .and_then(|v| v.as_i64())
                    .filter(|&n| n >= 0 && n <= DELEGATION_COUNT_LIMIT as i64)
                    .unwrap_or(sum);
            }

            let mut snap_recent: Option<Vec<Map<String, Value>>> = None;
            if let Some(raw_recent) = lane_obj.get("recent_items").and_then(|v| v.as_array()) {
                if raw_recent.len() <= DELEGATION_COUNT_LIMIT {
                    let mut rec_list = Vec::new();
                    for raw in raw_recent {
                        let Some(rm) = raw.as_object() else { continue };
                        let st = rm.get("status").and_then(|v| v.as_str()).unwrap_or("");
                        if !matches!(st, "completed" | "failed" | "cancelled" | "aborted") {
                            continue;
                        }
                        let id = rm.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let kind = rm.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if id.trim().is_empty()
                            || id.len() > 256
                            || kind.trim().is_empty()
                            || kind.len() > 32
                        {
                            continue;
                        }
                        let mut term = Map::new();
                        term.insert("id".to_string(), json!(id));
                        term.insert("kind".to_string(), json!(kind));
                        term.insert("status".to_string(), json!(st));
                        if let Some(d) = rm.get("description").and_then(|v| v.as_str()) {
                            term.insert("description".to_string(), json!(d));
                        }
                        if let Some(e_val) = rm.get("ended_at").filter(|v| !v.is_null()) {
                            let Some(e_dt) = e_val.as_str().and_then(parse_iso_utc) else {
                                continue;
                            };
                            term.insert("ended_at".to_string(), json!(format_iso_utc(e_dt)));
                        }
                        if let Some(reg_val) = rm.get("registered_at").filter(|v| !v.is_null()) {
                            let Some(reg_dt) = reg_val.as_str().and_then(parse_iso_utc) else {
                                continue;
                            };
                            term.insert("registered_at".to_string(), json!(format_iso_utc(reg_dt)));
                        }
                        term.insert(
                            "first_observed_at".to_string(),
                            json!(format_iso_utc(occurred_at)),
                        );
                        copy_delegation_item_metadata(&mut term, rm, None);
                        for (k, bound) in [
                            ("parent_tool_call_id", 256usize),
                            ("native_child_id", 256),
                            ("native_child_source_path", 2048),
                        ] {
                            if let Some(s) = rm
                                .get(k)
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty() && s.len() <= bound)
                            {
                                term.insert(k.to_string(), json!(s));
                            }
                        }
                        rec_list.push(term);
                    }
                    if !rec_list.is_empty() || raw_recent.is_empty() {
                        snap_recent = Some(rec_list);
                    }
                }
            }
            let active_ids: HashSet<String> = items_opt
                .as_ref()
                .map(|its| {
                    its.iter()
                        .filter_map(|it| it.get("id").and_then(|v| v.as_str()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let prior_recent: Vec<Map<String, Value>> = prior
                .get("recent_items")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_object().cloned())
                        .filter(|m| {
                            m.get("id")
                                .and_then(|v| v.as_str())
                                .is_none_or(|id| !active_ids.contains(id))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let recent_val = if let Some(sr) = snap_recent {
                let mut filtered: Vec<Map<String, Value>> = sr
                    .into_iter()
                    .filter(|m| {
                        m.get("id")
                            .and_then(|v| v.as_str())
                            .is_none_or(|id| !active_ids.contains(id))
                    })
                    .collect();
                filtered.extend(retired_from_notifs);
                merge_recent_delegation_items(&[&prior_recent, &filtered])
            } else if !prior_recent.is_empty() || !retired_from_notifs.is_empty() {
                merge_recent_delegation_items(&[&prior_recent, &retired_from_notifs])
            } else {
                None
            };
            let freshness =
                delegation_freshness_window(lane_obj.get("freshness_ms").and_then(|v| v.as_i64()));
            let valid_until = occurred_at + freshness;
            let mut val_map = Map::new();
            val_map.insert("authority_class".to_string(), json!("provider_runtime"));
            val_map.insert("provider".to_string(), json!(event.provider));
            val_map.insert("session_id".to_string(), json!(sid));
            val_map.insert("run_id".to_string(), json!(rid));
            val_map.insert("count".to_string(), json!(count));
            val_map.insert("kinds".to_string(), Value::Object(kinds));
            val_map.insert(
                "items".to_string(),
                match items_opt {
                    Some(its) => Value::Array(its.into_iter().map(Value::Object).collect()),
                    None => Value::Null,
                },
            );
            val_map.insert("recent_items".to_string(), json!(recent_val));
            val_map.insert("source".to_string(), json!(raw_source));
            val_map.insert(
                "observed_at".to_string(),
                json!(format_iso_utc(occurred_at)),
            );
            val_map.insert(
                "valid_until".to_string(),
                json!(format_iso_utc(valid_until)),
            );
            if lane_obj.get("blocks_parent").and_then(|v| v.as_bool()) == Some(true) && count > 0 {
                val_map.insert("blocks_parent".to_string(), json!(true));
            }
            let val = Value::Object(val_map.clone());
            let val_json = canonical_value_json(&val);
            if val_json.len() > MAX_DELEGATION_VALUE_JSON_BYTES {
                continue;
            }
            let prior_obs = prior
                .get("observed_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_utc);
            if prior_obs.is_none_or(|po| occurred_at >= po) {
                prior_by_run.insert(coord.clone(), val_map.clone());
            }
            let evidence_hash = canonical_evidence_hash(&val);
            facts.push(ReducerFact {
                family: "delegation".to_string(),
                subject_key: format!("run:{rid}"),
                source: raw_source.clone(),
                source_epoch: rid.clone(),
                source_seq: None,
                dedupe_key: sha256_hex(&format!(
                    "runtime-delegation:{raw_source}:{}:{rid}",
                    event.dedupe_key
                )),
                evidence_hash,
                value: val_map,
                observed_at: Some(occurred_at),
                session_id: Some(sid.clone()),
                valid_until: Some(valid_until),
                raw_locator: Some(
                    format!("runtime:{raw_source}:{}", event.dedupe_key)
                        .chars()
                        .take(1024)
                        .collect(),
                ),
                value_json: Some(val_json),
            });
        }
    }
    Ok(facts)
}

// A failed run or dead provider may not have appended a transcript error line.
// Preserve every observed terminal failure on the same bounded timeline path
// as hook errors. A disconnect, an interrupted turn or a missing heartbeat is
// never a failure.
fn runtime_timeline_failure(ev: &RuntimeEventInput) -> Option<Map<String, Value>> {
    if let Some(raw) = ev
        .payload
        .get("provider_failure")
        .and_then(Value::as_object)
    {
        return sanitize_runtime_failure(raw, ev.occurred_at);
    }
    if ev.kind != "terminal_signal" || ev.payload.get("terminal_state")?.as_str()? != "run_failed" {
        return None;
    }
    let exit_status = exit_status_for_terminal("run_failed", &ev.payload);
    let detail = ev
        .payload
        .get("stderr_tail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reason = ev
        .payload
        .get("terminal_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let error_text: String = if exit_status == "provider_crashed" && detail.is_none() {
        "The agent stopped unexpectedly before the turn finished.".to_string()
    } else if let Some(d) = detail {
        d.chars().take(2000).collect()
    } else if let Some(r) = reason.filter(|r| *r != "run_failed") {
        r.chars().take(2000).collect()
    } else if exit_status != "run_failed" {
        exit_status.clone()
    } else {
        "The agent stopped with an error before the turn finished.".to_string()
    };
    let mut m = Map::new();
    m.insert("at".into(), json!(format_iso_utc(ev.occurred_at)));
    m.insert("source".into(), json!("runtime"));
    m.insert("error_type".into(), json!(exit_status));
    m.insert("error".into(), json!(error_text));
    m.insert("terminal".into(), json!(true));
    if let Some(cls) = longhouse_catalog_core::provider_failure::failure_class_of_code(
        m.get("error_type").and_then(Value::as_str),
    ) {
        m.insert("failure_class".into(), json!(cls));
    }
    Some(m)
}

fn build_runtime_meta_facts(
    conn: &Connection,
    events: &[RuntimeEventInput],
) -> Result<Vec<ReducerFact>, StoreError> {
    let mut sorted: Vec<&RuntimeEventInput> = events.iter().collect();
    sorted.sort_by_key(|e| e.occurred_at);
    let mut candidates = Vec::new();
    let mut session_ids: HashSet<String> = HashSet::new();
    for ev in sorted {
        let Some(ref sid) = ev.session_id else {
            continue;
        };
        let has_usage = ev
            .payload
            .get("session_usage")
            .is_some_and(Value::is_object);
        let has_crons = ev.payload.get("session_crons").is_some_and(Value::is_array);
        let has_mode = ev
            .payload
            .get("permission_mode")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        let failure = runtime_timeline_failure(ev);
        if has_usage || has_crons || has_mode || failure.is_some() {
            candidates.push((ev, failure));
            session_ids.insert(sid.clone());
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut state_by_session: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut sorted_sids: Vec<String> = session_ids.into_iter().collect();
    sorted_sids.sort();
    for chunk in sorted_sids.chunks(500) {
        let ph: String = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "SELECT session_id, runtime_meta_json FROM live_session_state \
             WHERE session_id IN ({ph}) AND runtime_meta_json IS NOT NULL"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(StoreError::from)?;
        for row in rows {
            let (sid, raw) = row.map_err(StoreError::from)?;
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&raw) {
                state_by_session.insert(sid, m);
            }
        }
    }

    let mut dirty: BTreeMap<String, (DateTime<Utc>, String)> = BTreeMap::new();
    for (ev, failure) in candidates {
        let sid = ev.session_id.as_deref().unwrap();
        let occurred_at = ev.occurred_at;
        let mut st = state_by_session.get(sid).cloned().unwrap_or_default();
        let mut changed = false;

        if let Some(raw_usage) = ev.payload.get("session_usage").and_then(|v| v.as_object()) {
            if let Some(clean_usage) = sanitize_runtime_usage(raw_usage) {
                let existing_at = st
                    .get("session_usage_at")
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso_utc);
                if existing_at.is_none_or(|ea| occurred_at >= ea) {
                    st.insert("session_usage".to_string(), Value::Object(clean_usage));
                    st.insert(
                        "session_usage_at".to_string(),
                        json!(format_iso_utc(occurred_at)),
                    );
                    changed = true;
                }
            }
        }
        if let Some(raw_crons) = ev.payload.get("session_crons").and_then(|v| v.as_array()) {
            let clean_crons = sanitize_runtime_crons(raw_crons);
            let existing_at = st
                .get("session_crons_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_utc);
            if existing_at.is_none_or(|ea| occurred_at >= ea) {
                st.insert("session_crons".to_string(), Value::Array(clean_crons));
                st.insert(
                    "session_crons_at".to_string(),
                    json!(format_iso_utc(occurred_at)),
                );
                changed = true;
            }
        }
        if let Some(raw_mode) = ev
            .payload
            .get("permission_mode")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clean_mode: String = raw_mode.chars().take(64).collect();
            let existing_at = st
                .get("permission_mode_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_utc);
            if existing_at.is_none_or(|ea| occurred_at >= ea) {
                st.insert("permission_mode".to_string(), json!(clean_mode));
                st.insert(
                    "permission_mode_at".to_string(),
                    json!(format_iso_utc(occurred_at)),
                );
                changed = true;
            }
        }
        if let Some(fail) = failure {
            let mut known: Vec<Map<String, Value>> = st
                .get("provider_failures")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
                .unwrap_or_default();
            let at_dt = fail
                .get("at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_utc);
            let at_s = fail.get("at").and_then(|v| v.as_str()).unwrap_or("");
            let err_s = fail.get("error").and_then(|v| v.as_str()).unwrap_or("");
            let already_known = known.iter().any(|it| {
                let it_dt = it
                    .get("at")
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso_utc);
                let same_time = match (it_dt, at_dt) {
                    (Some(a), Some(b)) => a == b,
                    _ => it.get("at").and_then(|v| v.as_str()) == Some(at_s),
                };
                same_time && it.get("error").and_then(|v| v.as_str()).unwrap_or("") == err_s
            });
            if !already_known {
                known.push(fail);
                known.sort_by(|a, b| {
                    let da = a.get("at").and_then(|v| v.as_str()).and_then(parse_iso_utc);
                    let db = b.get("at").and_then(|v| v.as_str()).and_then(parse_iso_utc);
                    match (da, db) {
                        (Some(ta), Some(tb)) => ta.cmp(&tb),
                        _ => {
                            let sa = a.get("at").and_then(|v| v.as_str()).unwrap_or("");
                            let sb = b.get("at").and_then(|v| v.as_str()).unwrap_or("");
                            sa.cmp(sb)
                        }
                    }
                });
                if known.len() > RUNTIME_FAILURES_KEPT {
                    known = known.split_off(known.len() - RUNTIME_FAILURES_KEPT);
                }
                st.insert(
                    "provider_failures".to_string(),
                    Value::Array(known.into_iter().map(Value::Object).collect()),
                );
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let existing_obs = st
            .get("observed_at")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_utc);
        let latest_obs = match existing_obs {
            Some(eo) if eo > occurred_at => eo,
            _ => occurred_at,
        };
        st.insert("session_id".to_string(), json!(sid));
        st.insert("observed_at".to_string(), json!(format_iso_utc(latest_obs)));
        state_by_session.insert(sid.to_string(), st);
        let suffix = if ev.dedupe_key.is_empty() {
            "-".to_string()
        } else {
            ev.dedupe_key.clone()
        };
        dirty.insert(sid.to_string(), (latest_obs, suffix));
    }

    let mut facts = Vec::new();
    for (sid, (obs_at, suffix)) in dirty {
        let Some(vm) = state_by_session.remove(&sid) else {
            continue;
        };
        let val = Value::Object(vm.clone());
        let val_json = canonical_value_json(&val);
        if val_json.len() > MAX_VALUE_JSON_BYTES {
            continue;
        }
        let evidence_hash = canonical_evidence_hash(&val);
        facts.push(ReducerFact {
            family: "runtime_meta".to_string(),
            subject_key: format!("session:{sid}"),
            source: "runtime_meta".to_string(),
            source_epoch: String::new(),
            source_seq: None,
            dedupe_key: sha256_hex(&format!(
                "runtime-meta:{sid}:{suffix}:{}",
                format_iso_utc(obs_at)
            )),
            evidence_hash,
            value: vm,
            observed_at: Some(obs_at),
            session_id: Some(sid.clone()),
            valid_until: None,
            raw_locator: Some(
                format!("runtime_meta:{sid}:{suffix}")
                    .chars()
                    .take(1024)
                    .collect(),
            ),
            value_json: Some(val_json),
        });
    }
    Ok(facts)
}

impl CatalogWriteStore {
    /// Mirrors `LiveCatalogStore.apply_session_runtime`.
    pub fn apply_session_runtime(
        conn: &Connection,
        events: &[RuntimeEventInput],
        owner_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        if let Some(oid) = owner_id {
            let expected = oid.to_string();
            let mut checked: HashSet<&str> = HashSet::new();
            for event in events {
                if let Some(ref sid) = event.session_id {
                    if checked.insert(sid.as_str())
                        && session_belongs_to_other_owner(conn, sid, &expected)?
                    {
                        return Ok(json!({
                            "forbidden": true,
                            "message": "Runtime event targets a session owned by a different user.",
                        }));
                    }
                }
            }
        }
        let observed_at = Utc::now();
        let now_ts = format_sqlite_naive_utc(observed_at);

        let mut updated_runtime_keys: Vec<String> = Vec::new();
        let mut ignored: usize = 0;
        let mut published_previews: Vec<Value> = Vec::new();

        for event in events {
            if !is_known_runtime_event_kind(&event.kind) {
                ignored += 1;
                continue;
            }
            let overlay_stream = is_pi_print_stream_event(event)
                || is_omp_print_stream_event(event)
                || is_claude_print_live_text_event(event);
            let obs_id = format!("live:{}:{}", event.source, event.dedupe_key);
            let publication = live_preview_publication_from_runtime_event(event, &obs_id);
            let preview_cand = publication.as_ref().map(|(cand, _)| cand);
            let preview_rejected = match preview_cand {
                Some(cand) => !upsert_live_session_live_preview(conn, cand, &now_ts)?,
                None => false,
            };
            if let Some((cand, preview_payload)) = publication.as_ref() {
                let age_ms = (observed_at - cand.preview_observed_at)
                    .num_milliseconds()
                    .max(0) as f64;
                published_previews.push(json!({
                    "session_id": cand.session_id,
                    "provider": event.provider,
                    "source": cand.source,
                    "turn_key": cand.turn_key,
                    "last_observation_id": cand.last_observation_id,
                    "seq": cand.seq,
                    "age_ms": age_ms,
                    "text_len": cand.preview_text.chars().count(),
                    "complete": cand.provisional_complete,
                    "transcript_preview": preview_payload,
                }));
            }
            let mut outcome = if overlay_stream {
                if preview_rejected {
                    "ignored"
                } else {
                    "stored_live_overlay"
                }
            } else {
                reduce_runtime_event(conn, event, &now_ts)?
            };
            if event.kind == "terminal_signal"
                && expire_live_interactions_for_terminal(conn, event, &now_ts)? > 0
            {
                outcome = "applied";
            } else if outcome == "applied"
                && matches!(event.kind.as_str(), "phase_signal" | "progress_signal")
            {
                maybe_expire_pending_interaction_after_phase_or_progress(conn, event, &now_ts)?;
            }
            if outcome == "ignored" {
                ignored += 1;
            }
            if matches!(outcome, "applied" | "stored_live_overlay")
                && !updated_runtime_keys.contains(&event.runtime_key)
            {
                updated_runtime_keys.push(event.runtime_key.clone());
            }
        }

        let liveness_events: Vec<&RuntimeEventInput> = events
            .iter()
            .filter(|e| {
                is_known_runtime_event_kind(&e.kind) && !is_stateless_runtime_event_kind(&e.kind)
            })
            .collect();
        touch_live_sessions_from_runtime_events(conn, &liveness_events, observed_at)?;

        upsert_binding_aliases(conn, events, observed_at)?;
        let console_next_turns = settle_console_turns_from_runtime(conn, events, observed_at)?;
        apply_cwd_and_branch_updates(conn, events, owner_id)?;

        let commit_seq = CatalogWriteStore::advance_commit_seq(conn, observed_at)?;
        let updated_set: HashSet<String> = updated_runtime_keys.iter().cloned().collect();
        let activity_facts = build_runtime_activity_facts(conn, events, &updated_set)?;
        let delegation_facts = build_runtime_delegation_facts(conn, events)?;
        let meta_facts = build_runtime_meta_facts(conn, events)?;
        let delegation_promoted = delegation_facts.len();

        let mut all_facts: Vec<ReducerFact> =
            Vec::with_capacity(activity_facts.len() + delegation_facts.len() + meta_facts.len());
        all_facts.extend(activity_facts);
        all_facts.extend(delegation_facts);
        all_facts.extend(meta_facts);

        let mut event_sids: Vec<String> = events
            .iter()
            .filter_map(|e| e.session_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        event_sids.sort();

        let mut runtime_asserted: HashMap<String, DateTime<Utc>> = HashMap::new();
        for chunk in event_sids.chunks(500) {
            let ph: String = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let q = format!(
                "SELECT session_id, last_asserted_at FROM live_runtime_state \
                 WHERE session_id IN ({ph}) AND last_asserted_at IS NOT NULL"
            );
            let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(StoreError::from)?;
            for row in rows {
                let (sid, raw_at) = row.map_err(StoreError::from)?;
                if let Some(dt) = parse_sqlite_utc(&raw_at) {
                    runtime_asserted
                        .entry(sid)
                        .and_modify(|prev| {
                            if dt > *prev {
                                *prev = dt;
                            }
                        })
                        .or_insert(dt);
                }
            }
        }

        let written = if !all_facts.is_empty() || !runtime_asserted.is_empty() {
            apply_state_from_facts(
                conn,
                &all_facts,
                observed_at,
                commit_seq,
                Some(&runtime_asserted),
                None,
            )?
        } else {
            StateWriteResult::default()
        };

        Ok(json!({
            "accepted": events.len(),
            "duplicates": 0,
            "updated_runtime_keys": updated_runtime_keys,
            "ignored": ignored,
            "commit_seq": commit_seq.to_string(),
            "console_next_turns": console_next_turns,
            "live_previews": published_previews,
            "activity_facts": {
                "changed_heads": written.changed_heads(),
                "duplicates": written.duplicates,
                "stale": written.stale,
                "conflicts": written.conflicts,
            },
            "delegation_facts": {
                "promoted": delegation_promoted,
            },
        }))
    }
}

/// One session's journaled events, in the order the machine recorded them.
pub(crate) struct JournalBatch {
    pub id: Uuid,
    pub owner: i64,
    /// Sequence and raw JSON of each event.
    pub rows: Vec<(i64, String)>,
}

/// Apply a batch in order inside the caller's transaction, with one receipt per
/// event. It stops after an event whose turn is not here yet (`deferred`), and
/// before one it may not write: the machine sends those again, and nothing may
/// overtake them. Events without a receipt were not applied.
pub(crate) fn apply_journal_batch(
    conn: &Connection,
    events: &[RuntimeEventInput],
    batch: &JournalBatch,
) -> Result<Value, StoreError> {
    let mut receipts: Vec<Value> = Vec::with_capacity(events.len());
    let mut counts = [0i64; 3];
    let mut updated: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut turns: Vec<Value> = Vec::new();
    let mut previews: Vec<Value> = Vec::new();
    let mut commit_seq: Option<i64> = None;
    for (event, (seq, raw)) in events.iter().zip(&batch.rows) {
        let (mut result, status) =
            apply_journal_event(conn, event, batch.owner, batch.id, *seq, raw)?;
        if result.get("forbidden").is_some() {
            if receipts.is_empty() {
                return Ok(result);
            }
            break;
        }
        for (total, key) in counts.iter_mut().zip(["accepted", "duplicates", "ignored"]) {
            *total += result[key].as_i64().unwrap_or(0);
        }
        let mut take = |key: &str| match result[key].take() {
            Value::Array(items) => items,
            _ => Vec::new(),
        };
        updated.extend(
            take("updated_runtime_keys")
                .into_iter()
                .filter(|key| key.as_str().is_some_and(|key| seen.insert(key.to_string()))),
        );
        turns.extend(take("console_next_turns"));
        previews.extend(take("live_previews"));
        let commit = result["commit_seq"].as_str().and_then(|c| c.parse().ok());
        commit_seq = commit_seq.max(commit);
        receipts.push(json!([seq, status]));
        if status == "deferred" {
            break;
        }
    }
    let [accepted, duplicates, ignored] = counts;
    Ok(json!({
        "accepted": accepted,
        "duplicates": duplicates,
        "ignored": ignored,
        "updated_runtime_keys": updated,
        "console_next_turns": turns,
        "live_previews": previews,
        "commit_seq": commit_seq.map(|seq| seq.to_string()),
        "journal": {"id": batch.id.to_string(), "receipts": receipts},
    }))
}

// The writer transaction covers both the effects and their receipt. A lost
// response must not replay a wake, a command answer or a terminal transition.
fn apply_journal_event(
    conn: &Connection,
    event: &RuntimeEventInput,
    owner: i64,
    journal: Uuid,
    seq: i64,
    raw: &str,
) -> Result<(Value, String), StoreError> {
    let device = event.device_id.as_deref().unwrap_or_default();
    let id = journal.to_string();
    let hash = sha256_hex(raw);
    let previous: Option<(String, String, String, Option<String>)> = conn
        .query_row(
            "SELECT event_hash, disposition, commit_seq, successor_id FROM execution_receipts
         WHERE owner_id=?1 AND device_id=?2 AND journal_id=?3 AND seq=?4",
            params![owner, device, id, seq],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let unapplied = json!({"accepted":0,"duplicates":0,"ignored":1,"updated_runtime_keys":[]});
    let turn_exists = || -> Result<bool, StoreError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM live_console_turns WHERE run_id=?1 AND session_id=?2 AND thread_id=?3 AND provider=?4 AND device_id=?5)",
            params![event.run_id,event.session_id,event.thread_id,event.provider,device],
            |r| r.get(0),
        )?)
    };
    if let Some((digest, status, commit, successor)) = previous {
        if hash != digest {
            return Ok((unapplied, "conflict".into()));
        }
        // A terminal can precede its turn. Its runtime projection already
        // committed, so only complete the missing settlement on retry.
        if status == "deferred" && turn_exists()? {
            if let Some(sid) = event.session_id.as_deref() {
                if session_belongs_to_other_owner(conn, sid, &owner.to_string())? {
                    return Ok((json!({"forbidden":true}), String::new()));
                }
            }
            let now = Utc::now();
            let turns = settle_console_turns_from_runtime(conn, std::slice::from_ref(event), now)?;
            let commit = CatalogWriteStore::advance_commit_seq(conn, now)?.to_string();
            let next = turns
                .first()
                .filter(|t| t["owner_id"] == owner)
                .and_then(|t| t["turn"]["turn_id"].as_str());
            conn.execute("UPDATE execution_receipts SET disposition='applied', commit_seq=?5, successor_id=?6
                WHERE owner_id=?1 AND device_id=?2 AND journal_id=?3 AND seq=?4",
                params![owner,device,id,seq,commit,next])?;
            let mut result = unapplied;
            result["console_next_turns"] = json!(turns);
            result["commit_seq"] = json!(commit);
            return Ok((result, "applied".into()));
        }
        let mut result = unapplied;
        result["duplicates"] = json!(1);
        result["commit_seq"] = json!(commit);
        // Dispatch happens after commit. Only the currently starting successor
        // can still need dispatch, never a stale DTO cached with a receipt.
        if let (Some(successor), Some(thread)) = (successor, event.thread_id.as_ref()) {
            if let Some(turn) = starting_console_turn_dto(conn, thread, Utc::now())? {
                if turn["turn_id"] == successor {
                    result["console_next_turns"] = json!([{"owner_id":owner,"turn":turn}]);
                }
            }
        }
        return Ok((result, status));
    }
    if !is_known_runtime_event_kind(&event.kind) {
        return Ok((unapplied, "rejected".into()));
    }
    let terminal = event.kind == "terminal_signal"
        && matches!(
            event
                .payload
                .get("execution_lifetime")
                .and_then(Value::as_str),
            Some("one_shot" | "persistent")
        )
        && event
            .payload
            .get("terminal_state")
            .and_then(Value::as_str)
            .and_then(console_turn_outcome_for_run_terminal)
            .is_some();
    let delivery = event.payload.get("progress_kind").and_then(Value::as_str)
        == Some(PROMPT_DELIVERED_PROGRESS_KIND);
    let deferred = (terminal || delivery)
        && event.thread_id.is_some()
        && event.run_id.is_some()
        && !turn_exists()?;
    let result =
        CatalogWriteStore::apply_session_runtime(conn, std::slice::from_ref(event), Some(owner))?;
    if result.get("forbidden").is_some() {
        return Ok((result, String::new()));
    }
    let status = if deferred {
        "deferred"
    } else if !terminal
        && !delivery
        && result["ignored"] == 1
        && !matches!(
            event.kind.as_str(),
            "wake_signal" | "invocation_closed" | "delegation_signal" | "binding_signal"
        )
    {
        "superseded"
    } else {
        "applied"
    };
    let commit = result["commit_seq"]
        .as_str()
        .ok_or_else(|| StoreError::Sqlite("missing runtime commit".into()))?;
    let successor = result["console_next_turns"]
        .get(0)
        .filter(|t| t["owner_id"] == owner)
        .and_then(|t| t["turn"]["turn_id"].as_str());
    conn.execute("INSERT INTO execution_receipts(owner_id,device_id,journal_id,seq,event_hash,disposition,commit_seq,successor_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
      params![owner,device,id,seq,hash,status,commit,successor])?;
    Ok((result, status.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_event(run_id: &str, occurred_at: &str, dedupe_key: &str) -> RuntimeEventInput {
        RuntimeEventInput {
            runtime_key: "codex:session-1".to_string(),
            session_id: Some("session-1".to_string()),
            thread_id: Some("thread-1".to_string()),
            run_id: Some(run_id.to_string()),
            provider: "codex".to_string(),
            device_id: Some("cinder".to_string()),
            source: "codex_exec".to_string(),
            kind: "phase_signal".to_string(),
            phase: Some("thinking".to_string()),
            tool_name: None,
            occurred_at: parse_sqlite_utc(occurred_at).unwrap(),
            freshness_ms: None,
            dedupe_key: dedupe_key.to_string(),
            payload: Map::new(),
        }
    }

    fn apply_batch(
        conn: &Connection,
        events: &[RuntimeEventInput],
        id: Uuid,
        rows: &[(i64, &str)],
    ) -> Result<Value, StoreError> {
        let rows = rows.iter().map(|(seq, raw)| (*seq, raw.to_string()));
        let batch = JournalBatch {
            id,
            owner: 1,
            rows: rows.collect(),
        };
        apply_journal_batch(conn, events, &batch)
    }

    #[test]
    fn missing_console_turn_applies_runtime_once_and_defers_settlement() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        let mut ev = runtime_event("run-1", "2026-05-03T01:02:03Z", "key");
        ev.thread_id = Some("thread".into());
        ev.session_id = Some("session".into());
        ev.kind = "terminal_signal".into();
        ev.payload
            .insert("terminal_state".into(), json!("run_completed"));
        ev.payload
            .insert("execution_lifetime".into(), json!("persistent"));
        let id = Uuid::new_v4();
        let send = || apply_batch(&conn, std::slice::from_ref(&ev), id, &[(1, "a")]).unwrap();
        let response = send();
        assert_eq!(response["journal"]["receipts"], json!([[1, "deferred"]]));
        let retry = send();
        assert_eq!(retry["journal"], response["journal"]);
        assert!(response["commit_seq"].is_string());
        assert_eq!(response["commit_seq"], retry["commit_seq"]);
        assert_eq!(retry["duplicates"], 1);
    }

    #[test]
    fn journal_receipt_is_atomic_and_checks_content_on_replay() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        let mut ev = runtime_event("run-1", "2026-05-03T01:02:03Z", "key");
        ev.session_id = None;
        ev.thread_id = None;
        ev.kind = "progress_signal".into();
        let id = Uuid::new_v4();
        let apply = |db: &Connection, raw: &str| {
            apply_batch(db, std::slice::from_ref(&ev), id, &[(1, raw)]).unwrap()
        };
        let tx = conn.transaction().unwrap();
        apply(&tx, "a");
        tx.rollback().unwrap();
        let first = apply(&conn, "a");
        assert_eq!(first["duplicates"], 0);
        let duplicate = apply(&conn, "a");
        assert_eq!(duplicate["duplicates"], 1);
        assert_eq!(first["commit_seq"], duplicate["commit_seq"]);
        assert_eq!(
            apply(&conn, "b")["journal"],
            json!({"id": id.to_string(), "receipts": [[1, "conflict"]]})
        );
    }

    /// Nothing overtakes a terminal whose turn is not here yet, and what went
    /// before it is not sent twice.
    #[test]
    fn a_journal_batch_stops_behind_a_deferred_terminal_and_resumes_there() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        let event = |kind: &str, key: &str| {
            let mut ev = runtime_event("run-1", "2026-05-03T01:02:03Z", key);
            ev.kind = kind.into();
            ev
        };
        let mut terminal = event("terminal_signal", "end");
        terminal
            .payload
            .insert("terminal_state".into(), json!("run_completed"));
        terminal
            .payload
            .insert("execution_lifetime".into(), json!("persistent"));
        let events = [
            event("delegation_signal", "one"),
            event("no_such_kind", "two"),
            terminal,
            event("delegation_signal", "four"),
        ];
        let rows = [(3, "one"), (5, "two"), (8, "end"), (9, "four")];
        let id = Uuid::new_v4();
        let sent = apply_batch(&conn, &events, id, &rows).unwrap();
        let receipts = json!([[3, "applied"], [5, "rejected"], [8, "deferred"]]);
        assert_eq!(sent["journal"]["receipts"], receipts);
        let commit: i64 = sent["commit_seq"].as_str().unwrap().parse().unwrap();

        let again = apply_batch(&conn, &events, id, &rows).unwrap();
        assert_eq!(again["journal"], sent["journal"], "a lost response replays");
        assert_eq!(again["duplicates"], 2);
        assert_eq!(again["accepted"], 0);
        assert_eq!(again["commit_seq"], json!(commit.to_string()));

        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO live_console_turns (id, session_id, thread_id, run_id, receipt_id, provider, device_id, cwd, origin, state, created_at, updated_at)
             VALUES ('turn-1', 'session-1', 'thread-1', 'run-1', 'receipt-1', 'codex', 'cinder', '/tmp', 'user', 'active', '2026-05-03', '2026-05-03');",
        )
        .unwrap();
        let rest = apply_batch(&conn, &events[2..], id, &rows[2..]).unwrap();
        let receipts = json!([[8, "applied"], [9, "applied"]]);
        assert_eq!(rest["journal"]["receipts"], receipts);
        let state: String = conn
            .query_row("SELECT state FROM live_console_turns", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "completed");
    }

    /// The writer rolls back a failed request, so an event that fails in the
    /// middle leaves no receipt for the ones before it either.
    #[test]
    fn a_store_error_in_a_journal_batch_leaves_nothing_to_replay() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_two BEFORE INSERT ON execution_receipts WHEN NEW.seq = 2
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let events: Vec<_> = ["one", "two", "three"]
            .map(|key| {
                let mut ev = runtime_event("run-1", "2026-05-03T01:02:03Z", key);
                ev.kind = "delegation_signal".into();
                ev
            })
            .into();
        let rows = [(1, "one"), (2, "two"), (3, "three")];
        let id = Uuid::new_v4();
        let tx = conn.transaction().unwrap();
        assert!(apply_batch(&tx, &events, id, &rows).is_err());
        tx.rollback().unwrap();
        conn.execute_batch("DROP TRIGGER fail_two").unwrap();
        let sent = apply_batch(&conn, &events, id, &rows).unwrap();
        assert_eq!(sent["duplicates"], 0);
        let receipts = json!([[1, "applied"], [2, "applied"], [3, "applied"]]);
        assert_eq!(sent["journal"]["receipts"], receipts);
    }

    /// The catalog's writer serves one request at a time, so a full batch may
    /// not hold it long.
    #[test]
    #[ignore = "measurement"]
    fn measure_a_full_journal_batch() {
        for n in [1usize, 64, 256, 1024] {
            let dir = std::env::temp_dir().join(format!("journal-batch-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut conn = Connection::open(dir.join("live.db")).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
                .unwrap();
            crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
            let events: Vec<_> = (0..n)
                .map(|i| {
                    let mut ev = runtime_event("run-1", "2026-05-03T01:02:03Z", &i.to_string());
                    ev.kind = "progress_signal".into();
                    ev.payload
                        .insert("progress_kind".into(), json!("console_live_tool_item"));
                    ev.payload.insert("item_id".into(), json!("item"));
                    ev.payload.insert("seq".into(), json!(i + 1));
                    ev.payload.insert("command".into(), json!("git grep"));
                    ev.payload.insert("output".into(), json!("x".repeat(4000)));
                    ev
                })
                .collect();
            let raws: Vec<String> = (0..n).map(|i| format!("{i}{}", "x".repeat(5500))).collect();
            let rows: Vec<(i64, &str)> = (1..).zip(raws.iter().map(String::as_str)).collect();
            let started = std::time::Instant::now();
            let tx = conn.transaction().unwrap();
            apply_batch(&tx, &events, Uuid::new_v4(), &rows).unwrap();
            let applied = started.elapsed();
            tx.commit().unwrap();
            eprintln!(
                "{n} events: apply {applied:?} with commit {:?}",
                started.elapsed()
            );
            drop(conn);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_provider_crash_survives_replay_as_one_timeline_row() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE live_session_state (session_id TEXT, runtime_meta_json TEXT);",
        )
        .unwrap();
        let mut event = runtime_event("run-1", "2026-12-16T04:35:53Z", "terminal");
        event.kind = "terminal_signal".into();
        event.payload.insert(
            "stderr_tail".into(),
            json!("Codex app-server exited before the turn ended"),
        );
        for state in ["run_cancelled", "run_completed"] {
            event.payload.insert("terminal_state".into(), json!(state));
            assert!(runtime_timeline_failure(&event).is_none());
        }
        event
            .payload
            .insert("terminal_state".into(), json!("run_failed"));
        let facts = build_runtime_meta_facts(&conn, &[event.clone(), event]).unwrap();
        assert_eq!(facts.len(), 1);
        let rows =
            longhouse_catalog_core::health::runtime_failure_facts(facts[0].value_json.as_deref());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["kind"], "step.api_error");
        assert_eq!(rows[0]["payload"]["failure_class"], "crash");
        assert_eq!(rows[0]["payload"]["source"], "runtime");
    }

    /// The engine's live-work snapshot reaches the head the projector reads, and
    /// goes with the next statement that has none.
    #[test]
    fn a_phase_signals_live_work_is_stored_and_served_with_its_activity() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO live_session_threads (id, session_id, provider, is_primary, created_at, updated_at)
             VALUES ('thread-1', 'session-1', 'omp', 1, '2026-12-28', '2026-12-28');
             INSERT INTO live_session_runs (id, thread_id, provider, started_at)
             VALUES ('run-1', 'thread-1', 'omp', '2026-12-28');",
        )
        .unwrap();
        let mut commit = 0;
        let mut served = |at: &str, live_work: Value| {
            let mut event = runtime_event("run-1", at, at);
            event.payload.insert("live_work".into(), live_work);
            let keys = HashSet::from([event.runtime_key.clone()]);
            let facts = build_runtime_activity_facts(&conn, &[event], &keys).unwrap();
            commit += 1;
            apply_state_from_facts(
                &conn,
                &facts,
                parse_sqlite_utc(at).unwrap(),
                commit,
                None,
                None,
            )
            .unwrap();
            let row = conn
                .query_row(
                    "SELECT activity_run_id, activity_sources_json FROM live_session_state \
                     WHERE session_id = 'session-1'",
                    [],
                    |r| {
                        Ok(longhouse_catalog_core::heads::TypedStateRow {
                            updated_commit_seq: commit,
                            activity_run_id: r.get(0)?,
                            activity_sources_json: r.get(1)?,
                            delegation_run_id: None,
                            delegation_sources_json: None,
                            delegation_edges_json: None,
                        })
                    },
                )
                .unwrap();
            longhouse_catalog_core::heads::heads_from_typed_state(
                "session-1",
                Some(&row),
                &[],
                None,
            )[0]["value"]["live_work"]
                .clone()
        };
        let work = json!({"open_calls": ["call-3"], "retry": null, "unread_inputs": 1, "steer_point": "reply_end", "can_deliver_now": true});
        let mut noisy = work.clone();
        noisy["output"] = json!("not a fact this stores");
        assert_eq!(served("2026-12-28T20:40:00Z", noisy), work);
        assert_eq!(served("2026-12-28T20:40:01Z", Value::Null), Value::Null);
    }

    #[test]
    fn console_transcript_start_keeps_the_machines_earliest_event() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE live_console_turns (\
                id TEXT PRIMARY KEY, run_id TEXT, transcript_started_at DATETIME\
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_console_turns (id, run_id) VALUES ('turn-1', 'run-1')",
            [],
        )
        .unwrap();

        record_console_transcript_starts(
            &conn,
            &[
                runtime_event("run-1", "2026-12-16T04:35:53Z", "phase"),
                runtime_event("run-1", "2026-12-16T04:35:52Z", "binding"),
            ],
        )
        .unwrap();
        let stored: String = conn
            .query_row(
                "SELECT transcript_started_at FROM live_console_turns WHERE id = 'turn-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, "2026-12-16 04:35:52.000000");

        // A later event for the same run never moves the turn's start.
        record_console_transcript_starts(
            &conn,
            &[runtime_event("run-1", "2026-12-16T04:40:00Z", "later")],
        )
        .unwrap();
        let still: String = conn
            .query_row(
                "SELECT transcript_started_at FROM live_console_turns WHERE id = 'turn-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, "2026-12-16 04:35:52.000000");
    }
}
