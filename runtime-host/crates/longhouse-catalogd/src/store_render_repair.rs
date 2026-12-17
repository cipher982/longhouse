//! Store implementations for Slice 2b-W8k-a (3 storage render/repair RPCs):
//! - `storage.render.host_commit.v2` (`commit_host_render_objects`)
//! - `storage.session.render_generation.restore.v2` (`restore_storage_render_generation`)
//! - `storage.session.semantic_projection.repair.v2` (`repair_storage_semantic_projection`)
//!
//! Also exports `pub(crate) recompute_render_generation_projection`,
//! `pub(crate) promote_generation_if_covering`, and `pub(crate) advance_projector_desired_revision`
//! for reuse by `storage.raw_object.commit.v2` (Slice 2b-W8k-b).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use longhouse_catalog_core::render_projection::{
    compare_order_key_json, compute_source_chain_hash, encode_turn_json, fold_turn_tails,
    max_order_key, min_order_key, parse_render_order_key, semantic_title_needs_reset,
    storage_projectors_for_provider, KNOWN_PROJECTORS,
};
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use longhouse_catalog_core::title::sanitize_timeline_title;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::dto::{storage_session_dto, STORAGE_SESSION_SELECT_COLS};
use crate::store::StoreError;
use crate::store_storage_writes::advance_transcript_revision;
use crate::writer_runtime::CatalogWriteStore;

/// Mirrors `_ADVANCE_PROJECTOR_DESIRED_REVISION` in `ingest.py`.
pub(crate) fn advance_projector_desired_revision(
    conn: &Connection,
    projector: &str,
    session_id: &str,
    revision: i64,
    at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let at_ts = format_sqlite_naive_utc(at);
    conn.execute(
        "INSERT INTO projector_state ( \
            projector, session_id, desired_revision, desired_at, completed_revision, \
            status, failure_count, commit_seq, created_at, updated_at \
         ) VALUES (?1, ?2, ?3, ?4, 0, 'idle', 0, ?3, ?4, ?4) \
         ON CONFLICT(projector, session_id) DO UPDATE SET \
            desired_revision = CASE \
                WHEN projector_state.desired_revision < excluded.desired_revision \
                THEN excluded.desired_revision ELSE projector_state.desired_revision END, \
            desired_at = CASE \
                WHEN projector_state.desired_revision < excluded.desired_revision \
                THEN excluded.desired_at ELSE projector_state.desired_at END, \
            commit_seq = CASE \
                WHEN projector_state.commit_seq < excluded.commit_seq \
                THEN excluded.commit_seq ELSE projector_state.commit_seq END, \
            updated_at = excluded.updated_at",
        params![projector, session_id, revision, at_ts],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

/// Mirrors `_generation_covers`.
pub(crate) fn generation_covers(
    conn: &Connection,
    session_id: &str,
    candidate: &str,
    current: &str,
) -> Result<bool, StoreError> {
    let missing: Option<String> = conn
        .query_row(
            "SELECT o.source_envelope_id FROM render_objects o \
             WHERE o.session_id = ?1 AND o.generation_id = ?2 AND o.retired_at IS NULL \
               AND o.source_envelope_id IN ( \
                   SELECT r.envelope_id FROM raw_objects r \
                   WHERE r.session_id = ?1 AND r.retired_at IS NULL AND r.provenance_kind = 'native' \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM render_objects held \
                   WHERE held.generation_id = ?3 \
                     AND held.source_envelope_id = o.source_envelope_id \
                     AND held.retired_at IS NULL \
               ) \
             LIMIT 1",
            params![session_id, current, candidate],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(missing.is_none())
}

/// Mirrors `_recompute_render_generation_projection`.
pub(crate) fn recompute_render_generation_projection(
    conn: &Connection,
    session_id: &str,
    generation_id: &str,
    commit_seq: i64,
    commit_time: DateTime<Utc>,
    reset_derived_title: bool,
    semantic_projection_version: Option<i64>,
    rows_changed: bool,
) -> Result<(), StoreError> {
    struct RenderRow {
        source_envelope_id: String,
        event_count: i64,
        user_messages: i64,
        assistant_messages: i64,
        tool_calls: i64,
        semantic_projection_version: i64,
        first_order_key: Option<String>,
        last_order_key: Option<String>,
        first_user_message_preview: Option<String>,
        first_user_message_title_source: Option<String>,
        last_visible_text_preview: Option<String>,
        turn_tail: Option<String>,
    }

    let mut rows: Vec<RenderRow> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT source_envelope_id, event_count, user_messages, assistant_messages, \
                        tool_calls, COALESCE(semantic_projection_version, 0), \
                        first_order_key, last_order_key, first_user_message_preview, \
                        first_user_message_title_source, last_visible_text_preview, turn_tail \
                 FROM render_objects \
                 WHERE session_id = ?1 AND generation_id = ?2 AND retired_at IS NULL",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![session_id, generation_id], |r| {
                Ok(RenderRow {
                    source_envelope_id: r.get(0)?,
                    event_count: r.get(1)?,
                    user_messages: r.get(2)?,
                    assistant_messages: r.get(3)?,
                    tool_calls: r.get(4)?,
                    semantic_projection_version: r.get(5)?,
                    first_order_key: r.get(6)?,
                    last_order_key: r.get(7)?,
                    first_user_message_preview: r.get(8)?,
                    first_user_message_title_source: r.get(9)?,
                    last_visible_text_preview: r.get(10)?,
                    turn_tail: r.get(11)?,
                })
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            rows.push(r.map_err(StoreError::from)?);
        }
    }

    let mut first_order: Option<&str> = None;
    let mut last_order: Option<&str> = None;
    let mut first_preview_idx: Option<usize> = None;
    let mut last_preview_idx: Option<usize> = None;

    for (idx, row) in rows.iter().enumerate() {
        first_order = min_order_key(first_order, row.first_order_key.as_deref());
        last_order = max_order_key(last_order, row.last_order_key.as_deref());
        if row.first_user_message_preview.is_some() {
            if let Some(ref fk) = row.first_order_key {
                let take = match first_preview_idx {
                    None => true,
                    Some(prev) => {
                        let prev_fk = rows[prev].first_order_key.as_deref().unwrap_or("");
                        compare_order_key_json(fk, prev_fk) == std::cmp::Ordering::Less
                    }
                };
                if take {
                    first_preview_idx = Some(idx);
                }
            }
        }
        if row.last_visible_text_preview.is_some() {
            if let Some(ref lk) = row.last_order_key {
                let take = match last_preview_idx {
                    None => true,
                    Some(prev) => {
                        let prev_lk = rows[prev].last_order_key.as_deref().unwrap_or("");
                        compare_order_key_json(lk, prev_lk) == std::cmp::Ordering::Greater
                    }
                };
                if take {
                    last_preview_idx = Some(idx);
                }
            }
        }
    }

    let source_ids: Vec<String> = rows.iter().map(|r| r.source_envelope_id.clone()).collect();
    let source_chain_hash = compute_source_chain_hash(&source_ids);
    let obj_count = rows.len() as i64;
    let event_count: i64 = rows.iter().map(|r| r.event_count).sum();
    let user_messages: i64 = rows.iter().map(|r| r.user_messages).sum();
    let assistant_messages: i64 = rows.iter().map(|r| r.assistant_messages).sum();
    let tool_calls: i64 = rows.iter().map(|r| r.tool_calls).sum();
    let eff_sem_ver: i64 = semantic_projection_version.unwrap_or_else(|| {
        rows.iter()
            .map(|r| r.semantic_projection_version)
            .min()
            .unwrap_or(0)
    });

    // Fold turn tails in transcript order
    let mut ordered_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.event_count > 0 && r.first_order_key.is_some())
        .map(|(i, _)| i)
        .collect();
    ordered_indices.sort_by(|&a, &b| {
        let ka = rows[a].first_order_key.as_deref().unwrap_or("");
        let kb = rows[b].first_order_key.as_deref().unwrap_or("");
        compare_order_key_json(ka, kb)
    });
    let tails: Vec<Option<Map<String, Value>>> = ordered_indices
        .iter()
        .map(|&i| {
            rows[i]
                .turn_tail
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
        })
        .collect();
    let mut folded = fold_turn_tails(&tails);
    let mut through: Option<&str> = None;
    for &i in &ordered_indices {
        if let Some(ref lk) = rows[i].last_order_key {
            through = max_order_key(through, Some(lk.as_str()));
        }
    }
    folded.insert(
        "through".to_string(),
        through
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    let turn_state_json = encode_turn_json(&folded);

    let commit_ts = format_sqlite_naive_utc(commit_time);
    conn.execute(
        "UPDATE render_generations \
         SET state = 'current', source_chain_hash = ?1, object_count = ?2, event_count = ?3, \
             first_order_key = ?4, last_order_key = ?5, commit_seq = ?6, updated_at = ?7 \
         WHERE generation_id = ?8",
        params![
            source_chain_hash,
            obj_count,
            event_count,
            first_order,
            last_order,
            commit_seq,
            commit_ts,
            generation_id,
        ],
    )
    .map_err(StoreError::from)?;

    if rows_changed {
        advance_transcript_revision(conn, &[session_id.to_string()], commit_seq)?;
    }

    let existing_session: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT first_user_message_preview, summary_title, anchor_title \
             FROM sessions WHERE session_id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(StoreError::from)?;

    let first_preview =
        first_preview_idx.and_then(|i| rows[i].first_user_message_preview.as_deref());
    let title_source =
        first_preview_idx.and_then(|i| rows[i].first_user_message_title_source.as_deref());
    let last_preview = last_preview_idx.and_then(|i| rows[i].last_visible_text_preview.as_deref());
    let fallback_title = sanitize_timeline_title(first_preview, 6);

    let reset_title = reset_derived_title
        && existing_session
            .as_ref()
            .map(|(old_fp, old_st, old_at)| {
                semantic_title_needs_reset(
                    old_fp.as_deref(),
                    old_st.as_deref(),
                    old_at.as_deref(),
                    first_preview,
                )
            })
            .unwrap_or(false);

    if reset_title {
        let reset_summary = sanitize_timeline_title(Some(first_preview.unwrap_or("")), 6);
        conn.execute(
            "UPDATE sessions \
             SET current_render_generation = ?1, user_messages = ?2, assistant_messages = ?3, \
                 tool_calls = ?4, semantic_projection_version = ?5, summary_title = ?6, \
                 anchor_title = NULL, title_retry_at = ?7, title_last_error = NULL, \
                 first_user_message_preview = ?8, title_source_text = ?9, \
                 last_visible_text_preview = ?10, turn_state = ?11 \
             WHERE session_id = ?12",
            params![
                generation_id,
                user_messages,
                assistant_messages,
                tool_calls,
                eff_sem_ver,
                reset_summary,
                commit_ts,
                first_preview,
                title_source,
                last_preview,
                turn_state_json,
                session_id,
            ],
        )
        .map_err(StoreError::from)?;
        conn.execute(
            "UPDATE live_session_catalog \
             SET summary_title = NULL, anchor_title = NULL, title_retry_at = ?1, \
                 title_last_error = NULL, first_user_message_preview = ?2, \
                 last_visible_text_preview = ?3, user_messages = ?4, \
                 assistant_messages = ?5, tool_calls = ?6, updated_at = ?1 \
             WHERE session_id = ?7",
            params![
                commit_ts,
                first_preview,
                last_preview,
                user_messages,
                assistant_messages,
                tool_calls,
                session_id,
            ],
        )
        .map_err(StoreError::from)?;
        conn.execute(
            "UPDATE live_timeline_cards \
             SET summary_title = NULL, first_user_message_preview = ?1, \
                 last_visible_text_preview = ?2, user_messages = ?3, \
                 assistant_messages = ?4, tool_calls = ?5, updated_at = ?6 \
             WHERE session_id = ?7",
            params![
                first_preview,
                last_preview,
                user_messages,
                assistant_messages,
                tool_calls,
                commit_ts,
                session_id,
            ],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "UPDATE sessions \
             SET current_render_generation = ?1, user_messages = ?2, assistant_messages = ?3, \
                 tool_calls = ?4, semantic_projection_version = ?5, \
                 summary_title = COALESCE(summary_title, ?6), \
                 first_user_message_preview = ?7, title_source_text = ?8, \
                 last_visible_text_preview = ?9, turn_state = ?10 \
             WHERE session_id = ?11",
            params![
                generation_id,
                user_messages,
                assistant_messages,
                tool_calls,
                eff_sem_ver,
                fallback_title,
                first_preview,
                title_source,
                last_preview,
                turn_state_json,
                session_id,
            ],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

/// Mirrors `_promote_generation_if_covering`.
pub(crate) fn promote_generation_if_covering(
    conn: &Connection,
    session_id: &str,
    candidate: &str,
    commit_seq: i64,
    commit_time: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let current: Option<String> = conn
        .query_row(
            "SELECT current_render_generation FROM sessions WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .flatten();
    if current.as_deref() == Some(candidate) {
        return Ok(true);
    }
    if let Some(ref cur) = current {
        if !generation_covers(conn, session_id, candidate, cur)? {
            return Ok(false);
        }
    }
    let commit_ts = format_sqlite_naive_utc(commit_time);
    conn.execute(
        "UPDATE render_generations \
         SET state = 'superseded', superseded_at = ?1, commit_seq = ?2, updated_at = ?1 \
         WHERE session_id = ?3 AND generation_id != ?4 AND state = 'current'",
        params![commit_ts, commit_seq, session_id, candidate],
    )
    .map_err(StoreError::from)?;
    recompute_render_generation_projection(
        conn,
        session_id,
        candidate,
        commit_seq,
        commit_time,
        false,
        None,
        true,
    )?;
    conn.execute(
        "UPDATE sessions SET render_state = 'ready' WHERE session_id = ?1",
        params![session_id],
    )
    .map_err(StoreError::from)?;
    Ok(true)
}

impl CatalogWriteStore {
    /// `storage.render.host_commit.v2`
    pub fn commit_host_render_objects(
        &self,
        session_id: &str,
        generation_id: &str,
        parser_revision: &str,
        ordering_revision: &str,
        objects: &[Map<String, Value>],
        promote: bool,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let deleted: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM session_tombstones WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if deleted.is_some() {
                return Ok(json!({"session_deleted": true}));
            }

            let session: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider, current_render_generation FROM sessions WHERE session_id = ?1",
                    params![session_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((session_provider, session_current_gen)) = session else {
                return Ok(json!({"not_found": true}));
            };

            let generation: Option<(String, String, String, String)> = conn
                .query_row(
                    "SELECT session_id, parser_revision, ordering_revision, state \
                     FROM render_generations WHERE generation_id = ?1",
                    params![generation_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((ref g_sid, ref g_pr, ref g_or, ref g_st)) = generation {
                if g_sid != session_id
                    || g_pr != parser_revision
                    || g_or != ordering_revision
                    || g_st == "failed"
                {
                    return Ok(json!({
                        "conflict": true,
                        "reason": "generation belongs to another session or revision",
                    }));
                }
            } else {
                let other: Option<String> = conn
                    .query_row(
                        "SELECT generation_id FROM render_generations \
                         WHERE session_id = ?1 AND parser_revision = ?2 AND ordering_revision = ?3 \
                         LIMIT 1",
                        params![session_id, parser_revision, ordering_revision],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if other.is_some() {
                    return Ok(json!({
                        "conflict": true,
                        "reason": "another generation holds this session and revision",
                    }));
                }
            }

            let env_ids: Vec<String> = objects
                .iter()
                .filter_map(|o| {
                    o.get("source_envelope_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();

            let mut live_envs: HashSet<String> = HashSet::new();
            let mut held_by_env: HashMap<String, String> = HashMap::new();
            if !env_ids.is_empty() {
                let ph: String = (0..env_ids.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                {
                    let mut p: Vec<rusqlite::types::Value> =
                        vec![rusqlite::types::Value::Text(session_id.to_string())];
                    p.extend(env_ids.iter().cloned().map(rusqlite::types::Value::Text));
                    let sql = format!(
                        "SELECT envelope_id FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL AND envelope_id IN ({ph})"
                    );
                    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(params_from_iter(p.iter()), |r| r.get::<_, String>(0))
                        .map_err(StoreError::from)?;
                    for r in rows {
                        live_envs.insert(r.map_err(StoreError::from)?);
                    }
                }
                {
                    let mut p: Vec<rusqlite::types::Value> =
                        vec![rusqlite::types::Value::Text(generation_id.to_string())];
                    p.extend(env_ids.iter().cloned().map(rusqlite::types::Value::Text));
                    let sql = format!(
                        "SELECT source_envelope_id, object_id FROM render_objects \
                         WHERE generation_id = ?1 AND retired_at IS NULL AND source_envelope_id IN ({ph})"
                    );
                    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(params_from_iter(p.iter()), |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(StoreError::from)?;
                    for r in rows {
                        let (eid, oid) = r.map_err(StoreError::from)?;
                        held_by_env.insert(eid, oid);
                    }
                }
            }

            // Pre-validate every object before writing any.
            let mut plan: Vec<(&Map<String, Value>, Option<String>)> = Vec::new();
            for item in objects {
                let eid = item
                    .get("source_envelope_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !live_envs.contains(eid) {
                    continue;
                }
                let oid = item.get("object_id").and_then(Value::as_str).unwrap_or("");
                let prev_oid = held_by_env.get(eid).cloned();
                if prev_oid.as_deref() == Some(oid) {
                    continue;
                }
                let exists_elsewhere: Option<String> = conn
                    .query_row(
                        "SELECT object_id FROM render_objects WHERE object_id = ?1 LIMIT 1",
                        params![oid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if exists_elsewhere.is_some() {
                    return Ok(json!({
                        "conflict": true,
                        "reason": "render object already belongs to another envelope",
                    }));
                }
                plan.push((item, prev_oid));
            }

            let commit_time = Utc::now();
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;

            if generation.is_none() {
                let zero_hash = "0".repeat(64);
                conn.execute(
                    "INSERT INTO render_generations ( \
                        generation_id, session_id, parser_revision, ordering_revision, \
                        state, source_chain_hash, object_count, event_count, \
                        commit_seq, created_at, updated_at \
                     ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5, 0, 0, ?6, ?7, ?7)",
                    params![
                        generation_id,
                        session_id,
                        parser_revision,
                        ordering_revision,
                        zero_hash,
                        commit_seq,
                        commit_ts,
                    ],
                )
                .map_err(StoreError::from)?;
            }

            for (item, prev_oid) in &plan {
                let object_id = item["object_id"].as_str().unwrap_or("");
                let object_hash = item["object_hash"].as_str().unwrap_or("");
                let payload_hash = item["payload_hash"].as_str().unwrap_or("");
                let object_path = item["object_path"].as_str().unwrap_or("");
                let uncompressed_size = item["uncompressed_size"].as_i64().unwrap_or(0);
                let compressed_size = item["compressed_size"].as_i64().unwrap_or(0);
                let event_count = item["event_count"].as_i64().unwrap_or(0);
                let user_messages = item["user_messages"].as_i64().unwrap_or(0);
                let assistant_messages = item["assistant_messages"].as_i64().unwrap_or(0);
                let tool_calls = item["tool_calls"].as_i64().unwrap_or(0);
                let abandoned_events = item.get("abandoned_events").and_then(Value::as_i64);
                let first_preview = item.get("first_user_message_preview").and_then(Value::as_str);
                let first_title_src = item
                    .get("first_user_message_title_source")
                    .and_then(Value::as_str);
                let last_preview = item.get("last_visible_text_preview").and_then(Value::as_str);
                let user_turns = item.get("user_turns").and_then(Value::as_str);
                let turn_tail = item.get("turn_tail").and_then(Value::as_str);
                let sem_ver = item
                    .get("semantic_projection_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let render_source = item.get("render_source").and_then(Value::as_str);
                let obj_parser_rev = item
                    .get("object_parser_revision")
                    .and_then(Value::as_str)
                    .unwrap_or(parser_revision);
                let first_ok = item.get("first_order_key").and_then(Value::as_str);
                let last_ok = item.get("last_order_key").and_then(Value::as_str);
                let fc = first_ok.and_then(parse_render_order_key);
                let lc = last_ok.and_then(parse_render_order_key);
                let source_envelope_id = item
                    .get("source_envelope_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");

                if let Some(ref old_oid) = prev_oid {
                    conn.execute(
                        "UPDATE render_objects SET \
                            object_id = ?1, object_hash = ?2, payload_hash = ?3, object_path = ?4, \
                            uncompressed_size = ?5, compressed_size = ?6, event_count = ?7, \
                            user_messages = ?8, assistant_messages = ?9, tool_calls = ?10, \
                            abandoned_events = ?11, first_user_message_preview = ?12, \
                            first_user_message_title_source = ?13, last_visible_text_preview = ?14, \
                            user_turns = ?15, turn_tail = ?16, semantic_projection_version = ?17, \
                            render_source = ?18, object_parser_revision = ?19, \
                            first_order_key = ?20, last_order_key = ?21, \
                            first_order_time_us = ?22, first_machine_id = ?23, first_provider = ?24, \
                            first_opaque_source_id = ?25, first_source_epoch = ?26, \
                            first_source_position = ?27, first_event_subordinal = ?28, \
                            last_order_time_us = ?29, last_machine_id = ?30, last_provider = ?31, \
                            last_opaque_source_id = ?32, last_source_epoch = ?33, \
                            last_source_position = ?34, last_event_subordinal = ?35, \
                            commit_seq = ?36 \
                         WHERE object_id = ?37",
                        params![
                            object_id,
                            object_hash,
                            payload_hash,
                            object_path,
                            uncompressed_size,
                            compressed_size,
                            event_count,
                            user_messages,
                            assistant_messages,
                            tool_calls,
                            abandoned_events,
                            first_preview,
                            first_title_src,
                            last_preview,
                            user_turns,
                            turn_tail,
                            sem_ver,
                            render_source,
                            obj_parser_rev,
                            first_ok,
                            last_ok,
                            fc.as_ref().map(|c| c.order_time_us),
                            fc.as_ref().map(|c| c.machine_id.as_str()),
                            fc.as_ref().map(|c| c.provider.as_str()),
                            fc.as_ref().map(|c| c.opaque_source_id.as_str()),
                            fc.as_ref().map(|c| c.source_epoch.as_str()),
                            fc.as_ref().map(|c| c.source_position),
                            fc.as_ref().map(|c| c.event_subordinal),
                            lc.as_ref().map(|c| c.order_time_us),
                            lc.as_ref().map(|c| c.machine_id.as_str()),
                            lc.as_ref().map(|c| c.provider.as_str()),
                            lc.as_ref().map(|c| c.opaque_source_id.as_str()),
                            lc.as_ref().map(|c| c.source_epoch.as_str()),
                            lc.as_ref().map(|c| c.source_position),
                            lc.as_ref().map(|c| c.event_subordinal),
                            commit_seq,
                            old_oid,
                        ],
                    )
                    .map_err(StoreError::from)?;
                } else {
                    conn.execute(
                        "INSERT INTO render_objects ( \
                            object_id, object_hash, payload_hash, object_path, \
                            uncompressed_size, compressed_size, event_count, \
                            user_messages, assistant_messages, tool_calls, \
                            abandoned_events, first_user_message_preview, \
                            first_user_message_title_source, last_visible_text_preview, \
                            user_turns, turn_tail, semantic_projection_version, \
                            render_source, object_parser_revision, \
                            first_order_key, last_order_key, \
                            first_order_time_us, first_machine_id, first_provider, \
                            first_opaque_source_id, first_source_epoch, \
                            first_source_position, first_event_subordinal, \
                            last_order_time_us, last_machine_id, last_provider, \
                            last_opaque_source_id, last_source_epoch, \
                            last_source_position, last_event_subordinal, \
                            commit_seq, generation_id, session_id, source_envelope_id, created_at \
                         ) VALUES ( \
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, \
                            ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, \
                            ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40 \
                         )",
                        params![
                            object_id,
                            object_hash,
                            payload_hash,
                            object_path,
                            uncompressed_size,
                            compressed_size,
                            event_count,
                            user_messages,
                            assistant_messages,
                            tool_calls,
                            abandoned_events,
                            first_preview,
                            first_title_src,
                            last_preview,
                            user_turns,
                            turn_tail,
                            sem_ver,
                            render_source,
                            obj_parser_rev,
                            first_ok,
                            last_ok,
                            fc.as_ref().map(|c| c.order_time_us),
                            fc.as_ref().map(|c| c.machine_id.as_str()),
                            fc.as_ref().map(|c| c.provider.as_str()),
                            fc.as_ref().map(|c| c.opaque_source_id.as_str()),
                            fc.as_ref().map(|c| c.source_epoch.as_str()),
                            fc.as_ref().map(|c| c.source_position),
                            fc.as_ref().map(|c| c.event_subordinal),
                            lc.as_ref().map(|c| c.order_time_us),
                            lc.as_ref().map(|c| c.machine_id.as_str()),
                            lc.as_ref().map(|c| c.provider.as_str()),
                            lc.as_ref().map(|c| c.opaque_source_id.as_str()),
                            lc.as_ref().map(|c| c.source_epoch.as_str()),
                            lc.as_ref().map(|c| c.source_position),
                            lc.as_ref().map(|c| c.event_subordinal),
                            commit_seq,
                            generation_id,
                            session_id,
                            source_envelope_id,
                            commit_ts,
                        ],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            let written = plan.len();
            let was_current = session_current_gen.as_deref() == Some(generation_id);
            let mut current = was_current;
            if was_current && written > 0 {
                recompute_render_generation_projection(
                    conn,
                    session_id,
                    generation_id,
                    commit_seq,
                    commit_time,
                    false,
                    None,
                    true,
                )?;
            } else if promote && !was_current {
                current = promote_generation_if_covering(
                    conn,
                    session_id,
                    generation_id,
                    commit_seq,
                    commit_time,
                )?;
            }
            if written > 0 {
                let written_envs: Vec<String> = plan
                    .iter()
                    .filter_map(|(item, _)| {
                        item.get("source_envelope_id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect();
                let ph: String = (0..written_envs.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE raw_objects SET render_state = 'ready' WHERE envelope_id IN ({ph})"
                );
                conn.execute(&sql, params_from_iter(written_envs.iter()))
                    .map_err(StoreError::from)?;
            }
            if current && (written > 0 || !was_current) {
                for projector in storage_projectors_for_provider(session_provider.as_deref()) {
                    advance_projector_desired_revision(
                        conn,
                        projector,
                        session_id,
                        commit_seq,
                        commit_time,
                    )?;
                }
            }
            Ok(json!({
                "written": written,
                "current": current,
                "promoted": current && !was_current,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `storage.session.render_generation.restore.v2`
    pub fn restore_storage_render_generation(
        &self,
        session_id: &str,
        generation_id: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let session: Option<(Option<String>, Option<String>, i64)> = conn
                .query_row(
                    "SELECT current_render_generation, render_state, commit_seq \
                     FROM sessions WHERE session_id = ?1",
                    params![session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((cur_gen, render_state, sess_cseq)) = session else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({"session_missing": true, "commit_seq": cseq.to_string()}));
            };

            let tomb: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM session_tombstones WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if tomb.is_some() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "session_tombstoned",
                    "commit_seq": cseq.to_string(),
                }));
            }

            if cur_gen.as_deref() == Some(generation_id) && render_state.as_deref() == Some("ready")
            {
                return Ok(json!({
                    "changed": false,
                    "already_current": true,
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "commit_seq": sess_cseq.to_string(),
                }));
            }

            let target: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT state, object_count, event_count FROM render_generations \
                     WHERE generation_id = ?1 AND session_id = ?2",
                    params![generation_id, session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((target_state, target_obj_count, target_event_count)) = target else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({"generation_missing": true, "commit_seq": cseq.to_string()}));
            };
            if target_state != "superseded" {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "target_generation_not_superseded",
                    "commit_seq": cseq.to_string(),
                }));
            }
            let Some(ref current_generation) = cur_gen else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "current_generation_missing",
                    "commit_seq": cseq.to_string(),
                }));
            };

            let mut cur_rows_count = 0usize;
            let mut cur_still_durable = false;
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT ro.retired_at, r.envelope_id, r.retired_at \
                         FROM render_objects ro \
                         LEFT JOIN raw_objects r ON r.envelope_id = ro.source_envelope_id \
                         WHERE ro.session_id = ?1 AND ro.generation_id = ?2",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, current_generation], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (ro_ret, env_id, raw_ret) = r.map_err(StoreError::from)?;
                    cur_rows_count += 1;
                    if ro_ret.is_none() || env_id.is_none() || raw_ret.is_none() {
                        cur_still_durable = true;
                    }
                }
            }
            if cur_rows_count == 0 || cur_still_durable {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "current_generation_still_durable",
                    "commit_seq": cseq.to_string(),
                }));
            }

            let mut target_envelopes: Vec<String> = Vec::new();
            let mut target_events_sum: i64 = 0;
            let mut target_not_durable = false;
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT ro.event_count, ro.retired_at, r.envelope_id, r.session_id, r.retired_at \
                         FROM render_objects ro \
                         LEFT JOIN raw_objects r ON r.envelope_id = ro.source_envelope_id \
                         WHERE ro.session_id = ?1 AND ro.generation_id = ?2 \
                         ORDER BY ro.object_id ASC",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, generation_id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (ev_cnt, ro_ret, env_id, raw_sid, raw_ret) = r.map_err(StoreError::from)?;
                    if ro_ret.is_some()
                        || env_id.is_none()
                        || raw_ret.is_some()
                        || raw_sid.as_deref() != Some(session_id)
                    {
                        target_not_durable = true;
                    }
                    if let Some(eid) = env_id {
                        target_envelopes.push(eid);
                    }
                    target_events_sum += ev_cnt;
                }
            }
            if target_envelopes.is_empty() && !target_not_durable {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "target_generation_empty",
                    "commit_seq": cseq.to_string(),
                }));
            }
            if target_not_durable {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "target_generation_not_durable",
                    "commit_seq": cseq.to_string(),
                }));
            }
            if target_envelopes.len() as i64 != target_obj_count
                || target_events_sum != target_event_count
            {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "proof_conflict": "target_generation_projection_mismatch",
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let obs_ts = format_sqlite_naive_utc(observed_at);
            conn.execute(
                "UPDATE render_generations \
                 SET state = 'superseded', superseded_at = ?1, commit_seq = ?2, updated_at = ?1 \
                 WHERE session_id = ?3 AND generation_id != ?4 AND state = 'current'",
                params![obs_ts, commit_seq, session_id, generation_id],
            )
            .map_err(StoreError::from)?;

            recompute_render_generation_projection(
                conn,
                session_id,
                generation_id,
                commit_seq,
                observed_at,
                false,
                None,
                true,
            )?;

            conn.execute(
                "UPDATE sessions SET render_state = 'ready', commit_seq = ?1, updated_at = ?2 \
                 WHERE session_id = ?3",
                params![commit_seq, obs_ts, session_id],
            )
            .map_err(StoreError::from)?;

            for projector_name in KNOWN_PROJECTORS {
                conn.execute(
                    "INSERT INTO projector_state ( \
                        projector, session_id, desired_revision, desired_at, completed_revision, \
                        claimed_revision, claim_token, worker_id, claim_expires_at, \
                        status, failure_count, last_error_code, last_error_message, retry_at, \
                        commit_seq, created_at, updated_at \
                     ) VALUES (?1, ?2, ?3, ?4, 0, NULL, NULL, NULL, NULL, 'idle', 0, NULL, NULL, NULL, ?3, ?4, ?4) \
                     ON CONFLICT(projector, session_id) DO UPDATE SET \
                        desired_revision = excluded.desired_revision, \
                        desired_at = excluded.desired_at, \
                        claimed_revision = NULL, claim_token = NULL, worker_id = NULL, \
                        claim_expires_at = NULL, status = 'idle', failure_count = 0, \
                        last_error_code = NULL, last_error_message = NULL, retry_at = NULL, \
                        commit_seq = excluded.commit_seq, updated_at = excluded.updated_at",
                    params![projector_name, session_id, commit_seq, obs_ts],
                )
                .map_err(StoreError::from)?;
            }

            Ok(json!({
                "changed": true,
                "session_id": session_id,
                "generation_id": generation_id,
                "object_count": target_envelopes.len(),
                "event_count": target_events_sum,
                "source_envelope_ids": target_envelopes,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `storage.session.semantic_projection.repair.v2`
    ///
    /// `complete` answers for the objects the caller's snapshot holds
    /// (`commit_seq <= snapshot_revision`). An object committed after it
    /// raised the projector's desired revision, so the next claim settles it;
    /// it is not a reason to fail this one.
    pub fn repair_storage_semantic_projection(
        &self,
        session_id: &str,
        owner_id: &str,
        generation_id: &str,
        snapshot_revision: i64,
        objects: &[Map<String, Value>],
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let unique_oids: HashSet<&str> = objects
            .iter()
            .filter_map(|o| o.get("object_id").and_then(Value::as_str))
            .collect();
        if objects.len() > 1_000 || unique_oids.len() != objects.len() {
            return Ok(json!({"invalid_request": true}));
        }

        self.with_write_tx(|conn| {
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some(del_rev) = deleted {
                return Ok(json!({
                    "session_deleted": true,
                    "deletion_revision": del_rev.to_string(),
                }));
            }

            let sess_sem_ver: Option<i64> = conn
                .query_row(
                    "SELECT COALESCE(semantic_projection_version, 0) FROM sessions \
                     WHERE session_id = ?1 AND owner_id = ?2",
                    params![session_id, owner_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let gen_exists: Option<String> = conn
                .query_row(
                    "SELECT generation_id FROM render_generations \
                     WHERE generation_id = ?1 AND session_id = ?2 AND state = 'current'",
                    params![generation_id, session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some(session_sem_ver) = sess_sem_ver.filter(|_| gen_exists.is_some()) else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({"not_found": true, "commit_seq": cseq.to_string()}));
            };

            struct ExistingObj {
                object_id: String,
                commit_seq: i64,
                event_count: i64,
                user_messages: i64,
                assistant_messages: i64,
                tool_calls: i64,
                abandoned_events: Option<i64>,
                first_user_message_preview: Option<String>,
                first_user_message_title_source: Option<String>,
                last_visible_text_preview: Option<String>,
                user_turns: Option<String>,
                semantic_projection_version: i64,
            }

            let mut rows: Vec<ExistingObj> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT object_id, event_count, user_messages, assistant_messages, \
                                tool_calls, abandoned_events, first_user_message_preview, \
                                first_user_message_title_source, last_visible_text_preview, \
                                user_turns, COALESCE(semantic_projection_version, 0), commit_seq \
                         FROM render_objects \
                         WHERE session_id = ?1 AND generation_id = ?2 AND retired_at IS NULL",
                    )
                    .map_err(StoreError::from)?;
                let mapped = stmt
                    .query_map(params![session_id, generation_id], |r| {
                        Ok(ExistingObj {
                            object_id: r.get(0)?,
                            event_count: r.get(1)?,
                            user_messages: r.get(2)?,
                            assistant_messages: r.get(3)?,
                            tool_calls: r.get(4)?,
                            abandoned_events: r.get(5)?,
                            first_user_message_preview: r.get(6)?,
                            first_user_message_title_source: r.get(7)?,
                            last_visible_text_preview: r.get(8)?,
                            user_turns: r.get(9)?,
                            semantic_projection_version: r.get(10)?,
                            commit_seq: r.get(11)?,
                        })
                    })
                    .map_err(StoreError::from)?;
                for r in mapped {
                    rows.push(r.map_err(StoreError::from)?);
                }
            }
            let by_id: HashMap<&str, &ExistingObj> = rows
                .iter()
                .map(|r| (r.object_id.as_str(), r))
                .collect();

            struct ObjUpdate {
                object_id: String,
                abandoned_events: i64,
                abandoned_changed: bool,
                full: Option<FullSemanticUpdate>,
            }
            struct FullSemanticUpdate {
                user_messages: i64,
                assistant_messages: i64,
                tool_calls: i64,
                first_preview: Option<String>,
                first_title_src: Option<String>,
                last_preview: Option<String>,
                user_turns: Option<String>,
                semantic_projection_version: i64,
            }

            let has_semantic_corrections = objects.iter().any(|o| o.contains_key("user_messages"));
            let mut updates: Vec<ObjUpdate> = Vec::new();
            let mut updates_meta: HashMap<String, (i64, bool)> = HashMap::new();

            for item in objects {
                let oid = item.get("object_id").and_then(Value::as_str).unwrap_or("");
                let Some(&row) = by_id.get(oid) else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({"conflict": true, "commit_seq": cseq.to_string()}));
                };
                let ev_cnt = item
                    .get("event_count")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64);
                if ev_cnt != Some(row.event_count) {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({"conflict": true, "commit_seq": cseq.to_string()}));
                }
                let ab = item["abandoned_events"].as_i64().unwrap_or(0);
                let ab_changed = row.abandoned_events != Some(ab);
                if item.contains_key("user_messages") {
                    let um = item["user_messages"].as_i64().unwrap_or(0);
                    let am = item["assistant_messages"].as_i64().unwrap_or(0);
                    let tc = item["tool_calls"].as_i64().unwrap_or(0);
                    let fp = item
                        .get("first_user_message_preview")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let fts = item
                        .get("first_user_message_title_source")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let lp = item
                        .get("last_visible_text_preview")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let ut = item
                        .get("user_turns")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let req_ver = item
                        .get("semantic_projection_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(1);
                    let eff_ver = req_ver.max(row.semantic_projection_version);
                    let diff = ab_changed
                        || um != row.user_messages
                        || am != row.assistant_messages
                        || tc != row.tool_calls
                        || fp != row.first_user_message_preview
                        || fts != row.first_user_message_title_source
                        || lp != row.last_visible_text_preview
                        || ut != row.user_turns
                        || eff_ver != row.semantic_projection_version;
                    if diff {
                        updates_meta.insert(oid.to_string(), (eff_ver, true));
                        updates.push(ObjUpdate {
                            object_id: oid.to_string(),
                            abandoned_events: ab,
                            abandoned_changed: ab_changed,
                            full: Some(FullSemanticUpdate {
                                user_messages: um,
                                assistant_messages: am,
                                tool_calls: tc,
                                first_preview: fp,
                                first_title_src: fts,
                                last_preview: lp,
                                user_turns: ut,
                                semantic_projection_version: eff_ver,
                            }),
                        });
                    }
                } else if ab_changed {
                    updates_meta.insert(oid.to_string(), (row.semantic_projection_version, true));
                    updates.push(ObjUpdate {
                        object_id: oid.to_string(),
                        abandoned_events: ab,
                        abandoned_changed: true,
                        full: None,
                    });
                }
            }

            let settled_after = |row: &ExistingObj| {
                updates_meta
                    .get(&row.object_id)
                    .copied()
                    .unwrap_or((row.semantic_projection_version, row.abandoned_events.is_some()))
            };
            let complete_after = rows
                .iter()
                .filter(|row| row.commit_seq <= snapshot_revision)
                .all(|row| {
                    let (ver, has_ab) = settled_after(row);
                    ver >= 1 && has_ab
                });
            // The session's version is its least settled object's, the same
            // rule every other recompute applies, so a session whose objects
            // are all current reads as current and its projector claim ends
            // without listing them again.
            let version_after = rows.iter().map(|row| settled_after(row).0).min();
            let rows_changed = updates.iter().any(|u| u.abandoned_changed);

            let mut commit_seq = Self::current_commit_seq(conn)?;
            if !updates.is_empty() {
                commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                for upd in &updates {
                    if let Some(ref f) = upd.full {
                        conn.execute(
                            "UPDATE render_objects SET \
                                abandoned_events = ?1, user_messages = ?2, assistant_messages = ?3, \
                                tool_calls = ?4, first_user_message_preview = ?5, \
                                first_user_message_title_source = ?6, last_visible_text_preview = ?7, \
                                user_turns = ?8, semantic_projection_version = ?9 \
                             WHERE object_id = ?10",
                            params![
                                upd.abandoned_events,
                                f.user_messages,
                                f.assistant_messages,
                                f.tool_calls,
                                f.first_preview,
                                f.first_title_src,
                                f.last_preview,
                                f.user_turns,
                                f.semantic_projection_version,
                                upd.object_id,
                            ],
                        )
                        .map_err(StoreError::from)?;
                    } else {
                        conn.execute(
                            "UPDATE render_objects SET abandoned_events = ?1 WHERE object_id = ?2",
                            params![upd.abandoned_events, upd.object_id],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }

            let needs_recompute = complete_after
                && ((has_semantic_corrections && (!updates.is_empty() || session_sem_ver < 1))
                    || version_after.is_some_and(|version| session_sem_ver < version));
            let commit_ts = format_sqlite_naive_utc(observed_at);
            if needs_recompute {
                recompute_render_generation_projection(
                    conn,
                    session_id,
                    generation_id,
                    commit_seq,
                    observed_at,
                    session_sem_ver < 1,
                    None,
                    rows_changed,
                )?;
            } else if !updates.is_empty() && has_semantic_corrections {
                conn.execute(
                    "UPDATE sessions SET semantic_projection_version = 0, commit_seq = ?1, updated_at = ?2 \
                     WHERE session_id = ?3",
                    params![commit_seq, commit_ts, session_id],
                )
                .map_err(StoreError::from)?;
            }
            if rows_changed && !needs_recompute {
                advance_transcript_revision(conn, &[session_id.to_string()], commit_seq)?;
            }

            let mut reopened_projectors: usize = 0;
            if complete_after && has_semantic_corrections {
                reopened_projectors = conn
                    .execute(
                        "UPDATE projector_state SET \
                            desired_revision = MAX(desired_revision, ?1), \
                            desired_at = ?2, status = 'idle', failure_count = 0, \
                            last_error_code = NULL, last_error_message = NULL, retry_at = NULL, \
                            commit_seq = ?1, updated_at = ?2 \
                         WHERE session_id = ?3 AND status IN ('failed', 'quarantined')",
                        params![commit_seq, commit_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
            }

            let session_sql = format!(
                "SELECT {STORAGE_SESSION_SELECT_COLS} FROM sessions WHERE session_id = ?1"
            );
            let session_dto = conn
                .query_row(&session_sql, params![session_id], storage_session_dto)
                .map_err(StoreError::from)?;

            Ok(json!({
                "changed": !updates.is_empty() || needs_recompute,
                "complete": complete_after,
                "updated_object_count": updates.len(),
                "rows_changed": rows_changed,
                "reopened_projectors": reopened_projectors,
                "session": Value::Object(session_dto),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
