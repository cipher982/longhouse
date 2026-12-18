//! Lineage, alias, epoch admission, and Cursor-twin helpers for `storage.raw_object.commit.v2`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use longhouse_catalog_core::envelope::{
    cursor_store_session_id, delegation_parent_id, normalized_parent_source_id,
    opaque_source_ids_for_path, posix_normpath, spawn_child_payloads,
};
use longhouse_catalog_core::render_projection::KNOWN_PROJECTORS;
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use longhouse_catalog_core::visibility::{evaluate_origin_visibility, SessionVisibilityFacts};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::store::StoreError;
use crate::writer_runtime::CatalogWriteStore;

pub(crate) fn source_epoch_conflict(
    conn: &Connection,
    details: Option<Value>,
) -> Result<Value, StoreError> {
    let cseq = CatalogWriteStore::current_commit_seq(conn)?;
    let mut out = json!({
        "source_epoch_conflict": true,
        "commit_seq": cseq.to_string(),
    });
    if let Some(d) = details {
        out["conflict_details"] = d;
    }
    Ok(out)
}

pub(crate) fn raw_object_receipt_from_conn(
    conn: &Connection,
    envelope_id: &str,
) -> Result<Value, StoreError> {
    let row = conn
        .query_row(
            "SELECT envelope_id, object_hash, commit_seq, render_state, media_state, \
                    missing_media_hashes_json \
             FROM raw_objects WHERE envelope_id = ?1",
            params![envelope_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .map_err(StoreError::from)?;
    let missing: Vec<String> = row
        .5
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(json!({
        "v": 2,
        "envelope_id": row.0,
        "object_hash": row.1,
        "commit_seq": row.2.to_string(),
        "raw_state": "durable",
        "render_state": row.3,
        "media_state": row.4,
        "missing_media_hashes": missing,
    }))
}

pub(crate) fn resolve_session_owner_id(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<String>, StoreError> {
    for sql in [
        "SELECT owner_id FROM sessions WHERE session_id = ?1 AND owner_id IS NOT NULL",
        "SELECT owner_id FROM live_sessions WHERE session_id = ?1 AND owner_id IS NOT NULL",
        "SELECT owner_id FROM live_session_launch_attempts WHERE session_id = ?1 AND owner_id IS NOT NULL ORDER BY created_at DESC LIMIT 1",
    ] {
        let found: Option<String> = conn
            .query_row(sql, params![session_id], |r| match r.get_ref(0)? {
                rusqlite::types::ValueRef::Integer(i) => Ok(i.to_string()),
                rusqlite::types::ValueRef::Text(t) => Ok(String::from_utf8_lossy(t).into_owned()),
                _ => Ok(String::new()),
            })
            .optional()
            .map_err(StoreError::from)?;
        if let Some(val) = found.filter(|s| !s.is_empty()) {
            return Ok(Some(val));
        }
    }
    Ok(None)
}

/// Whether an unrevoked machine credential of this owner is marked automation.
///
/// The credential's authority classifies a session, never its content: matching
/// each automation source by preamble text or folder name meant every new source
/// stayed visible in the timeline until someone wrote another matcher (an email
/// agent shipped by `ship --file` had 29 visible sessions in 3 days, 2026-10-07).
/// Called inside the storage commit's own write transaction, not from the
/// request's auth snapshot, so an envelope authenticated just before the mark
/// cannot slip past both the backfill and ingest.
pub(crate) fn machine_is_automation(
    conn: &Connection,
    owner_id: Option<&str>,
    machine_id: &str,
) -> Result<bool, StoreError> {
    let Some(oid) = owner_id.and_then(|s| s.parse::<i64>().ok()) else {
        return Ok(false);
    };
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM device_tokens \
             WHERE owner_id = ?1 AND device_id = ?2 AND revoked_at IS NULL \
               AND automation = 1 LIMIT 1",
            params![oid, machine_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(found.is_some())
}

fn without_retired_sessions(
    conn: &Connection,
    session_ids: HashSet<String>,
) -> Result<HashSet<String>, StoreError> {
    if session_ids.is_empty() {
        return Ok(session_ids);
    }
    let mut sorted: Vec<String> = session_ids.iter().cloned().collect();
    sorted.sort();
    let placeholders = vec!["?"; sorted.len()].join(",");
    let sql = format!(
        "SELECT session_id FROM sessions \
         WHERE session_id IN ({placeholders}) \
           AND (raw_state = 'retired' OR render_state = 'retired')"
    );
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let retired: HashSet<String> = stmt
        .query_map(params_from_iter(sorted.iter()), |r| r.get::<_, String>(0))
        .map_err(StoreError::from)?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(StoreError::from)?;
    Ok(session_ids.difference(&retired).cloned().collect())
}

pub(crate) fn resolve_session_id_by_source_id(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
    owner_id: Option<&str>,
    machine_id: &str,
) -> Result<Option<String>, StoreError> {
    let Some(oid) = owner_id else {
        return Ok(None);
    };
    if opaque_source_id.is_empty() {
        return Ok(None);
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT r.session_id \
             FROM raw_objects AS r INDEXED BY ix_raw_objects_machine_source \
             CROSS JOIN sessions AS s ON s.session_id = r.session_id \
             WHERE r.machine_id = ?1 AND r.provider = ?2 AND r.opaque_source_id = ?3 \
               AND s.owner_id = ?4 AND s.machine_id = ?1 AND s.provider = ?2 \
               AND s.raw_state != 'retired' AND s.render_state != 'retired'",
        )
        .map_err(StoreError::from)?;
    let rows: Vec<String> = stmt
        .query_map(params![machine_id, provider, opaque_source_id, oid], |r| {
            r.get(0)
        })
        .map_err(StoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)?;
    Ok(if rows.len() == 1 {
        rows.into_iter().next()
    } else {
        None
    })
}

pub(crate) fn resolve_session_id_by_provider_session_id(
    conn: &Connection,
    provider: &str,
    provider_session_id: &str,
    owner_id: Option<&str>,
    machine_id: &str,
) -> Result<Option<String>, StoreError> {
    let Some(oid) = owner_id else {
        return Ok(None);
    };
    if provider_session_id.is_empty() {
        return Ok(None);
    }
    let mut session_ids: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT t.session_id \
                 FROM live_session_thread_aliases a \
                 JOIN live_session_threads t ON t.id = a.thread_id \
                 WHERE a.provider = ?1 AND a.alias_kind = 'provider_session_id' \
                   AND a.alias_value = ?2 \
                   AND ( \
                       EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = t.session_id AND s.owner_id = ?3 AND s.machine_id = ?4) \
                       OR EXISTS (SELECT 1 FROM live_sessions l WHERE l.session_id = t.session_id AND l.owner_id = ?3 AND l.machine_id = ?4) \
                   )",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![provider, provider_session_id, oid, machine_id], |r| {
                r.get::<_, String>(0)
            })
            .map_err(StoreError::from)?;
        for r in rows {
            session_ids.insert(r.map_err(StoreError::from)?);
        }
    }
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT session_id FROM sessions \
                 WHERE provider_session_id = ?1 AND owner_id = ?2 AND machine_id = ?3 AND provider = ?4",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![provider_session_id, oid, machine_id, provider], |r| {
                r.get::<_, String>(0)
            })
            .map_err(StoreError::from)?;
        for r in rows {
            session_ids.insert(r.map_err(StoreError::from)?);
        }
    }
    if provider.trim().eq_ignore_ascii_case("opencode") {
        let needle = format!("\"parentSessionId\":\"{provider_session_id}\"");
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT f.session_id \
                 FROM session_provider_facts f \
                 JOIN sessions s ON s.session_id = f.session_id \
                 WHERE f.kind = 'delegation.spawn' \
                   AND INSTR(f.payload_json, ?1) > 0 \
                   AND s.owner_id = ?2 AND s.machine_id = ?3 AND s.provider = ?4",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![needle, oid, machine_id, provider], |r| {
                r.get::<_, String>(0)
            })
            .map_err(StoreError::from)?;
        for r in rows {
            session_ids.insert(r.map_err(StoreError::from)?);
        }
    }
    let live = without_retired_sessions(conn, session_ids)?;
    Ok(if live.len() == 1 {
        live.into_iter().next()
    } else {
        None
    })
}

pub(crate) fn resolve_session_id_by_source_path(
    conn: &Connection,
    provider: &str,
    source_path: &str,
    owner_id: Option<&str>,
    machine_id: &str,
) -> Result<Option<String>, StoreError> {
    let Some(oid) = owner_id else {
        return Ok(None);
    };
    if source_path.is_empty() || !source_path.starts_with('/') {
        return Ok(None);
    }
    let opaque_ids = opaque_source_ids_for_path(source_path);
    if opaque_ids.is_empty() {
        return Ok(None);
    }
    let norm = posix_normpath(source_path);
    let mut session_ids: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT t.session_id \
                 FROM live_session_thread_aliases a \
                 JOIN live_session_threads t ON t.id = a.thread_id \
                 WHERE a.provider = ?1 AND a.alias_kind = 'source_path' \
                   AND a.alias_value IN (?2, ?3) \
                   AND ( \
                       EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = t.session_id AND s.owner_id = ?4 AND s.machine_id = ?5) \
                       OR EXISTS (SELECT 1 FROM live_sessions l WHERE l.session_id = t.session_id AND l.owner_id = ?4 AND l.machine_id = ?5) \
                   )",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![provider, source_path, norm, oid, machine_id], |r| {
                r.get::<_, String>(0)
            })
            .map_err(StoreError::from)?;
        for r in rows {
            session_ids.insert(r.map_err(StoreError::from)?);
        }
    }
    for oid_str in &opaque_ids {
        if let Some(resolved) =
            resolve_session_id_by_source_id(conn, provider, oid_str, owner_id, machine_id)?
        {
            session_ids.insert(resolved);
        }
    }
    let live = without_retired_sessions(conn, session_ids)?;
    Ok(if live.len() == 1 {
        live.into_iter().next()
    } else {
        None
    })
}

pub(crate) fn upsert_provider_session_aliases(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    alias_values: &[String],
    alias_seen_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    if alias_values.is_empty() {
        return Ok(());
    }
    let primary_thread_id: Option<String> = conn
        .query_row(
            "SELECT primary_thread_id FROM live_session_catalog WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .flatten();
    let Some(tid) = primary_thread_id.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let seen_ts = format_sqlite_naive_utc(alias_seen_at);
    for alias_value in alias_values {
        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT id, thread_id FROM live_session_thread_aliases \
                 WHERE provider = ?1 AND alias_kind = 'provider_session_id' AND alias_value = ?2 \
                 ORDER BY id ASC LIMIT 1",
                params![provider, alias_value],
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
                    params![tid, provider, alias_value, seen_ts],
                )
                .map_err(StoreError::from)?;
            }
            Some((id, existing_tid)) if existing_tid == tid => {
                conn.execute(
                    "UPDATE live_session_thread_aliases \
                     SET last_seen_at = MAX(last_seen_at, ?1) WHERE id = ?2",
                    params![seen_ts, id],
                )
                .map_err(StoreError::from)?;
            }
            Some(_) => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_delegation_lineage(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    owner_id: Option<&str>,
    machine_id: &str,
    native_ids: &[String],
    raw_provider_facts: &[Value],
    session_facts: &Map<String, Value>,
    commit_seq: i64,
    commit_time: DateTime<Utc>,
) -> Result<(), StoreError> {
    let Some(oid) = owner_id else {
        return Ok(());
    };
    let commit_ts = format_sqlite_naive_utc(commit_time);
    let parent_native_id = delegation_parent_id(raw_provider_facts, session_facts);
    let parent_source_id = parent_native_id
        .as_deref()
        .and_then(normalized_parent_source_id);
    if let Some(ref pni) = parent_native_id {
        if !native_ids.iter().any(|n| n == pni) {
            let mut parent_sid = resolve_session_id_by_provider_session_id(
                conn,
                provider,
                pni,
                Some(oid),
                machine_id,
            )?;
            if parent_sid.is_none() {
                parent_sid =
                    resolve_session_id_by_source_path(conn, provider, pni, Some(oid), machine_id)?;
            }
            if let Some(psid) = parent_sid.filter(|s| s != session_id) {
                let current: Option<(Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT subagent_parent_provider_session_id, subagent_parent_source_id, \
                                subagent_parent_session_id \
                         FROM sessions WHERE session_id = ?1",
                        params![session_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let (cur_native, cur_src, cur_sess) = current.unwrap_or((None, None, None));
                let cur_native = cur_native.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let cur_src = cur_src.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let cur_sess = cur_sess.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let ok_native = cur_native.is_none() || cur_native.as_deref() == Some(pni.as_str());
                let ok_src = cur_src.is_none() || cur_src == parent_source_id;
                let ok_sess = cur_sess.is_none() || cur_sess.as_deref() == Some(psid.as_str());
                if ok_native && ok_src && ok_sess {
                    if let Some(ref psrc) = parent_source_id {
                        conn.execute(
                            "UPDATE sessions SET subagent_parent_provider_session_id = ?1, \
                             subagent_parent_source_id = ?2, subagent_parent_session_id = ?3, \
                             updated_at = ?4, commit_seq = ?5 WHERE session_id = ?6",
                            params![pni, psrc, psid, commit_ts, commit_seq, session_id],
                        )
                        .map_err(StoreError::from)?;
                    } else {
                        conn.execute(
                            "UPDATE sessions SET subagent_parent_provider_session_id = ?1, \
                             subagent_parent_session_id = ?2, updated_at = ?3, commit_seq = ?4 \
                             WHERE session_id = ?5",
                            params![pni, psid, commit_ts, commit_seq, session_id],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }
        }
    }

    for child in spawn_child_payloads(raw_provider_facts) {
        let child_native_id = child.provider_session_id.trim();
        if native_ids.iter().any(|n| n == child_native_id) {
            continue;
        }
        let mut child_sids: HashSet<String> = HashSet::new();
        if !child_native_id.is_empty() {
            if let Some(resolved) = resolve_session_id_by_provider_session_id(
                conn,
                provider,
                child_native_id,
                Some(oid),
                machine_id,
            )? {
                child_sids.insert(resolved);
            }
        }
        if child_sids.is_empty() && !native_ids.is_empty() {
            let ph = vec!["?"; native_ids.len()].join(",");
            let sql = format!(
                "SELECT session_id FROM sessions \
                 WHERE provider = ?1 AND owner_id = ?2 AND machine_id = ?3 \
                   AND is_subagent = 1 AND subagent_parent_provider_session_id IN ({ph}) \
                   AND raw_state != 'retired' AND render_state != 'retired'"
            );
            let mut p: Vec<rusqlite::types::Value> = vec![
                provider.to_string().into(),
                oid.to_string().into(),
                machine_id.to_string().into(),
            ];
            for nid in native_ids {
                p.push(nid.clone().into());
            }
            let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
            let rows: Vec<String> = stmt
                .query_map(params_from_iter(p.iter()), |r| r.get(0))
                .map_err(StoreError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;
            if rows.len() == 1 {
                child_sids.insert(rows.into_iter().next().unwrap());
            }
        }
        child_sids.remove(session_id);
        let parent_native_first = native_ids.first().map(String::as_str);
        for child_sid in child_sids {
            let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT subagent_parent_provider_session_id, subagent_parent_session_id, \
                            subagent_parent_tool_call_id \
                     FROM sessions WHERE session_id = ?1",
                    params![child_sid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((ex_native, ex_sess, ex_tool)) = row else {
                continue;
            };
            let ex_native = ex_native.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let ex_sess = ex_sess.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if ex_native.is_some() && ex_native.as_deref() != parent_native_first {
                continue;
            }
            if ex_sess.is_some() && ex_sess.as_deref() != Some(session_id) {
                continue;
            }
            let hidden = i64::from(
                evaluate_origin_visibility(&SessionVisibilityFacts {
                    is_subagent: true,
                    ..Default::default()
                })
                .system_hidden,
            );
            let new_tool = if ex_tool.is_none() {
                child.parent_tool_call_id.clone()
            } else {
                ex_tool
            };
            let new_native = parent_native_first.map(ToString::to_string).or(ex_native);
            conn.execute(
                "UPDATE sessions SET subagent_parent_session_id = ?1, is_subagent = 1, \
                 hidden_from_default_timeline = ?2, subagent_parent_provider_session_id = ?3, \
                 subagent_parent_tool_call_id = ?4, updated_at = ?5, commit_seq = ?6 \
                 WHERE session_id = ?7",
                params![
                    session_id,
                    hidden,
                    new_native,
                    new_tool,
                    commit_ts,
                    commit_seq,
                    child_sid
                ],
            )
            .map_err(StoreError::from)?;
            for tbl in ["live_session_catalog", "live_timeline_cards"] {
                conn.execute(
                    &format!(
                        "UPDATE {tbl} SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                         WHERE session_id = ?3"
                    ),
                    params![hidden, commit_ts, child_sid],
                )
                .map_err(StoreError::from)?;
            }
            conn.execute(
                "UPDATE live_session_threads SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                 WHERE session_id = ?3 AND is_primary = 1",
                params![hidden, commit_ts, child_sid],
            )
            .map_err(StoreError::from)?;
        }
    }
    Ok(())
}

/// Relink a hidden subagent orphan under its parent once the parent arrives.
///
/// A subagent is a turn artifact of its parent, not a session. A child that
/// ships before its parent lands hidden with the provider's parent id and no
/// resolved Longhouse id; the parent's own commit adopts it here, because the
/// engine cannot resolve provider identity to a Longhouse id (a shipped id may
/// come from a managed binding override). A replay re-sends whole sources, so
/// the same (parent, child, tool call) must yield one binding. A child whose
/// parent never arrives stays hidden: that is its correct resting state.
///
/// Only subagent or task children relink, never forks: a fork is its own
/// top-level row. The child keeps its own session row, events, source lines
/// and provider aliases; the only write is the parent pointer, so child
/// ownership is durable before anything about the child's visibility changes.
/// Matching is by the exact parent source id or provider session alias, never
/// by timing or text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_orphan_subagents_to_parent(
    conn: &Connection,
    provider: &str,
    session_key: &str,
    alias_values: &[String],
    parent_source_id: Option<&str>,
    owner_id: Option<&str>,
    machine_id: &str,
    commit_seq: i64,
    commit_time: DateTime<Utc>,
) -> Result<(), StoreError> {
    let Some(oid) = owner_id else {
        return Ok(());
    };
    let source_match = match parent_source_id {
        Some(psid) => {
            resolve_session_id_by_source_id(conn, provider, psid, Some(oid), machine_id)?.as_deref()
                == Some(session_key)
        }
        None => false,
    };
    if !source_match && alias_values.is_empty() {
        return Ok(());
    }
    let mut orphan_rows: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    if source_match {
        if let Some(psid) = parent_source_id {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id \
                     FROM sessions INDEXED BY ix_sessions_subagent_parent_source_id \
                     WHERE subagent_parent_source_id = ?1 AND subagent_parent_session_id IS NULL \
                       AND provider = ?2 AND owner_id = ?3 AND machine_id = ?4 AND session_id != ?5",
                )
                .map_err(StoreError::from)?;
            let rows = stmt
                .query_map(params![psid, provider, oid, machine_id, session_key], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(StoreError::from)?;
            for r in rows {
                orphan_rows.push(r.map_err(StoreError::from)?);
            }
        }
    }
    if !alias_values.is_empty() {
        let ph = vec!["?"; alias_values.len()].join(",");
        let sql = format!(
            "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id \
             FROM sessions INDEXED BY ix_sessions_subagent_parent_provider_session_id \
             WHERE subagent_parent_provider_session_id IN ({ph}) \
               AND subagent_parent_session_id IS NULL \
               AND provider = ? AND owner_id = ? AND machine_id = ? AND session_id != ?"
        );
        let mut p: Vec<rusqlite::types::Value> =
            alias_values.iter().map(|a| a.clone().into()).collect();
        p.push(provider.to_string().into());
        p.push(oid.to_string().into());
        p.push(machine_id.to_string().into());
        p.push(session_key.to_string().into());
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(p.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            orphan_rows.push(r.map_err(StoreError::from)?);
        }
    }
    if orphan_rows.is_empty() {
        return Ok(());
    }
    let commit_ts = format_sqlite_naive_utc(commit_time);
    for (child_sid, parent_pointer, child_source_id) in orphan_rows {
        let should_bind = if source_match && child_source_id.as_deref() == parent_source_id {
            true
        } else if let Some(ptr) = parent_pointer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            resolve_session_id_by_provider_session_id(conn, provider, ptr, Some(oid), machine_id)?
                .as_deref()
                == Some(session_key)
        } else {
            false
        };
        if !should_bind {
            continue;
        }
        conn.execute(
            "UPDATE sessions SET subagent_parent_session_id = ?1, commit_seq = ?2, updated_at = ?3 \
             WHERE session_id = ?4 AND subagent_parent_session_id IS NULL",
            params![session_key, commit_seq, commit_ts, child_sid],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

pub(crate) fn retire_cursor_transcript_twin(
    conn: &Connection,
    session_key: &str,
    provider_session_id: Option<&str>,
    observed_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let Some(conversation) = provider_session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let store_key = cursor_store_session_id(conversation);
    if session_key != conversation && session_key != store_key {
        return Ok(());
    }
    let mut rows: HashMap<String, (String, Option<String>, String)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT session_id, provider, owner_id, render_state \
                 FROM sessions WHERE session_id IN (?1, ?2)",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![conversation, store_key], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, prov, oid, rstate) = r.map_err(StoreError::from)?;
            rows.insert(sid, (prov, oid, rstate));
        }
    }
    let (Some(store), Some(transcript)) = (rows.get(&store_key), rows.get(conversation)) else {
        return Ok(());
    };
    if store.0 != "cursor" || transcript.0 != "cursor" || store.1 != transcript.1 {
        return Ok(());
    }
    if store.2 != "ready" || transcript.2 == "retired" {
        return Ok(());
    }
    let cseq = CatalogWriteStore::advance_commit_seq(conn, observed_at)?;
    let obs_ts = format_sqlite_naive_utc(observed_at);
    conn.execute(
        "UPDATE render_objects SET retired_at = ?1, retirement_revision = ?2 \
         WHERE session_id = ?3 AND retired_at IS NULL",
        params![obs_ts, cseq, conversation],
    )
    .map_err(StoreError::from)?;
    conn.execute(
        "UPDATE render_generations SET state = 'superseded', superseded_at = ?1, \
         commit_seq = ?2, updated_at = ?1 \
         WHERE session_id = ?3 AND state != 'superseded'",
        params![obs_ts, cseq, conversation],
    )
    .map_err(StoreError::from)?;
    conn.execute(
        "UPDATE sessions SET hidden_from_default_timeline = 1, render_state = 'retired', \
         current_render_generation = NULL, commit_seq = ?1, updated_at = ?2 \
         WHERE session_id = ?3",
        params![cseq, obs_ts, conversation],
    )
    .map_err(StoreError::from)?;
    for tbl in ["live_session_catalog", "live_timeline_cards"] {
        conn.execute(
            &format!(
                "UPDATE {tbl} SET hidden_from_default_timeline = 1, updated_at = ?1 \
                 WHERE session_id = ?2"
            ),
            params![obs_ts, conversation],
        )
        .map_err(StoreError::from)?;
    }
    for proj in KNOWN_PROJECTORS {
        conn.execute(
            "UPDATE projector_state SET desired_revision = ?1, desired_at = ?2, \
             claimed_revision = NULL, claim_token = NULL, worker_id = NULL, \
             claim_expires_at = NULL, status = 'idle', retry_at = NULL, \
             commit_seq = ?1, updated_at = ?2 \
             WHERE projector = ?3 AND session_id = ?4",
            params![cseq, obs_ts, proj, conversation],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

pub(crate) fn new_epoch_admission_conflict(
    conn: &Connection,
    tenant_id: &str,
    machine_id: &str,
    provider: &str,
    opaque_source_id: &str,
    predecessor_source_epoch: Option<&str>,
) -> Result<(Option<Value>, bool), StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT source_epoch FROM source_epochs \
             WHERE tenant_id = ?1 AND machine_id = ?2 AND provider = ?3 \
               AND opaque_source_id = ?4 AND state = 'open'",
        )
        .map_err(StoreError::from)?;
    let open_epochs: Vec<String> = stmt
        .query_map(
            params![tenant_id, machine_id, provider, opaque_source_id],
            |r| r.get(0),
        )
        .map_err(StoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)?;

    if let Some(pred_key) = predecessor_source_epoch {
        let pred: Option<(String, String, String, String, String)> = conn
            .query_row(
                "SELECT tenant_id, machine_id, provider, opaque_source_id, state \
                 FROM source_epochs WHERE source_epoch = ?1",
                params![pred_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        let valid_pred = match &pred {
            Some((t, m, p, osid, st)) => {
                t == tenant_id
                    && m == machine_id
                    && p == provider
                    && osid == opaque_source_id
                    && st == "open"
            }
            None => false,
        };
        if !valid_pred {
            let pred_state = pred.as_ref().map(|p| p.4.clone());
            let details = json!({
                "reason": "predecessor_not_open_for_this_identity",
                "predecessor_exists": pred.is_some(),
                "expected_predecessor": pred_key,
                "predecessor_state": pred_state,
                "open_source_epochs": open_epochs,
            });
            return Ok((Some(source_epoch_conflict(conn, Some(details))?), false));
        }
        if open_epochs.iter().any(|e| e != pred_key) {
            let details = json!({
                "reason": "open_epoch_is_not_the_named_predecessor",
                "expected_predecessor": pred_key,
                "open_source_epochs": open_epochs,
            });
            return Ok((Some(source_epoch_conflict(conn, Some(details))?), true));
        }
        return Ok((None, true));
    } else if !open_epochs.is_empty() {
        let details = json!({
            "reason": "another_epoch_is_already_open_for_this_source",
            "open_source_epochs": open_epochs,
        });
        return Ok((Some(source_epoch_conflict(conn, Some(details))?), false));
    }
    Ok((None, false))
}

pub(crate) fn caller_session_id(
    conn: &Connection,
    session_facts: &Map<String, Value>,
    session_key: &str,
    owner_id: Option<&str>,
) -> Result<Option<String>, StoreError> {
    let Some(oid) = owner_id else {
        return Ok(None);
    };
    let Some(raw) = session_facts
        .get("parent_longhouse_session_id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let Ok(parsed) = Uuid::parse_str(&raw) else {
        return Ok(None);
    };
    let caller = parsed.hyphenated().to_string();
    if caller == session_key {
        return Ok(None);
    }
    let found: Option<String> = conn
        .query_row(
            "SELECT session_id FROM sessions WHERE session_id = ?1 AND owner_id = ?2",
            params![caller, oid],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(found)
}

#[cfg(test)]
mod automation_tests {
    use super::machine_is_automation;
    use rusqlite::Connection;

    fn conn_with_tokens() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE device_tokens (owner_id INTEGER, device_id TEXT, revoked_at TEXT, automation INTEGER);
             INSERT INTO device_tokens VALUES (1, 'auto-box', NULL, 1);
             INSERT INTO device_tokens VALUES (1, 'plain-box', NULL, 0);
             INSERT INTO device_tokens VALUES (1, 'revoked-box', '2026-01-01', 1);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn automation_machine_is_scoped_to_owner_and_an_unrevoked_credential() {
        let conn = conn_with_tokens();
        assert!(machine_is_automation(&conn, Some("1"), "auto-box").unwrap());
        assert!(!machine_is_automation(&conn, Some("1"), "plain-box").unwrap());
        assert!(!machine_is_automation(&conn, Some("1"), "revoked-box").unwrap());
        assert!(!machine_is_automation(&conn, Some("2"), "auto-box").unwrap());
        assert!(!machine_is_automation(&conn, None, "auto-box").unwrap());
    }
}
