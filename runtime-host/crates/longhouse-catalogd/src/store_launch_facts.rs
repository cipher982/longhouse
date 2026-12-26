//! SQLite write implementations for:
//! - `session.continuation.create.v2`
//! - `session.provider_facts.insert.v2` (plus reusable `insert_provider_facts_tx` and
//!   `reconcile_delegation_from_task_notifications`)
//! - `session.launch.local.create.v2` (plus reusable `create_live_launch_catalog_shell`,
//!   `attach_live_catalog_control`, `upsert_live_launch_readiness`, `enqueue_managed_local_launch_outbox`)
//! - `session.launch.local.finish.v2` (plus reusable `update_live_launch_catalog_outcome`,
//!   `update_live_launch_readiness_state`)

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::launch::{
    canonical_json_compact, compute_launch_fingerprint, managed_local_run_id_for_session,
    managed_provider_has_lease_observer, managed_provider_requires_readiness_proof,
    primary_thread_id_for_session, project_live_launch_result, provider_control_contract,
    LIVE_CATALOG_CARD_REVISION, MANAGED_LOCAL_LAUNCH_OUTBOX_KIND,
};
use longhouse_catalog_core::provider_facts::{
    count_by_kind, normalize_task_notification_terminal_status, pending_at_turn_ends,
    ValidatedProviderFact, TASK_FACT_KINDS, TERMINAL_DELEGATION_STATUSES, TURN_ENDING_KINDS,
    TURN_PENDING_BACKGROUND,
};
use longhouse_catalog_core::runtime_events::{
    DELEGATION_COUNT_LIMIT, DELEGATION_DEFAULT_FRESHNESS_MS, DELEGATION_TERMINAL_CLOCK_SKEW_SECS,
};
use longhouse_catalog_core::state_reducer::MAX_DELEGATION_VALUE_JSON_BYTES;
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::visibility::{evaluate_origin_visibility, SessionVisibilityFacts};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::store::StoreError;
use crate::store_console::{
    create_live_console_session_shell, enqueue_console_session_create_outbox,
};
use crate::store_directed_prefs::session_explicitly_belongs_to_owner;
use crate::store_inputs::{console_turns_with_reporting_run, TurnBrief};
use crate::store_storage_writes::advance_transcript_revision;
use crate::store_visibility_ws::{
    console_turn_from_row, live_console_turn_dto, ConsoleTurnRow, CONSOLE_TURN_COLS,
};
use crate::writer_runtime::CatalogWriteStore;

const LAUNCH_RECEIPT_RETENTION_DAYS: i64 = 30;

fn opt_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn upsert_live_thread_alias(
    conn: &Connection,
    thread_id: &str,
    provider: &str,
    kind: &str,
    value: Option<&str>,
    observed_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let Some(val) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let ts = format_sqlite_naive_utc(observed_at);
    let existing_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM live_session_thread_aliases \
             WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = ?3 AND alias_value = ?4 LIMIT 1",
            params![thread_id, provider, kind, val],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if let Some(id) = existing_id {
        conn.execute(
            "UPDATE live_session_thread_aliases SET last_seen_at = ?1 WHERE id = ?2",
            params![ts, id],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "INSERT INTO live_session_thread_aliases \
             (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![thread_id, provider, kind, val, ts],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

// =========================================================================
// 1. session.continuation.create.v2
// =========================================================================

struct ParentCatalogRow {
    provider: String,
    project: Option<String>,
    device_id: Option<String>,
    cwd: Option<String>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    started_at: Option<String>,
    summary_title: Option<String>,
    anchor_title: Option<String>,
    anchor_title_source: Option<String>,
    first_user_message_preview: Option<String>,
    primary_thread_id: Option<String>,
}

fn load_parent_catalog(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ParentCatalogRow>, StoreError> {
    conn.query_row(
        "SELECT provider, project, device_id, cwd, git_repo, git_branch, started_at, \
                summary_title, anchor_title, anchor_title_source, \
                first_user_message_preview, primary_thread_id \
         FROM live_session_catalog WHERE session_id = ?1",
        params![session_id],
        |r| {
            Ok(ParentCatalogRow {
                provider: r.get(0)?,
                project: r.get(1)?,
                device_id: r.get(2)?,
                cwd: r.get(3)?,
                git_repo: r.get(4)?,
                git_branch: r.get(5)?,
                started_at: r.get(6)?,
                summary_title: r.get(7)?,
                anchor_title: r.get(8)?,
                anchor_title_source: r.get(9)?,
                first_user_message_preview: r.get(10)?,
                primary_thread_id: r.get(11)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

struct StorageParentRow {
    provider: String,
    environment: Option<String>,
    project: Option<String>,
    machine_id: Option<String>,
    cwd: Option<String>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    started_at: Option<String>,
    last_activity_at: Option<String>,
    user_messages: i64,
    assistant_messages: i64,
    tool_calls: i64,
    summary_title: Option<String>,
    anchor_title: Option<String>,
    anchor_title_source: Option<String>,
    first_user_message_preview: Option<String>,
    origin_kind: Option<String>,
    created_at: Option<String>,
    provider_session_id: Option<String>,
}

fn load_storage_parent(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<StorageParentRow>, StoreError> {
    conn.query_row(
        "SELECT provider, environment, project, machine_id, cwd, git_repo, git_branch, \
                started_at, last_activity_at, COALESCE(user_messages, 0), \
                COALESCE(assistant_messages, 0), COALESCE(tool_calls, 0), \
                summary_title, anchor_title, anchor_title_source, \
                first_user_message_preview, origin_kind, created_at, provider_session_id \
         FROM sessions WHERE session_id = ?1",
        params![session_id],
        |r| {
            Ok(StorageParentRow {
                provider: r.get(0)?,
                environment: r.get(1)?,
                project: r.get(2)?,
                machine_id: r.get(3)?,
                cwd: r.get(4)?,
                git_repo: r.get(5)?,
                git_branch: r.get(6)?,
                started_at: r.get(7)?,
                last_activity_at: r.get(8)?,
                user_messages: r.get(9)?,
                assistant_messages: r.get(10)?,
                tool_calls: r.get(11)?,
                summary_title: r.get(12)?,
                anchor_title: r.get(13)?,
                anchor_title_source: r.get(14)?,
                first_user_message_preview: r.get(15)?,
                origin_kind: r.get(16)?,
                created_at: r.get(17)?,
                provider_session_id: r.get(18)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn load_latest_provider_alias(
    conn: &Connection,
    thread_id: &str,
    provider: &str,
) -> Result<Option<String>, StoreError> {
    conn.query_row(
        "SELECT alias_value FROM live_session_thread_aliases \
         WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'provider_session_id' \
         ORDER BY last_seen_at DESC, first_seen_at DESC, id DESC LIMIT 1",
        params![thread_id, provider],
        |r| r.get(0),
    )
    .optional()
    .map_err(StoreError::from)
}

// =========================================================================
// 2. session.provider_facts.insert.v2 helpers (reusable by raw_object.commit)
// =========================================================================

pub(crate) fn insert_provider_facts_tx(
    conn: &Connection,
    session_id: &str,
    source_epoch: &str,
    provider_facts: &[ValidatedProviderFact],
    commit_seq: i64,
    now: DateTime<Utc>,
) -> Result<usize, StoreError> {
    insert_provider_facts_tx_with_written(
        conn,
        session_id,
        source_epoch,
        provider_facts,
        commit_seq,
        now,
        None,
    )
}

pub(crate) fn insert_provider_facts_tx_with_written(
    conn: &Connection,
    session_id: &str,
    source_epoch: &str,
    provider_facts: &[ValidatedProviderFact],
    commit_seq: i64,
    now: DateTime<Utc>,
    mut written: Option<&mut Vec<Value>>,
) -> Result<usize, StoreError> {
    if provider_facts.is_empty() {
        return Ok(0);
    }
    let sealed = sealed_turn_pending_facts(conn, session_id, source_epoch, provider_facts)?;
    let now_str = format_sqlite_naive_utc(now);
    let mut inserted = 0usize;
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO session_provider_facts \
             (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(session_id, source_epoch, source_position, kind) DO NOTHING",
        )
        .map_err(StoreError::from)?;
    for fact in provider_facts.iter().chain(sealed.iter()) {
        let at_str = format_sqlite_naive_utc(fact.at);
        let payload_json = canonical_json_compact(&Value::Object(fact.payload.clone()));
        let n = stmt
            .execute(params![
                session_id,
                fact.kind,
                at_str,
                source_epoch,
                fact.source_position,
                payload_json,
                commit_seq,
                now_str,
            ])
            .map_err(StoreError::from)?;
        if n > 0 {
            if let Some(out) = written.as_deref_mut() {
                out.push(json!({
                    "kind": fact.kind,
                    "at": format_python_utc_iso(fact.at),
                    "source_epoch": source_epoch,
                    "source_position": fact.source_position,
                    "payload": Value::Object(fact.payload.clone()),
                }));
            }
        }
        inserted += n;
    }
    Ok(inserted)
}

fn sealed_turn_pending_facts(
    conn: &Connection,
    session_id: &str,
    source_epoch: &str,
    provider_facts: &[ValidatedProviderFact],
) -> Result<Vec<ValidatedProviderFact>, StoreError> {
    let mut ends: BTreeMap<i64, DateTime<Utc>> = BTreeMap::new();
    for fact in provider_facts {
        if TURN_ENDING_KINDS.contains(&fact.kind.as_str()) {
            ends.entry(fact.source_position).or_insert(fact.at);
        }
    }
    if ends.is_empty() {
        return Ok(Vec::new());
    }
    let min_end = *ends.keys().next().unwrap();
    let max_end = *ends.keys().next_back().unwrap();

    let base: Option<(i64, String)> = conn
        .query_row(
            "SELECT source_position, payload_json FROM session_provider_facts \
             WHERE session_id = ?1 AND source_epoch = ?2 AND kind = ?3 AND source_position < ?4 \
             ORDER BY source_position DESC LIMIT 1",
            params![session_id, source_epoch, TURN_PENDING_BACKGROUND, min_end],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;

    let mut base_position = -1i64;
    let mut open_before: Vec<(String, String)> = Vec::new();
    if let Some((bpos, bjson)) = base {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&bjson) {
            if let Some(Value::Object(open_map)) = obj.get("open") {
                base_position = bpos;
                for (k, v) in open_map {
                    let kind_str = v
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string());
                    open_before.push((k.clone(), kind_str));
                }
            }
        }
    }

    let batch_tasks: Vec<(i64, String, Value)> = provider_facts
        .iter()
        .filter(|f| TASK_FACT_KINDS.contains(&f.kind.as_str()))
        .map(|f| {
            (
                f.source_position,
                f.kind.clone(),
                Value::Object(f.payload.clone()),
            )
        })
        .collect();

    if open_before.is_empty()
        && !batch_tasks
            .iter()
            .any(|(_, k, _)| k == "delegation.background")
    {
        let started: Option<i64> = conn
            .query_row(
                "SELECT id FROM session_provider_facts \
                 WHERE session_id = ?1 AND source_epoch = ?2 \
                   AND source_position >= ?3 AND source_position < ?4 \
                   AND kind = 'delegation.background' LIMIT 1",
                params![session_id, source_epoch, base_position, max_end],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        if started.is_none() {
            return Ok(Vec::new());
        }
    }

    let mut task_facts: Vec<(i64, String, Value)> = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT source_position, kind, payload_json FROM session_provider_facts \
                 WHERE session_id = ?1 AND source_epoch = ?2 \
                   AND source_position >= ?3 AND source_position < ?4 \
                   AND kind IN ('delegation.background', 'delegation.task_notification')",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(
                params![session_id, source_epoch, base_position, max_end],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .map_err(StoreError::from)?;
        for row in rows {
            let (pos, kind, pjson) = row.map_err(StoreError::from)?;
            if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(&pjson) {
                task_facts.push((pos, kind, val));
            }
        }
    }
    task_facts.extend(batch_tasks);

    let end_positions: Vec<i64> = ends.keys().copied().collect();
    let computed = pending_at_turn_ends(&task_facts, &end_positions, &open_before);
    let mut sealed = Vec::new();
    let mut previous_nonempty = !open_before.is_empty();
    for (pos, open_tasks) in computed {
        if !open_tasks.is_empty() || previous_nonempty {
            let kinds = count_by_kind(&open_tasks);
            let count: usize = kinds.values().sum();
            let mut kinds_map = Map::new();
            for (k, v) in kinds {
                kinds_map.insert(k, json!(v));
            }
            let mut open_map = Map::new();
            for (tid, tk) in &open_tasks {
                open_map.insert(tid.clone(), Value::String(tk.clone()));
            }
            let mut payload = Map::new();
            payload.insert("count".to_string(), json!(count));
            payload.insert("kinds".to_string(), Value::Object(kinds_map));
            payload.insert("open".to_string(), Value::Object(open_map));
            sealed.push(ValidatedProviderFact {
                kind: TURN_PENDING_BACKGROUND.to_string(),
                at: ends[&pos],
                source_position: pos,
                payload,
            });
        }
        previous_nonempty = !open_tasks.is_empty();
    }
    Ok(sealed)
}

fn is_interim_task_notification(item: &Map<String, Value>) -> bool {
    item.get("interim")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn item_live_anchor(item: &Map<String, Value>) -> Option<DateTime<Utc>> {
    let mut best: Option<DateTime<Utc>> = None;
    for key in [
        "last_live_observed_at",
        "registered_at",
        "first_observed_at",
    ] {
        if let Some(dt) = item
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(parse_sqlite_utc)
        {
            best = Some(best.map_or(dt, |b| b.max(dt)));
        }
    }
    if let Some(progress) = item.get("native_progress").and_then(|v| v.as_object()) {
        if let Some(dt) = progress
            .get("observed_at")
            .and_then(|v| v.as_str())
            .and_then(parse_sqlite_utc)
        {
            best = Some(best.map_or(dt, |b| b.max(dt)));
        }
    }
    best
}

fn delegation_active_summary(items: &[Value]) -> (usize, BTreeMap<String, usize>) {
    let mut count = 0usize;
    let mut kinds = BTreeMap::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("internal").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let status = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if TERMINAL_DELEGATION_STATUSES.contains(&status.as_str()) {
            continue;
        }
        count += 1;
        if let Some(kind) = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            *kinds.entry(kind.to_string()).or_insert(0) += 1;
        }
    }
    (count, kinds)
}

fn merge_recent_delegation_items(prior: &[Value], retired: &[Value]) -> Option<Vec<Value>> {
    let mut merged: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for group in [retired, prior] {
        for raw in group.iter().rev() {
            let Some(obj) = raw.as_object() else { continue };
            let Some(id) = obj
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if seen.insert(id.to_string()) {
                merged.push(raw.clone());
            }
        }
    }
    merged.reverse();
    if merged.is_empty() {
        return None;
    }
    if merged.len() > DELEGATION_COUNT_LIMIT {
        merged = merged[merged.len() - DELEGATION_COUNT_LIMIT..].to_vec();
    }
    Some(merged)
}

fn materialize_delegation_scalars(clips: &Map<String, Value>) -> (i64, Option<String>) {
    let mut max_count = 0i64;
    let mut max_valid: Option<DateTime<Utc>> = None;
    for clip in clips.values() {
        let Some(obj) = clip.as_object() else {
            continue;
        };
        let c = obj.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
        if c > max_count {
            max_count = c;
        }
        if let Some(vu) = obj
            .get("valid_until")
            .and_then(|v| v.as_str())
            .and_then(parse_sqlite_utc)
        {
            max_valid = Some(max_valid.map_or(vu, |b| b.max(vu)));
        }
    }
    (max_count, max_valid.map(format_sqlite_naive_utc))
}

pub(crate) fn reconcile_delegation_from_task_notifications(
    conn: &Connection,
    session_id: &str,
    provider_facts: &[ValidatedProviderFact],
    commit_seq_override: Option<i64>,
    now: DateTime<Utc>,
) -> Result<usize, StoreError> {
    let mut by_task_id: HashMap<String, (DateTime<Utc>, &'static str, Option<String>)> =
        HashMap::new();
    let mut by_tool_use_id: HashMap<String, (DateTime<Utc>, &'static str, Option<String>)> =
        HashMap::new();

    for fact in provider_facts {
        if fact.kind != "delegation.task_notification" {
            continue;
        }
        let mut candidates: Vec<&Map<String, Value>> = vec![&fact.payload];
        if let Some(extra) = fact
            .payload
            .get("additional_items")
            .and_then(|v| v.as_array())
        {
            for item in extra {
                if let Some(obj) = item.as_object() {
                    candidates.push(obj);
                }
            }
        }
        for item in candidates {
            if is_interim_task_notification(item) {
                continue;
            }
            let Some(norm_status) = normalize_task_notification_terminal_status(
                item.get("status").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let task_id = opt_str(item, "task_id").map(str::to_string);
            let tool_use_id = opt_str(item, "tool_use_id").map(str::to_string);
            if task_id.is_none() && tool_use_id.is_none() {
                continue;
            }
            let summary = opt_str(item, "summary").map(|s| s.chars().take(512).collect::<String>());
            if let Some(tid) = task_id {
                let replace = by_task_id.get(&tid).map_or(true, |e| fact.at > e.0);
                if replace {
                    by_task_id.insert(tid, (fact.at, norm_status, summary.clone()));
                }
            }
            if let Some(tuid) = tool_use_id {
                let replace = by_tool_use_id.get(&tuid).map_or(true, |e| fact.at > e.0);
                if replace {
                    by_tool_use_id.insert(tuid, (fact.at, norm_status, summary));
                }
            }
        }
    }
    if by_task_id.is_empty() && by_tool_use_id.is_empty() {
        return Ok(0);
    }

    let state_row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT delegation_run_id, delegation_sources_json FROM live_session_state \
             WHERE session_id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((Some(delegation_run_id), Some(sources_json))) = state_row else {
        return Ok(0);
    };
    if delegation_run_id.is_empty() || sources_json.is_empty() {
        return Ok(0);
    }
    let Ok(Value::Object(mut clips_map)) = serde_json::from_str::<Value>(&sources_json) else {
        return Ok(0);
    };
    if clips_map.is_empty() {
        return Ok(0);
    }

    let mut writes = 0usize;
    let received_iso = format_python_utc_iso(now);
    let source_names: Vec<String> = clips_map.keys().cloned().collect();
    for source_name in source_names {
        let Some(prior_obj) = clips_map
            .get(&source_name)
            .and_then(|v| v.as_object())
            .cloned()
        else {
            continue;
        };
        let Some(prior_items) = prior_obj.get("items").and_then(|v| v.as_array()) else {
            continue;
        };
        if prior_items.is_empty() {
            continue;
        }
        let mut remaining_items: Vec<Value> = Vec::new();
        let mut retired_records: Vec<Value> = Vec::new();
        let mut matched_ats: Vec<DateTime<Utc>> = Vec::new();

        for raw in prior_items {
            let Some(item_obj) = raw.as_object() else {
                continue;
            };
            let hit = item_obj
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|id| by_task_id.get(id))
                .or_else(|| {
                    item_obj
                        .get("parent_tool_call_id")
                        .and_then(|v| v.as_str())
                        .and_then(|id| by_tool_use_id.get(id))
                });
            let valid_hit = hit.and_then(|h| {
                let anchor = item_live_anchor(item_obj);
                if let Some(a) = anchor {
                    if h.0 < a - Duration::seconds(DELEGATION_TERMINAL_CLOCK_SKEW_SECS) {
                        return None;
                    }
                }
                Some(h)
            });
            let Some((notif_at, norm_status, summary)) = valid_hit else {
                remaining_items.push(raw.clone());
                continue;
            };
            matched_ats.push(*notif_at);
            let desc = opt_str(item_obj, "description")
                .map(|s| s.chars().take(512).collect::<String>())
                .or_else(|| {
                    summary
                        .as_ref()
                        .map(|s| s.chars().take(512).collect::<String>())
                });
            let ended_iso = format_python_utc_iso(*notif_at);
            let first_obs = item_obj
                .get("first_observed_at")
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| Value::String(ended_iso.clone()));
            let mut rec = Map::new();
            rec.insert(
                "id".to_string(),
                item_obj.get("id").cloned().unwrap_or(Value::Null),
            );
            rec.insert(
                "kind".to_string(),
                item_obj.get("kind").cloned().unwrap_or(Value::Null),
            );
            rec.insert(
                "status".to_string(),
                Value::String((*norm_status).to_string()),
            );
            rec.insert(
                "description".to_string(),
                desc.map(Value::String).unwrap_or(Value::Null),
            );
            rec.insert("first_observed_at".to_string(), first_obs);
            rec.insert("ended_at".to_string(), Value::String(ended_iso));
            for k in ["internal", "tool_name", "label", "source_kind"] {
                if let Some(v) = item_obj.get(k) {
                    if !v.is_null() {
                        rec.insert(k.to_string(), v.clone());
                    }
                }
            }
            for (k, bound) in [
                ("parent_tool_call_id", 256usize),
                ("native_child_id", 256),
                ("native_child_source_path", 2048),
                ("registered_at", 128),
            ] {
                if let Some(s) = item_obj.get(k).and_then(|v| v.as_str()) {
                    if !s.is_empty() && s.len() <= bound {
                        rec.insert(k.to_string(), Value::String(s.to_string()));
                    }
                }
            }
            if let Some(np) = item_obj.get("native_progress").and_then(|v| v.as_object()) {
                rec.insert("native_progress".to_string(), Value::Object(np.clone()));
            }
            retired_records.push(Value::Object(rec));
        }

        if retired_records.is_empty() {
            continue;
        }
        let prior_observed = prior_obj
            .get("observed_at")
            .and_then(|v| v.as_str())
            .and_then(parse_sqlite_utc)
            .unwrap_or(now);
        let mut next_observed = matched_ats.into_iter().fold(prior_observed, DateTime::max);
        if next_observed <= prior_observed {
            next_observed = prior_observed + Duration::microseconds(1);
        }
        let prior_valid = prior_obj
            .get("valid_until")
            .and_then(|v| v.as_str())
            .and_then(parse_sqlite_utc);
        let fresh_valid = next_observed + Duration::milliseconds(DELEGATION_DEFAULT_FRESHNESS_MS);
        let next_valid = prior_valid.map_or(fresh_valid, |pv| pv.max(fresh_valid));

        let (active_count, kinds) = delegation_active_summary(&remaining_items);
        let prior_recent: Vec<Value> = prior_obj
            .get("recent_items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let recent_items = merge_recent_delegation_items(&prior_recent, &retired_records);

        let mut next_value = Map::new();
        for (k, v) in &prior_obj {
            if k != "received_at" && k != "evidence_hash" {
                next_value.insert(k.clone(), v.clone());
            }
        }
        next_value.insert("count".to_string(), json!(active_count));
        let mut kinds_map = Map::new();
        for (k, v) in kinds {
            kinds_map.insert(k, json!(v));
        }
        next_value.insert("kinds".to_string(), Value::Object(kinds_map));
        next_value.insert("items".to_string(), Value::Array(remaining_items));
        next_value.insert(
            "recent_items".to_string(),
            recent_items.map(Value::Array).unwrap_or(Value::Null),
        );
        next_value.insert(
            "observed_at".to_string(),
            Value::String(format_python_utc_iso(next_observed)),
        );
        next_value.insert(
            "valid_until".to_string(),
            Value::String(format_python_utc_iso(next_valid)),
        );

        let canonical = canonical_json_compact(&Value::Object(next_value.clone()));
        if canonical.len() > MAX_DELEGATION_VALUE_JSON_BYTES {
            continue;
        }
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        let evidence_hash = format!("{:x}", hasher.finalize());

        next_value.insert(
            "received_at".to_string(),
            Value::String(received_iso.clone()),
        );
        next_value.insert("evidence_hash".to_string(), Value::String(evidence_hash));
        clips_map.insert(source_name, Value::Object(next_value));
        writes += 1;
    }

    if writes == 0 {
        return Ok(0);
    }
    let effective_commit_seq = match commit_seq_override {
        Some(seq) => seq,
        None => CatalogWriteStore::advance_commit_seq(conn, now)?,
    };
    let (del_count, del_valid) = materialize_delegation_scalars(&clips_map);
    let clips_json = canonical_json_compact(&Value::Object(clips_map));
    let now_str = format_sqlite_naive_utc(now);
    let updated = conn
        .execute(
            "UPDATE live_session_state \
             SET updated_commit_seq = ?1, updated_at = ?2, \
                 delegation_count = ?3, delegation_valid_until = ?4, delegation_sources_json = ?5 \
             WHERE session_id = ?6",
            params![
                effective_commit_seq,
                now_str,
                del_count,
                del_valid,
                clips_json,
                session_id
            ],
        )
        .map_err(StoreError::from)?;
    Ok(if updated > 0 { writes } else { 0 })
}

// =========================================================================
// 3. Managed-local launch helpers (reusable by resume_local_launch in W8i)
// =========================================================================

pub(crate) struct LaunchShellArgs<'a> {
    pub session_id: &'a str,
    pub thread_id: &'a str,
    pub run_id: Option<&'a str>,
    pub owner_id: i64,
    pub provider: &'a str,
    pub device_id: &'a str,
    pub device_name: &'a str,
    pub cwd: &'a str,
    pub project: &'a str,
    pub git_repo: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub initial_prompt: Option<&'a str>,
    pub execution_lifetime: &'a str,
    pub client_request_id: Option<&'a str>,
    pub command_id: &'a str,
    pub launch_fingerprint: Option<&'a str>,
    pub started_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub launch_actor: Option<&'a str>,
    pub launch_surface: Option<&'a str>,
    pub permission_mode: &'a str,
    pub provider_config: &'a Value,
    pub environment: &'a str,
    pub origin_kind: Option<&'a str>,
}

pub(crate) fn create_live_launch_catalog_shell(
    conn: &Connection,
    args: &LaunchShellArgs<'_>,
) -> Result<(), StoreError> {
    let decision = evaluate_origin_visibility(&SessionVisibilityFacts {
        provider: Some(args.provider.to_string()),
        project: Some(args.project.to_string()),
        environment: Some(args.environment.to_string()),
        origin_kind: args.origin_kind.map(str::to_string),
        launch_actor: args.launch_actor.map(str::to_string),
        launch_surface: args.launch_surface.map(str::to_string),
        cwd: Some(args.cwd.to_string()),
        machine_id: Some(args.device_id.to_string()),
        primary_thread_is_worker_only: false,
        is_subagent: false,
    });
    let hidden = if decision.system_hidden { 1i64 } else { 0i64 };
    let started_str = format_sqlite_naive_utc(args.started_at);
    let expires_str = format_sqlite_naive_utc(args.expires_at);
    let preview: Option<String> = args
        .initial_prompt
        .map(|s| s.trim().chars().take(500).collect::<String>())
        .filter(|s| !s.is_empty());

    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM live_session_catalog WHERE session_id = ?1",
            params![args.session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if exists.is_none() {
        conn.execute(
            "INSERT INTO live_session_catalog ( \
                session_id, provider, environment, project, device_id, device_name, cwd, \
                git_repo, git_branch, started_at, last_activity_at, \
                user_messages, assistant_messages, tool_calls, \
                summary_title, first_user_message_preview, last_visible_text_preview, \
                primary_thread_id, permission_mode, permission_mode_source, \
                origin_kind, hidden_from_default_timeline, launch_actor, launch_surface, \
                created_at, updated_at \
             ) VALUES ( \
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, \
                ?8, ?9, ?10, ?10, \
                0, 0, 0, \
                ?11, ?12, ?12, \
                ?13, ?14, 'launch_plan', \
                ?15, ?16, ?17, ?18, \
                ?10, ?10 \
             )",
            params![
                args.session_id,
                args.provider,
                args.environment,
                args.project,
                args.device_id,
                args.device_name,
                args.cwd,
                args.git_repo,
                args.git_branch,
                started_str,
                args.display_name,
                preview,
                args.thread_id,
                args.permission_mode,
                args.origin_kind,
                hidden,
                args.launch_actor,
                args.launch_surface,
            ],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "UPDATE live_session_catalog SET \
                device_id = ?1, device_name = ?2, cwd = ?3, project = ?4, environment = ?5, \
                origin_kind = COALESCE(?6, origin_kind), \
                hidden_from_default_timeline = CASE WHEN ?6 IS NOT NULL THEN ?7 ELSE hidden_from_default_timeline END, \
                git_repo = COALESCE(?8, git_repo), git_branch = COALESCE(?9, git_branch), \
                primary_thread_id = COALESCE(primary_thread_id, ?10), updated_at = ?11 \
             WHERE session_id = ?12",
            params![
                args.device_id,
                args.device_name,
                args.cwd,
                args.project,
                args.environment,
                args.origin_kind,
                hidden,
                args.git_repo,
                args.git_branch,
                args.thread_id,
                started_str,
                args.session_id,
            ],
        )
        .map_err(StoreError::from)?;
    }

    conn.execute(
        "INSERT INTO live_timeline_cards ( \
            session_id, provider, environment, project, device_id, cwd, \
            started_at, last_activity_at, summary_title, first_user_message_preview, \
            last_visible_text_preview, user_messages, assistant_messages, tool_calls, \
            transcript_revision, archive_state, archive_lag_records, \
            origin_kind, hidden_from_default_timeline, launch_actor, launch_surface, \
            derived_state, derived_revision, parser_revision, updated_at \
         ) VALUES ( \
            ?1, ?2, ?3, ?4, ?5, ?6, \
            ?7, ?7, ?8, ?9, \
            ?9, 0, 0, 0, \
            0, 'pending', 0, \
            ?10, ?11, ?12, ?13, \
            'pending', '0', ?14, ?7 \
         ) ON CONFLICT(session_id) DO UPDATE SET \
            provider = excluded.provider, environment = excluded.environment, \
            project = excluded.project, device_id = excluded.device_id, cwd = excluded.cwd, \
            started_at = excluded.started_at, last_activity_at = excluded.last_activity_at, \
            summary_title = excluded.summary_title, \
            first_user_message_preview = excluded.first_user_message_preview, \
            last_visible_text_preview = excluded.last_visible_text_preview, \
            user_messages = excluded.user_messages, assistant_messages = excluded.assistant_messages, \
            tool_calls = excluded.tool_calls, transcript_revision = excluded.transcript_revision, \
            archive_state = excluded.archive_state, archive_lag_records = excluded.archive_lag_records, \
            origin_kind = excluded.origin_kind, launch_actor = excluded.launch_actor, \
            launch_surface = excluded.launch_surface, derived_state = excluded.derived_state, \
            derived_revision = excluded.derived_revision, parser_revision = excluded.parser_revision, \
            updated_at = excluded.updated_at",
        params![
            args.session_id,
            args.provider,
            args.environment,
            args.project,
            args.device_id,
            args.cwd,
            started_str,
            args.display_name,
            preview,
            args.origin_kind,
            hidden,
            args.launch_actor,
            args.launch_surface,
            LIVE_CATALOG_CARD_REVISION,
        ],
    )
    .map_err(StoreError::from)?;

    let cfg_json = canonical_json_compact(args.provider_config);
    let thread_exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM live_session_threads WHERE id = ?1",
            params![args.thread_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if thread_exists.is_none() {
        conn.execute(
            "INSERT INTO live_session_threads ( \
                id, session_id, provider, device_id, cwd, provider_config_json, \
                branch_kind, is_primary, created_at, updated_at \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'root', 1, ?7, ?7)",
            params![
                args.thread_id,
                args.session_id,
                args.provider,
                args.device_id,
                args.cwd,
                cfg_json,
                started_str,
            ],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "UPDATE live_session_threads SET \
                device_id = COALESCE(NULLIF(device_id, ''), ?1), \
                cwd = COALESCE(NULLIF(cwd, ''), ?2), \
                provider_config_json = CASE WHEN provider_config_json IS NULL OR provider_config_json = '' THEN ?3 ELSE provider_config_json END, \
                updated_at = ?4 \
             WHERE id = ?5",
            params![args.device_id, args.cwd, cfg_json, started_str, args.thread_id],
        )
        .map_err(StoreError::from)?;
    }

    if let Some(rid) = args.run_id {
        conn.execute(
            "INSERT OR IGNORE INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'longhouse_spawned', ?6)",
            params![
                rid,
                args.thread_id,
                args.provider,
                args.device_id,
                args.cwd,
                started_str
            ],
        )
        .map_err(StoreError::from)?;
    }

    let attempt_exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM live_session_launch_attempts WHERE command_id = ?1",
            params![args.command_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if attempt_exists.is_none() {
        conn.execute(
            "INSERT INTO live_session_launch_attempts ( \
                session_id, thread_id, run_id, provider, host_id, owner_id, \
                execution_lifetime, client_request_id, command_id, launch_fingerprint, \
                state, expires_at, created_at, updated_at \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', ?11, ?12, ?12)",
            params![
                args.session_id,
                args.thread_id,
                args.run_id,
                args.provider,
                args.device_id,
                args.owner_id,
                args.execution_lifetime,
                args.client_request_id,
                args.command_id,
                args.launch_fingerprint,
                expires_str,
                started_str,
            ],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

pub(crate) struct AttachControlArgs<'a> {
    pub session_id: &'a str,
    pub provider: &'a str,
    pub device_id: Option<&'a str>,
    pub state: &'a str,
    pub external_name: Option<&'a str>,
    pub run_id: &'a str,
    pub provider_session_id: Option<&'a str>,
    pub source_path: Option<&'a str>,
    pub can_send_input: Option<i64>,
    pub launch_origin: &'a str,
    pub observed_at: DateTime<Utc>,
}

pub(crate) fn attach_live_catalog_control_for_launch(
    conn: &Connection,
    args: &AttachControlArgs<'_>,
) -> Result<(), StoreError> {
    let Some(contract) = provider_control_contract(args.provider) else {
        return Err(StoreError::Sqlite(format!(
            "Provider '{}' has no managed control plane",
            args.provider
        )));
    };
    let (thread_id, session_cwd): (String, Option<String>) = conn
        .query_row(
            "SELECT primary_thread_id, cwd FROM live_session_catalog WHERE session_id = ?1",
            params![args.session_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get(1)?,
                ))
            },
        )
        .map_err(StoreError::from)?;
    if thread_id.is_empty() {
        return Err(StoreError::Sqlite(format!(
            "live catalog session/thread missing for control attach: {}",
            args.session_id
        )));
    }
    let ts = format_sqlite_naive_utc(args.observed_at);

    let run_exists: Option<String> = conn
        .query_row(
            "SELECT launch_origin FROM live_session_runs WHERE id = ?1",
            params![args.run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if let Some(ref origin) = run_exists {
        if origin == "console_turn" {
            return Ok(());
        }
    } else {
        conn.execute(
            "INSERT INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                args.run_id,
                thread_id,
                args.provider,
                args.device_id,
                session_cwd,
                args.launch_origin,
                ts,
            ],
        )
        .map_err(StoreError::from)?;
    }

    let existing_conn_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM live_session_connections WHERE run_id = ?1 AND control_plane = ?2 LIMIT 1",
            params![args.run_id, contract.control_plane],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    let send_cap = args.can_send_input.unwrap_or(contract.can_send_input);
    let released_at = if matches!(args.state, "released" | "ended") {
        Some(ts.clone())
    } else {
        None
    };
    if let Some(cid) = existing_conn_id {
        conn.execute(
            "UPDATE live_session_connections SET \
                state = ?1, external_name = ?2, device_id = ?3, \
                can_send_input = ?4, can_interrupt = ?5, can_terminate = ?6, \
                can_tail_output = ?7, can_resume = ?8, last_health_at = ?9, released_at = ?10 \
             WHERE id = ?11",
            params![
                args.state,
                args.external_name,
                args.device_id,
                send_cap,
                contract.can_interrupt,
                contract.can_terminate,
                contract.can_tail_output,
                contract.can_resume,
                ts,
                released_at,
                cid,
            ],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "INSERT INTO live_session_connections ( \
                run_id, control_plane, acquisition_kind, state, external_name, device_id, \
                can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume, \
                acquired_at, released_at, last_health_at \
             ) VALUES (?1, ?2, 'spawned_control', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?11)",
            params![
                args.run_id,
                contract.control_plane,
                args.state,
                args.external_name,
                args.device_id,
                send_cap,
                contract.can_interrupt,
                contract.can_terminate,
                contract.can_tail_output,
                contract.can_resume,
                ts,
                released_at,
            ],
        )
        .map_err(StoreError::from)?;
    }

    if !matches!(args.state, "detached" | "released" | "ended") {
        conn.execute(
            "UPDATE live_session_catalog SET ended_at = NULL, updated_at = ?1 WHERE session_id = ?2",
            params![ts, args.session_id],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "UPDATE live_session_catalog SET updated_at = ?1 WHERE session_id = ?2",
            params![ts, args.session_id],
        )
        .map_err(StoreError::from)?;
    }

    upsert_live_thread_alias(
        conn,
        &thread_id,
        args.provider,
        "provider_session_id",
        args.provider_session_id,
        args.observed_at,
    )?;
    upsert_live_thread_alias(
        conn,
        &thread_id,
        args.provider,
        "source_path",
        args.source_path,
        args.observed_at,
    )?;
    Ok(())
}

pub(crate) fn upsert_live_launch_readiness(
    conn: &Connection,
    session_id: &str,
    owner_id: i64,
    device_id: &str,
    provider: &str,
    execution_lifetime: &str,
    state: &str,
    command_id: &str,
    client_request_id: Option<&str>,
    machine_id: Option<&str>,
    project: Option<&str>,
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let owner_key = owner_id.to_string();
    let now_str = format_sqlite_naive_utc(now);
    let exp_str = expires_at.map(format_sqlite_naive_utc);
    conn.execute(
        "INSERT INTO live_launch_readiness ( \
            session_id, owner_id, client_request_id, provider, device_id, machine_id, \
            project, execution_lifetime, state, command_id, error_code, error_message, \
            expires_at, created_at, updated_at \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, NULL, ?11, ?12, ?12) \
         ON CONFLICT(session_id) DO UPDATE SET \
            owner_id = excluded.owner_id, client_request_id = excluded.client_request_id, \
            provider = excluded.provider, device_id = excluded.device_id, \
            machine_id = excluded.machine_id, project = excluded.project, \
            execution_lifetime = excluded.execution_lifetime, state = excluded.state, \
            command_id = excluded.command_id, error_code = NULL, error_message = NULL, \
            expires_at = excluded.expires_at, updated_at = excluded.updated_at",
        params![
            session_id,
            owner_key,
            client_request_id,
            provider,
            device_id,
            machine_id,
            project,
            execution_lifetime,
            state,
            command_id,
            exp_str,
            now_str,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn enqueue_managed_local_launch_outbox(
    conn: &Connection,
    session_id: &str,
    launch_payload: &Value,
    started_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let prune_cutoff =
        format_sqlite_naive_utc(Utc::now() - Duration::days(LAUNCH_RECEIPT_RETENTION_DAYS));
    conn.execute(
        "DELETE FROM live_archive_outbox \
         WHERE kind = ?1 AND drained_at IS NOT NULL AND drained_at < ?2",
        params![MANAGED_LOCAL_LAUNCH_OUTBOX_KIND, prune_cutoff],
    )
    .map_err(StoreError::from)?;

    let key = format!("{MANAGED_LOCAL_LAUNCH_OUTBOX_KIND}:{session_id}");
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM live_archive_outbox WHERE idempotency_key = ?1 LIMIT 1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if exists.is_some() {
        return Ok(());
    }
    let payload_json = serde_json::to_string(&json!({"launch": launch_payload}))
        .map_err(|e| StoreError::Sqlite(format!("failed to serialize launch outbox: {e}")))?;
    let drained_str = format_sqlite_naive_utc(started_at);
    let created_str = format_sqlite_naive_utc(Utc::now());
    conn.execute(
        "INSERT INTO live_archive_outbox \
         (idempotency_key, kind, payload_json, created_at, drained_at, attempts) \
         VALUES (?1, ?2, ?3, ?4, ?5, 0)",
        params![
            key,
            MANAGED_LOCAL_LAUNCH_OUTBOX_KIND,
            payload_json,
            created_str,
            drained_str,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

// =========================================================================
// CatalogWriteStore methods
// =========================================================================

impl CatalogWriteStore {
    /// Mirrors `LaunchMixin.create_continuation_session`.
    pub fn create_continuation_session(
        &self,
        data: &Map<String, Value>,
        now: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let parent_session_id = data["parent_session_id"].as_str().unwrap_or("");
        let owner_id = data["owner_id"].as_i64().unwrap_or(0);
        let client_request_id = data["client_request_id"].as_str().unwrap_or("");
        let target_device_id = data["target_device_id"].as_str().unwrap_or("").trim();
        let target_cwd = data["target_cwd"].as_str().unwrap_or("").trim();
        let message = data["message"].as_str().unwrap_or("");
        let mechanism = opt_str(data, "mechanism").unwrap_or("handoff_brief");
        let provider_prompt_prefix = data.get("provider_prompt_prefix").and_then(|v| {
            if v.is_null() {
                None
            } else {
                Some(
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string()),
                )
            }
        });
        let requested_model = opt_str(data, "model").map(str::to_string);
        let child_session_id = data["session_id"].as_str().unwrap_or("");
        let child_thread_id = data["thread_id"].as_str().unwrap_or("");
        let display_name = opt_str(data, "display_name");
        let launch_surface = opt_str(data, "launch_surface").unwrap_or("console");

        self.with_write_tx(|conn| {
            if !session_explicitly_belongs_to_owner(conn, parent_session_id, owner_id)? {
                return Ok(json!({"found": false}));
            }
            let mut parent = load_parent_catalog(conn, parent_session_id)?;
            let storage_parent = load_storage_parent(conn, parent_session_id)?;
            if parent.is_none() && storage_parent.is_none() {
                return Ok(json!({"found": false}));
            }
            let now_str = format_sqlite_naive_utc(now);
            if parent.is_none() {
                let sp = storage_parent.as_ref().unwrap();
                let started = sp.started_at.as_deref().unwrap_or(&now_str);
                let last_act = sp.last_activity_at.as_deref().unwrap_or(&now_str);
                let created = sp.created_at.as_deref().unwrap_or(&now_str);
                let env = sp.environment.as_deref().unwrap_or("development");
                let origin = sp.origin_kind.as_deref().unwrap_or("shadow");
                conn.execute(
                    "INSERT INTO live_session_catalog ( \
                        session_id, provider, environment, project, device_id, device_name, cwd, \
                        git_repo, git_branch, started_at, last_activity_at, \
                        user_messages, assistant_messages, tool_calls, \
                        summary_title, anchor_title, anchor_title_source, \
                        first_user_message_preview, origin_kind, created_at, updated_at \
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                    params![
                        parent_session_id,
                        sp.provider,
                        env,
                        sp.project,
                        sp.machine_id,
                        sp.cwd,
                        sp.git_repo,
                        sp.git_branch,
                        started,
                        last_act,
                        sp.user_messages,
                        sp.assistant_messages,
                        sp.tool_calls,
                        sp.summary_title,
                        sp.anchor_title,
                        sp.anchor_title_source,
                        sp.first_user_message_preview,
                        origin,
                        created,
                        now_str,
                    ],
                )
                .map_err(StoreError::from)?;
                parent = load_parent_catalog(conn, parent_session_id)?;
            }
            let mut parent = parent.unwrap();

            let child_provider = opt_str(data, "target_provider")
                .unwrap_or(&parent.provider)
                .to_string();
            let changing_agent = child_provider != parent.provider;
            if changing_agent && mechanism != "handoff_brief" {
                return Ok(json!({"found": true, "unavailable": "native_fork_provider_mismatch"}));
            }

            // Idempotency check
            let existing: Option<(String, String, String, String, String, Option<String>, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT r.id, r.text, r.client_request_id, t.session_id, t.id, \
                            t.device_id, t.cwd, t.provider_config_json \
                     FROM live_session_input_receipts r \
                     JOIN live_session_threads t ON t.session_id = r.session_id \
                     WHERE r.owner_id = ?1 AND r.client_request_id = ?2 AND t.parent_session_id = ?3 \
                     LIMIT 1",
                    params![owner_id, client_request_id, parent_session_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((rec_id, rec_text, rec_crid, c_sid, c_tid, c_dev, c_cwd, c_pcfg)) = existing {
                let turn_sql = format!(
                    "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE receipt_id = ?1 LIMIT 1"
                );
                let turn: Option<ConsoleTurnRow> = conn
                    .query_row(&turn_sql, params![rec_id], console_turn_from_row)
                    .optional()
                    .map_err(StoreError::from)?;
                let Some(turn) = turn else {
                    return Ok(json!({"found": true, "unavailable": "continuation_turn_missing"}));
                };
                let exact = turn.provider == child_provider
                    && turn.model == requested_model
                    && rec_text == message
                    && c_dev.as_deref().unwrap_or("") == target_device_id
                    && c_cwd.as_deref().unwrap_or("") == target_cwd;
                let mech = if turn.fork_from_session_id.is_some() {
                    "native_fork"
                } else {
                    "handoff_brief"
                };
                let turn_dto = if exact {
                    let obs_now = Utc::now();
                    let briefs = vec![TurnBrief {
                        id: turn.id.clone(),
                        thread_id: turn.thread_id.clone(),
                        run_id: turn.run_id.clone(),
                        state: turn.state.clone(),
                        updated_at: turn.updated_at.as_deref().and_then(parse_sqlite_utc),
                        terminal_at: turn.terminal_at.as_deref().and_then(parse_sqlite_utc),
                        started_at: None,
                        transcript_started_at: turn
                            .transcript_started_at
                            .as_deref()
                            .and_then(parse_sqlite_utc),
                    }];
                    let reporting = console_turns_with_reporting_run(conn, &briefs, obs_now)?;
                    live_console_turn_dto(
                        &turn,
                        Some(&rec_text),
                        Some(&rec_crid),
                        c_pcfg.as_deref(),
                        None,
                        None,
                        obs_now,
                        &reporting,
                    )
                } else {
                    Value::Null
                };
                return Ok(json!({
                    "found": true,
                    "created": false,
                    "idempotency_conflict": !exact,
                    "session_id": c_sid,
                    "thread_id": c_tid,
                    "mechanism": mech,
                    "turn": turn_dto,
                }));
            }

            // Check inside the same write transaction as the new child, after
            // replay lookup. Two devices must not advance the same head.
            if mechanism == "native_fork" {
                let kind = crate::store_session_facts::BRANCH_KIND_SQL;
                let moved: bool = conn.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM live_session_threads t
                       WHERE t.parent_session_id = ?1 AND t.is_primary = 1 AND ({kind}) = 'continuation'
                         AND NOT EXISTS (SELECT 1 FROM session_tombstones s WHERE s.session_id = t.session_id))"),
                    params![parent_session_id], |r| r.get(0)
                ).map_err(StoreError::from)?;
                if moved {
                    return Ok(json!({"found": true, "unavailable": "conversation_moved"}));
                }
            }

            // Ensure parent_thread exists
            let mut parent_thread_id: Option<String> = None;
            let mut parent_thread_branch_kind: Option<String> = None;
            let mut parent_thread_parent_sid: Option<String> = None;
            let mut parent_thread_cfg: Option<String> = None;
            if let Some(ref ptid) = parent.primary_thread_id {
                let row: Option<(String, Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT id, branch_kind, parent_session_id, provider_config_json \
                         FROM live_session_threads WHERE id = ?1",
                        params![ptid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some((id, bk, psid, pcfg)) = row {
                    parent_thread_id = Some(id);
                    parent_thread_branch_kind = bk;
                    parent_thread_parent_sid = psid;
                    parent_thread_cfg = pcfg;
                }
            }
            if parent_thread_id.is_none() {
                let synth_id = Uuid::new_v4().to_string();
                let dev = parent
                    .device_id
                    .as_deref()
                    .or_else(|| storage_parent.as_ref().and_then(|s| s.machine_id.as_deref()));
                let cwd = parent
                    .cwd
                    .as_deref()
                    .or_else(|| storage_parent.as_ref().and_then(|s| s.cwd.as_deref()));
                let created = parent.started_at.as_deref().unwrap_or(&now_str);
                conn.execute(
                    "INSERT INTO live_session_threads \
                     (id, session_id, provider, device_id, cwd, provider_config_json, branch_kind, is_primary, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, '{}', 'root', 1, ?6, ?7)",
                    params![synth_id, parent_session_id, parent.provider, dev, cwd, created, now_str],
                )
                .map_err(StoreError::from)?;
                conn.execute(
                    "UPDATE live_session_catalog SET primary_thread_id = ?1 WHERE session_id = ?2",
                    params![synth_id, parent_session_id],
                )
                .map_err(StoreError::from)?;
                parent.primary_thread_id = Some(synth_id.clone());
                if let Some(psid) = storage_parent
                    .as_ref()
                    .and_then(|s| s.provider_session_id.as_deref())
                {
                    upsert_live_thread_alias(
                        conn,
                        &synth_id,
                        &parent.provider,
                        "provider_session_id",
                        Some(psid),
                        now,
                    )?;
                }
                parent_thread_id = Some(synth_id);
                parent_thread_branch_kind = Some("root".to_string());
                parent_thread_cfg = Some("{}".to_string());
            }
            let parent_thread_id = parent_thread_id.unwrap();

            let mut parent_alias =
                load_latest_provider_alias(conn, &parent_thread_id, &parent.provider)?;
            if parent_alias.is_none() {
                if let Some(psid) = storage_parent
                    .as_ref()
                    .and_then(|s| s.provider_session_id.as_deref())
                {
                    upsert_live_thread_alias(
                        conn,
                        &parent_thread_id,
                        &parent.provider,
                        "provider_session_id",
                        Some(psid),
                        now,
                    )?;
                    parent_alias =
                        load_latest_provider_alias(conn, &parent_thread_id, &parent.provider)?;
                }
            }
            if mechanism == "native_fork"
                && parent_alias.as_deref().map(str::is_empty).unwrap_or(true)
            {
                return Ok(json!({"found": true, "unavailable": "native_fork_identity_missing"}));
            }

            // Walk continuation chain (cycle-safe, max 64 hops) to inherit root title/preview
            let mut root_session_id = parent_session_id.to_string();
            let mut walk_bk = parent_thread_branch_kind;
            let mut walk_psid = parent_thread_parent_sid;
            let mut seen_walk: HashSet<String> = HashSet::new();
            seen_walk.insert(parent_session_id.to_string());
            for _ in 0..64 {
                if walk_bk.as_deref() != Some("continuation") {
                    break;
                }
                let Some(next_sid) = walk_psid.clone().filter(|s| !s.is_empty()) else {
                    break;
                };
                if !seen_walk.insert(next_sid.clone()) {
                    break;
                }
                root_session_id = next_sid.clone();
                let next_ptid: Option<String> = conn
                    .query_row(
                        "SELECT primary_thread_id FROM live_session_catalog WHERE session_id = ?1",
                        params![next_sid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                    .flatten();
                let next_thread: Option<(Option<String>, Option<String>)> = if let Some(ptid) = next_ptid {
                    conn.query_row(
                        "SELECT branch_kind, parent_session_id FROM live_session_threads WHERE id = ?1",
                        params![ptid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                } else {
                    conn.query_row(
                        "SELECT branch_kind, parent_session_id FROM live_session_threads \
                         WHERE session_id = ?1 AND is_primary = 1 LIMIT 1",
                        params![next_sid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                };
                match next_thread {
                    Some((bk, psid)) => {
                        walk_bk = bk;
                        walk_psid = psid;
                    }
                    None => {
                        walk_bk = None;
                        walk_psid = None;
                    }
                }
            }

            let root_cat = load_parent_catalog(conn, &root_session_id)?;
            let root_storage = load_storage_parent(conn, &root_session_id)?;
            let nonempty = |o: Option<&str>| o.filter(|s| !s.is_empty()).map(str::to_string);

            let inherited_anchor_title = (if parent.anchor_title_source.as_deref() == Some("user") {
                nonempty(parent.anchor_title.as_deref())
            } else {
                None
            })
            .or_else(|| root_cat.as_ref().and_then(|c| nonempty(c.anchor_title.as_deref())))
            .or_else(|| root_storage.as_ref().and_then(|s| nonempty(s.anchor_title.as_deref())))
            .or_else(|| nonempty(parent.anchor_title.as_deref()));

            let inherited_anchor_source = if parent.anchor_title_source.as_deref() == Some("user")
                && nonempty(parent.anchor_title.as_deref()).is_some()
            {
                Some("user".to_string())
            } else {
                root_cat
                    .as_ref()
                    .and_then(|c| nonempty(c.anchor_title_source.as_deref()))
                    .or_else(|| {
                        root_storage
                            .as_ref()
                            .and_then(|s| nonempty(s.anchor_title_source.as_deref()))
                    })
                    .or_else(|| nonempty(parent.anchor_title_source.as_deref()))
            };

            let inherited_summary_title = display_name
                .map(str::to_string)
                .or_else(|| inherited_anchor_title.clone())
                .or_else(|| root_cat.as_ref().and_then(|c| nonempty(c.summary_title.as_deref())))
                .or_else(|| root_storage.as_ref().and_then(|s| nonempty(s.summary_title.as_deref())))
                .or_else(|| nonempty(parent.summary_title.as_deref()));

            let inherited_first_preview = root_cat
                .as_ref()
                .and_then(|c| nonempty(c.first_user_message_preview.as_deref()))
                .or_else(|| {
                    root_storage
                        .as_ref()
                        .and_then(|s| nonempty(s.first_user_message_preview.as_deref()))
                })
                .or_else(|| nonempty(parent.first_user_message_preview.as_deref()));

            let mut child_pcfg = Map::new();
            let child_effort = if data.contains_key("effort") || changing_agent {
                opt_str(data, "effort").map(str::to_string)
            } else {
                parent_thread_cfg.as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|cfg| cfg.get("effort")?.as_str().map(str::to_string))
            };
            if let Some(ref effort) = child_effort {
                child_pcfg.insert("effort".to_string(), json!(effort));
            }
            if let Some(ref m) = requested_model {
                child_pcfg.insert("model".to_string(), Value::String(m.clone()));
            }
            let child_pcfg_json = canonical_json_compact(&Value::Object(child_pcfg.clone()));

            let mut shell = Map::new();
            shell.insert("session_id".to_string(), json!(child_session_id));
            shell.insert("thread_id".to_string(), json!(child_thread_id));
            shell.insert("owner_id".to_string(), json!(owner_id));
            shell.insert("provider".to_string(), json!(child_provider));
            shell.insert("device_id".to_string(), json!(target_device_id));
            shell.insert("cwd".to_string(), json!(target_cwd));
            shell.insert("project".to_string(), json!(parent.project));
            shell.insert("git_repo".to_string(), json!(parent.git_repo));
            shell.insert("git_branch".to_string(), json!(parent.git_branch));
            shell.insert("display_name".to_string(), json!(display_name));
            shell.insert("anchor_title".to_string(), json!(inherited_anchor_title));
            shell.insert("anchor_title_source".to_string(), json!(inherited_anchor_source));
            shell.insert("summary_title".to_string(), json!(inherited_summary_title));
            shell.insert(
                "first_user_message_preview".to_string(),
                json!(inherited_first_preview),
            );
            shell.insert("provider_config".to_string(), Value::Object(child_pcfg));
            shell.insert("launch_actor".to_string(), json!("user"));
            shell.insert("launch_surface".to_string(), json!(launch_surface));
            shell.insert("parent_thread_id".to_string(), json!(parent_thread_id));
            shell.insert("parent_session_id".to_string(), json!(parent_session_id));
            // A summary starts a separate chat. Only native history advances the thread.
            let branch_kind = if mechanism == "native_fork" { "continuation" } else { "fork" };
            shell.insert("branch_kind".to_string(), json!(branch_kind));

            create_live_console_session_shell(conn, &shell, now)?;
            let shell_val = Value::Object(shell.clone());
            enqueue_console_session_create_outbox(conn, &shell_val, child_session_id, now)?;

            if mechanism == "native_fork" {
                if let Some(ref alias_val) = parent_alias {
                    if !alias_val.is_empty() {
                        conn.execute(
                            "INSERT INTO live_session_thread_aliases \
                             (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
                             VALUES (?1, ?2, 'forked_from_provider_session_id', ?3, ?4, ?4)",
                            params![child_thread_id, child_provider, alias_val, now_str],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }

            let receipt_id = Uuid::new_v4().to_string();
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();
            let fork_provider_tid = if mechanism == "native_fork" {
                parent_alias.clone()
            } else {
                None
            };
            let fork_sid = if mechanism == "native_fork" {
                Some(parent_session_id.to_string())
            } else {
                None
            };

            conn.execute(
                "INSERT INTO live_session_input_receipts ( \
                    id, owner_id, session_id, thread_id, provider, device_id, origin, \
                    client_request_id, intent, status, text, delivery_request_id, created_at, updated_at \
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'user', ?7, 'auto', 'delivering', ?8, ?9, ?10, ?10)",
                params![
                    receipt_id,
                    owner_id,
                    child_session_id,
                    child_thread_id,
                    child_provider,
                    target_device_id,
                    client_request_id,
                    message,
                    run_id,
                    now_str,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_console_turns ( \
                    id, session_id, thread_id, receipt_id, run_id, state, provider, device_id, cwd, \
                    model, effort, resume_provider_thread_id, fork_from_provider_thread_id, \
                    fork_from_session_id, provider_prompt_prefix, created_at, updated_at \
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'starting', ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12, ?13, ?14, ?14)",
                params![
                    turn_id,
                    child_session_id,
                    child_thread_id,
                    receipt_id,
                    run_id,
                    child_provider,
                    target_device_id,
                    target_cwd,
                    requested_model,
                    child_effort,
                    fork_provider_tid,
                    fork_sid,
                    provider_prompt_prefix,
                    now_str,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_session_runs \
                 (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
                params![
                    run_id,
                    child_thread_id,
                    child_provider,
                    target_device_id,
                    target_cwd,
                    now_str,
                ],
            )
            .map_err(StoreError::from)?;

            let commit_seq = Self::advance_commit_seq(conn, now)?;
            let turn_row = ConsoleTurnRow {
                id: turn_id,
                session_id: child_session_id.to_string(),
                thread_id: child_thread_id.to_string(),
                receipt_id: Some(receipt_id),
                run_id: Some(run_id),
                state: "starting".to_string(),
                report_id: None,
                attachments_json: None,
                provider: child_provider,
                device_id: Some(target_device_id.to_string()),
                cwd: Some(target_cwd.to_string()),
                model: requested_model.clone(),
                effort: child_effort,
                origin: None,
                wake_id: None,
                invocation_id: None,
                resume_provider_thread_id: None,
                fork_from_provider_thread_id: fork_provider_tid,
                fork_from_session_id: fork_sid,
                provider_prompt_prefix,
                error: None,
                created_at: Some(now_str.clone()),
                updated_at: Some(now_str),
                terminal_at: None,
                transcript_started_at: None,
            };
            let empty_reporting = HashSet::new();
            let turn_dto = live_console_turn_dto(
                &turn_row,
                Some(message),
                Some(client_request_id),
                Some(&child_pcfg_json),
                None,
                None,
                now,
                &empty_reporting,
            );
            Ok(json!({
                "found": true,
                "created": true,
                "commit_seq": commit_seq.to_string(),
                "session_id": child_session_id,
                "thread_id": child_thread_id,
                "mechanism": mechanism,
                "turn": turn_dto,
            }))
        })
    }

    /// Mirrors `SessionsMixin.insert_session_provider_facts`.
    pub fn insert_session_provider_facts(
        &self,
        session_id: &str,
        source_epoch: &str,
        provider_facts: &[ValidatedProviderFact],
        now: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let cur_seq = CatalogWriteStore::current_commit_seq(conn)?;
            let inserted = insert_provider_facts_tx(
                conn,
                session_id,
                source_epoch,
                provider_facts,
                cur_seq,
                now,
            )?;
            let reconciled = reconcile_delegation_from_task_notifications(
                conn,
                session_id,
                provider_facts,
                None,
                now,
            )?;
            if inserted > 0 {
                let next_seq = Self::advance_commit_seq(conn, now)?;
                advance_transcript_revision(conn, &[session_id.to_string()], next_seq)?;
            }
            let final_seq = CatalogWriteStore::current_commit_seq(conn)?;
            Ok(json!({
                "inserted": inserted,
                "delegation_reconciled": reconciled,
                "commit_seq": final_seq.to_string(),
            }))
        })
    }

    /// Mirrors `LaunchMixin.create_local_launch`.
    pub fn create_local_launch(
        &self,
        launch: &Map<String, Value>,
        started_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let plan = launch["plan"].as_object().unwrap();
        let session_id = plan["session_id"].as_str().unwrap_or("");
        let owner_id = launch["owner_id"].as_i64().unwrap_or(0);
        let git_repo = launch.get("git_repo").and_then(|v| v.as_str());
        let git_branch = launch.get("git_branch").and_then(|v| v.as_str());
        let provider = plan["provider"].as_str().unwrap_or("");
        let device_id = plan["device_id"].as_str().unwrap_or("");
        let cwd = plan["cwd"].as_str().unwrap_or("");
        let project = plan["project"].as_str().unwrap_or("");
        let display_name = plan.get("display_name").and_then(|v| v.as_str());
        let managed_session_name = plan.get("managed_session_name").and_then(|v| v.as_str());
        let permission_mode = plan["permission_mode"].as_str().unwrap_or("provider_local");
        let launch_actor = plan.get("launch_actor").and_then(|v| v.as_str());
        let launch_surface = plan.get("launch_surface").and_then(|v| v.as_str());
        let environment = plan
            .get("environment")
            .and_then(|v| v.as_str())
            .unwrap_or("development");
        let origin_kind = plan.get("origin_kind").and_then(|v| v.as_str());
        let expected_provider_session_id = opt_str(plan, "provider_session_id");
        let provider_config = plan.get("provider_config").unwrap_or(&Value::Null);

        let command_id = format!("managed-local-{session_id}");
        let thread_id = primary_thread_id_for_session(session_id);
        let run_id = managed_local_run_id_for_session(session_id);

        let replay_contract = json!({
            "owner_id": owner_id,
            "git_repo": git_repo,
            "git_branch": git_branch,
            "plan": Value::Object(plan.clone()),
        });
        let launch_fingerprint = compute_launch_fingerprint(&replay_contract);

        self.with_write_tx(|conn| {
            // Check existing launch attempt by command_id
            let existing: Option<(
                String,
                Option<String>,
                Option<i64>,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = conn
                .query_row(
                    "SELECT session_id, thread_id, owner_id, provider, host_id, \
                            launch_fingerprint, state, execution_lifetime, error_code, error_message \
                     FROM live_session_launch_attempts WHERE command_id = ?1",
                    params![command_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((
                ex_sid,
                ex_tid,
                ex_owner,
                ex_prov,
                ex_host,
                ex_fp,
                ex_state,
                ex_life,
                ex_ecode,
                ex_emsg,
            )) = existing
            {
                let cat: Option<(Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT cwd, project, git_repo, git_branch, permission_mode \
                         FROM live_session_catalog WHERE session_id = ?1",
                        params![session_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;

                let provider_alias_ok = if let Some(psid) = expected_provider_session_id {
                    let found: Option<i64> = conn
                        .query_row(
                            "SELECT id FROM live_session_thread_aliases \
                             WHERE thread_id = ?1 AND provider = ?2 \
                               AND alias_kind = 'provider_session_id' AND alias_value = ?3 LIMIT 1",
                            params![ex_tid.as_deref().unwrap_or(""), provider, psid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    found.is_some()
                } else {
                    true
                };

                let cat_matches = match cat {
                    Some((c_cwd, c_proj, c_repo, c_branch, c_pm)) => {
                        c_cwd.as_deref().unwrap_or("") == cwd
                            && c_proj.as_deref().unwrap_or("") == project
                            && c_repo.as_deref().unwrap_or("") == git_repo.unwrap_or("")
                            && c_branch.as_deref().unwrap_or("") == git_branch.unwrap_or("")
                            && c_pm.as_deref().unwrap_or("") == permission_mode
                    }
                    None => false,
                };
                let fp_matches = ex_fp
                    .as_deref()
                    .map(|fp| fp == launch_fingerprint)
                    .unwrap_or(true);

                let exact_replay = ex_sid == session_id
                    && ex_tid.as_deref().unwrap_or("") == thread_id
                    && ex_owner == Some(owner_id)
                    && ex_prov == provider
                    && ex_host.as_deref().unwrap_or("") == device_id
                    && cat_matches
                    && provider_alias_ok
                    && fp_matches;

                let launch_dto = if exact_replay {
                    project_live_launch_result(
                        &ex_sid,
                        ex_state.as_deref(),
                        ex_life.as_deref(),
                        ex_ecode.as_deref(),
                        ex_emsg.as_deref(),
                    )
                } else {
                    Value::Null
                };
                let commit_seq = CatalogWriteStore::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": exact_replay,
                    "idempotency_conflict": !exact_replay,
                    "run_id": run_id,
                    "provider_session_id": expected_provider_session_id,
                    "launch": launch_dto,
                    "commit_seq": commit_seq.to_string(),
                }));
            }

            if let Some(psid) = expected_provider_session_id {
                let bound_tid: Option<String> = conn
                    .query_row(
                        "SELECT thread_id FROM live_session_thread_aliases \
                         WHERE provider = ?1 AND alias_kind = 'provider_session_id' AND alias_value = ?2 LIMIT 1",
                        params![provider, psid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(btid) = bound_tid {
                    if btid != thread_id {
                        let commit_seq = CatalogWriteStore::current_commit_seq(conn)?;
                        return Ok(json!({
                            "created": false,
                            "exact_replay": false,
                            "idempotency_conflict": false,
                            "conflict": "provider session identity is already bound to another live thread",
                            "run_id": run_id,
                            "provider_session_id": psid,
                            "launch": Value::Null,
                            "commit_seq": commit_seq.to_string(),
                        }));
                    }
                }
            }

            conn.execute_batch("SAVEPOINT sp_create_launch")
                .map_err(StoreError::from)?;

            create_live_launch_catalog_shell(
                conn,
                &LaunchShellArgs {
                    session_id,
                    thread_id: &thread_id,
                    run_id: None,
                    owner_id,
                    provider,
                    device_id,
                    device_name: device_id,
                    cwd,
                    project,
                    git_repo,
                    git_branch,
                    display_name,
                    initial_prompt: None,
                    execution_lifetime: "live_control",
                    client_request_id: None,
                    command_id: &command_id,
                    launch_fingerprint: Some(&launch_fingerprint),
                    started_at,
                    expires_at,
                    launch_actor,
                    launch_surface,
                    permission_mode,
                    provider_config,
                    environment,
                    origin_kind,
                },
            )?;

            let requires_readiness = managed_provider_requires_readiness_proof(provider);
            let conn_state = if managed_provider_has_lease_observer(provider) || requires_readiness {
                "detached"
            } else {
                "attached"
            };
            attach_live_catalog_control_for_launch(
                conn,
                &AttachControlArgs {
                    session_id,
                    provider,
                    device_id: Some(device_id),
                    state: conn_state,
                    external_name: managed_session_name,
                    run_id: &run_id,
                    provider_session_id: expected_provider_session_id,
                    source_path: None,
                    can_send_input: if requires_readiness { Some(0) } else { None },
                    launch_origin: "longhouse_spawned",
                    observed_at: started_at,
                },
            )?;

            let persisted_psid: Option<String> = conn
                .query_row(
                    "SELECT alias_value FROM live_session_thread_aliases \
                     WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'provider_session_id' LIMIT 1",
                    params![thread_id, provider],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .map(|s: String| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if persisted_psid.as_deref() != expected_provider_session_id {
                conn.execute_batch("ROLLBACK TO sp_create_launch; RELEASE sp_create_launch")
                    .map_err(StoreError::from)?;
                let commit_seq = CatalogWriteStore::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": false,
                    "idempotency_conflict": false,
                    "conflict": "provider session identity could not be bound to the launch thread",
                    "run_id": run_id,
                    "provider_session_id": expected_provider_session_id,
                    "launch": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                }));
            }
            conn.execute_batch("RELEASE sp_create_launch")
                .map_err(StoreError::from)?;

            upsert_live_launch_readiness(
                conn,
                session_id,
                owner_id,
                device_id,
                provider,
                "live_control",
                "pending",
                &command_id,
                None,
                Some(device_id),
                Some(project),
                Some(expires_at),
                started_at,
            )?;

            let outbox_launch = json!({
                "owner_id": owner_id,
                "git_repo": git_repo,
                "git_branch": git_branch,
                "started_at": format_python_utc_iso(started_at),
                "plan": Value::Object(plan.clone()),
            });
            enqueue_managed_local_launch_outbox(conn, session_id, &outbox_launch, started_at)?;

            let commit_seq = Self::advance_commit_seq(conn, started_at)?;
            let launch_dto =
                project_live_launch_result(session_id, Some("pending"), Some("live_control"), None, None);
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "idempotency_conflict": false,
                "run_id": run_id,
                "provider_session_id": persisted_psid,
                "launch": launch_dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Mirrors `LaunchMixin.finish_local_launch`.
    pub fn finish_local_launch(
        &self,
        outcome: &Map<String, Value>,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let session_id = outcome["session_id"].as_str().unwrap_or("");
        let run_id = outcome["run_id"].as_str().unwrap_or("");
        let owner_id = outcome["owner_id"].as_i64().unwrap_or(0);
        let device_id = outcome["device_id"].as_str().unwrap_or("");
        let requested_state = outcome["state"].as_str().unwrap_or("");
        let error_code = outcome.get("error_code").and_then(|v| v.as_str());
        let error_message = outcome.get("error_message").and_then(|v| v.as_str());

        self.with_write_tx(|conn| {
            type AttemptRow = (
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<i64>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            );
            let mut attempt: Option<AttemptRow> = conn
                .query_row(
                    "SELECT id, session_id, thread_id, run_id, owner_id, host_id, \
                            command_id, state, execution_lifetime, error_code, error_message \
                     FROM live_session_launch_attempts \
                     WHERE session_id = ?1 AND run_id = ?2",
                    params![session_id, run_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;
            if attempt.is_none() {
                let legacy_cmd = format!("managed-local-{session_id}");
                attempt = conn
                    .query_row(
                        "SELECT id, session_id, thread_id, run_id, owner_id, host_id, \
                                command_id, state, execution_lifetime, error_code, error_message \
                         FROM live_session_launch_attempts \
                         WHERE session_id = ?1 AND command_id = ?2 AND run_id IS NULL",
                        params![session_id, legacy_cmd],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                                r.get(8)?,
                                r.get(9)?,
                                r.get(10)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(StoreError::from)?;
            }
            let Some((
                attempt_id,
                att_sid,
                att_tid,
                att_rid,
                att_owner,
                att_host,
                att_cmd,
                att_state,
                att_life,
                att_ecode,
                att_emsg,
            )) = attempt
            else {
                return Ok(json!({"found": false, "idempotency_conflict": false}));
            };

            let run_row: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT thread_id, host_id FROM live_session_runs WHERE id = ?1",
                    params![run_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let identity_matches = match &run_row {
                Some((r_tid, r_host)) => {
                    att_sid == session_id
                        && att_owner.unwrap_or(0) == owner_id
                        && att_host.as_deref().unwrap_or("") == device_id
                        && Some(r_tid.as_str()) == att_tid.as_deref()
                        && r_host.as_deref().unwrap_or("") == device_id
                }
                None => false,
            };
            if !identity_matches {
                return Ok(json!({"found": true, "idempotency_conflict": true}));
            }
            let (run_thread_id, _) = run_row.unwrap();

            let latest_run_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_runs WHERE thread_id = ?1 \
                     ORDER BY CASE WHEN ended_at IS NULL THEN 0 ELSE 1 END ASC, \
                              started_at DESC, id DESC LIMIT 1",
                    params![run_thread_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if latest_run_id.as_deref().unwrap_or("") != run_id {
                return Ok(json!({"found": true, "idempotency_conflict": true}));
            }

            let current_state = att_state.as_deref().unwrap_or("pending");
            if matches!(current_state, "adopted" | "failed" | "abandoned") {
                let exact_replay = current_state == requested_state
                    && att_rid.as_deref().unwrap_or(run_id) == run_id
                    && att_ecode.as_deref() == error_code
                    && att_emsg.as_deref() == error_message;
                let commit_seq = CatalogWriteStore::current_commit_seq(conn)?;
                let launch_dto = project_live_launch_result(
                    &att_sid,
                    Some(current_state),
                    att_life.as_deref(),
                    att_ecode.as_deref(),
                    att_emsg.as_deref(),
                );
                return Ok(json!({
                    "found": true,
                    "exact_replay": exact_replay,
                    "idempotency_conflict": !exact_replay,
                    "launch": launch_dto,
                    "commit_seq": commit_seq.to_string(),
                }));
            }
            if !matches!(current_state, "pending" | "dispatched") {
                return Ok(json!({"found": true, "idempotency_conflict": true}));
            }

            let obs_str = format_sqlite_naive_utc(observed_at);
            let terminal = matches!(requested_state, "adopted" | "failed" | "abandoned");
            conn.execute(
                "UPDATE live_session_launch_attempts SET \
                    run_id = ?1, state = ?2, error_code = ?3, error_message = ?4, \
                    expires_at = CASE WHEN ?5 THEN NULL ELSE expires_at END, \
                    updated_at = ?6 \
                 WHERE id = ?7",
                params![
                    run_id,
                    requested_state,
                    error_code,
                    error_message,
                    terminal,
                    obs_str,
                    attempt_id,
                ],
            )
            .map_err(StoreError::from)?;

            let _ = att_cmd;
            if requested_state == "failed" {
                conn.execute(
                    "UPDATE live_session_catalog SET last_activity_at = ?1, updated_at = ?1, ended_at = ?1 \
                     WHERE session_id = ?2",
                    params![obs_str, session_id],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE live_session_catalog SET last_activity_at = ?1, updated_at = ?1 \
                     WHERE session_id = ?2",
                    params![obs_str, session_id],
                )
                .map_err(StoreError::from)?;
            }
            conn.execute(
                "UPDATE live_timeline_cards SET last_activity_at = ?1, updated_at = ?1 \
                 WHERE session_id = ?2",
                params![obs_str, session_id],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "UPDATE live_launch_readiness SET \
                    state = ?1, error_code = ?2, error_message = ?3, expires_at = NULL, updated_at = ?4 \
                 WHERE session_id = ?5",
                params![requested_state, error_code, error_message, obs_str, session_id],
            )
            .map_err(StoreError::from)?;

            if requested_state == "failed" {
                conn.execute(
                    "UPDATE live_session_runs SET ended_at = ?1 WHERE id = ?2",
                    params![obs_str, run_id],
                )
                .map_err(StoreError::from)?;
                conn.execute(
                    "UPDATE live_session_connections SET state = 'released', released_at = ?1 \
                     WHERE run_id = ?2 AND released_at IS NULL",
                    params![obs_str, run_id],
                )
                .map_err(StoreError::from)?;
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let launch_dto = project_live_launch_result(
                &att_sid,
                Some(requested_state),
                att_life.as_deref(),
                error_code,
                error_message,
            );
            Ok(json!({
                "found": true,
                "exact_replay": false,
                "idempotency_conflict": false,
                "launch": launch_dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_still_running_stay_believed_after_one_of_them_finishes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE live_session_state (session_id TEXT PRIMARY KEY, updated_commit_seq INT, \
             updated_at TEXT, delegation_run_id TEXT, delegation_count INT, \
             delegation_valid_until TEXT, delegation_sources_json TEXT)",
        )
        .unwrap();
        let now = Utc::now();
        let last_seen = now - Duration::minutes(40);
        let clip = json!({"claude": {
            "observed_at": format_python_utc_iso(last_seen),
            "valid_until": format_python_utc_iso(last_seen + Duration::minutes(30)),
            "count": 2,
            "items": [{"id": "done", "kind": "subagent"}, {"id": "still-going", "kind": "subagent"}],
        }});
        conn.execute(
            "INSERT INTO live_session_state VALUES ('s', 1, '', 'run', 2, '', ?1)",
            [clip.to_string()],
        )
        .unwrap();
        let payload = json!({"task_id": "done", "status": "completed"});
        let fact = ValidatedProviderFact {
            kind: "delegation.task_notification".to_string(),
            at: now,
            source_position: 1,
            payload: payload.as_object().unwrap().clone(),
        };
        let writes =
            reconcile_delegation_from_task_notifications(&conn, "s", &[fact], Some(2), now).unwrap();
        assert_eq!(writes, 1);
        let (count, valid_until): (i64, String) = conn
            .query_row(
                "SELECT delegation_count, delegation_valid_until FROM live_session_state",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(parse_sqlite_utc(&valid_until).unwrap() > now + Duration::minutes(29));
    }
}
