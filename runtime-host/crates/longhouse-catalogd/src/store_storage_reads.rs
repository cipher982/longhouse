//! SQLite read implementations for `storage.session.read.v2` and `storage.session.timeline.list.v2`.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::health::runtime_failure_facts;
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::store::{CatalogReadStore, StoreError};

const STORAGE_SESSION_COLS: &str = "\
    session_id, tenant_id, owner_id, provider, environment, machine_id, project, cwd, \
    git_repo, git_branch, started_at, last_activity_at, ended_at, user_messages, \
    assistant_messages, tool_calls, summary_title, anchor_title, anchor_title_source, \
    title_attempt_count, title_last_attempt_at, title_retry_at, title_last_error, \
    title_dependency_incident_id, first_user_message_preview, last_visible_text_preview, \
    transcript_revision, semantic_projection_version, current_render_generation, raw_state, \
    render_state, media_state, missing_media_hashes_json, notification_muted, origin_kind, \
    hidden_from_default_timeline, user_hidden_from_timeline, user_hidden_at, launch_actor, \
    launch_surface, is_subagent, subagent_parent_provider_session_id, \
    subagent_parent_session_id, subagent_parent_tool_call_id, subagent_run_id, \
    commit_seq, created_at, updated_at";

const LATEST_FACT_KINDS: &[&str] = &[
    "session.recap",
    "session.goal",
    "session.title",
    "step.usage",
    "session.cost",
    "session.permission_mode",
    "session.worktree",
    "delegation.waiting",
];

const HEADER_EXTRA_LATEST_KINDS: &[&str] = &[
    "turn.duration",
    "turn.end",
    "turn.pending_background",
];

const TURN_FACT_KINDS_SQL: &str = "\
    'turn.duration', 'turn.end', 'turn.pending_background', 'step.thinking', \
    'message.phase', 'tool.intent', 'step.api_error', 'context.compaction', \
    'delegation.task_notification', 'delegation.background'";

const DELEGATION_FACT_KINDS_SQL: &str = "\
    'delegation.metadata', 'delegation.spawn', 'delegation.activity'";

const KNOWN_HIDDEN_NON_TEST_SQL: &str = "(\
    COALESCE(is_subagent, 0) = 1 \
    OR LOWER(COALESCE(origin_kind, '')) IN ('hatch_automation', 'test_or_canary') \
    OR LOWER(COALESCE(launch_actor, '')) = 'automation' \
    OR LOWER(COALESCE(provider, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(project, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(project, '')) LIKE 'canary-%' \
    OR LOWER(COALESCE(project, '')) LIKE 'cnary-%' \
    OR LOWER(COALESCE(machine_id, '')) IN ('canary', 'cnary') \
    OR LOWER(COALESCE(machine_id, '')) LIKE '%-canary' \
    OR LOWER(COALESCE(machine_id, '')) LIKE '%-cnary' \
    OR LOWER(COALESCE(cwd, '')) LIKE '%/canaries/provider-live/%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '%longhouse-provider-live-proof%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '%/provider-factory/artifacts/%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/tmp/provider-factory-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/private/tmp/provider-factory-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/tmp/live-cell-run-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/private/tmp/live-cell-run-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/tmp/lhx-claude-coord-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/private/tmp/lhx-claude-coord-%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/tmp/%/evidence/raw/%' \
    OR LOWER(COALESCE(cwd, '')) LIKE '/private/tmp/%/evidence/raw/%' \
    OR LOWER(COALESCE(machine_id, '')) = 'provider-factory-resume' \
    OR EXISTS (\
        SELECT 1 FROM live_session_threads t \
        WHERE t.session_id = sessions.session_id AND t.is_primary = 1 AND t.branch_kind = 'subagent'\
    )\
)";

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

fn storage_session_dto(r: &Row<'_>) -> rusqlite::Result<Value> {
    let missing_raw: Option<String> = r.get("missing_media_hashes_json")?;
    let missing_hashes: Value = missing_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "session_id": r.get::<_, String>("session_id")?,
        "tenant_id": r.get::<_, String>("tenant_id")?,
        "owner_id": r.get::<_, Option<String>>("owner_id")?,
        "provider": r.get::<_, String>("provider")?,
        "environment": r.get::<_, String>("environment")?,
        "machine_id": r.get::<_, String>("machine_id")?,
        "project": r.get::<_, Option<String>>("project")?,
        "cwd": r.get::<_, Option<String>>("cwd")?,
        "git_repo": r.get::<_, Option<String>>("git_repo")?,
        "git_branch": r.get::<_, Option<String>>("git_branch")?,
        "started_at": enc_opt_ts(r.get::<_, Option<String>>("started_at")?),
        "last_activity_at": enc_opt_ts(r.get::<_, Option<String>>("last_activity_at")?),
        "ended_at": enc_opt_ts(r.get::<_, Option<String>>("ended_at")?),
        "user_messages": r.get::<_, i64>("user_messages")?,
        "assistant_messages": r.get::<_, i64>("assistant_messages")?,
        "tool_calls": r.get::<_, i64>("tool_calls")?,
        "summary_title": r.get::<_, Option<String>>("summary_title")?,
        "anchor_title": r.get::<_, Option<String>>("anchor_title")?,
        "anchor_title_source": r.get::<_, Option<String>>("anchor_title_source")?,
        "title_attempt_count": r.get::<_, Option<i64>>("title_attempt_count")?.unwrap_or(0),
        "title_last_attempt_at": enc_opt_ts(r.get::<_, Option<String>>("title_last_attempt_at")?),
        "title_retry_at": enc_opt_ts(r.get::<_, Option<String>>("title_retry_at")?),
        "title_last_error": r.get::<_, Option<String>>("title_last_error")?,
        "title_dependency_incident_id": r.get::<_, Option<String>>("title_dependency_incident_id")?,
        "first_user_message_preview": r.get::<_, Option<String>>("first_user_message_preview")?,
        "last_visible_text_preview": r.get::<_, Option<String>>("last_visible_text_preview")?,
        "transcript_revision": r.get::<_, i64>("transcript_revision")?.to_string(),
        "semantic_projection_version": r.get::<_, Option<i64>>("semantic_projection_version")?.unwrap_or(0),
        "current_render_generation": r.get::<_, Option<String>>("current_render_generation")?,
        "raw_state": r.get::<_, String>("raw_state")?,
        "render_state": r.get::<_, String>("render_state")?,
        "media_state": r.get::<_, String>("media_state")?,
        "missing_media_hashes": missing_hashes,
        "notification_muted": r.get::<_, Option<i64>>("notification_muted")?.unwrap_or(0) != 0,
        "origin_kind": r.get::<_, Option<String>>("origin_kind")?,
        "hidden_from_default_timeline": r.get::<_, Option<i64>>("hidden_from_default_timeline")?.unwrap_or(0) != 0,
        "user_hidden_from_timeline": r.get::<_, Option<i64>>("user_hidden_from_timeline")?.unwrap_or(0) != 0,
        "user_hidden_at": enc_opt_ts(r.get::<_, Option<String>>("user_hidden_at")?),
        "launch_actor": r.get::<_, Option<String>>("launch_actor")?,
        "launch_surface": r.get::<_, Option<String>>("launch_surface")?,
        "is_subagent": r.get::<_, Option<i64>>("is_subagent")?.unwrap_or(0) != 0,
        "subagent_parent_provider_session_id": r.get::<_, Option<String>>("subagent_parent_provider_session_id")?,
        "subagent_parent_session_id": r.get::<_, Option<String>>("subagent_parent_session_id")?,
        "subagent_parent_tool_call_id": r.get::<_, Option<String>>("subagent_parent_tool_call_id")?,
        "subagent_run_id": r.get::<_, Option<String>>("subagent_run_id")?,
        "commit_seq": r.get::<_, i64>("commit_seq")?.to_string(),
        "created_at": enc_opt_ts(r.get::<_, Option<String>>("created_at")?),
        "updated_at": enc_opt_ts(r.get::<_, Option<String>>("updated_at")?),
    }))
}

fn provider_fact_row_dto(r: &Row<'_>) -> rusqlite::Result<Value> {
    let at_raw: String = r.get("at")?;
    let at_enc = parse_sqlite_utc(&at_raw)
        .map(format_python_utc_iso)
        .unwrap_or(at_raw);
    let payload_raw: Option<String> = r.get("payload_json")?;
    let payload_val = payload_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| payload_raw.map(Value::String).unwrap_or(Value::Null));
    Ok(json!({
        "kind": r.get::<_, String>("kind")?,
        "at": at_enc,
        "source_epoch": r.get::<_, String>("source_epoch")?,
        "source_position": r.get::<_, i64>("source_position")?,
        "payload": payload_val,
        "commit_seq": r.get::<_, i64>("commit_seq")?.to_string(),
    }))
}

fn read_session_provider_facts_tx(
    conn: &Connection,
    session_id: &str,
    page_facts: bool,
) -> Result<Vec<Value>, StoreError> {
    let mut facts: Vec<Value> = Vec::new();
    let mut latest_stmt = conn
        .prepare(
            "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
             FROM session_provider_facts \
             WHERE session_id = ?1 AND kind = ?2 \
             ORDER BY at DESC, source_position DESC, id DESC LIMIT ?3",
        )
        .map_err(StoreError::from)?;

    for kind in LATEST_FACT_KINDS {
        let limit: i64 = if *kind == "step.usage" { 4 } else { 1 };
        let rows = latest_stmt
            .query_map(params![session_id, kind, limit], provider_fact_row_dto)
            .map_err(StoreError::from)?;
        if *kind == "step.usage" {
            let mut fallback: Option<Value> = None;
            let mut chosen: Option<Value> = None;
            for r in rows {
                let row = r.map_err(StoreError::from)?;
                let is_synthetic = row
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(Value::as_str)
                    .map(|m| m.trim().starts_with('<'))
                    .unwrap_or(false);
                if !is_synthetic {
                    chosen = Some(row);
                    break;
                }
                if fallback.is_none() {
                    fallback = Some(row);
                }
            }
            if let Some(row) = chosen.or(fallback) {
                facts.push(row);
            }
        } else {
            for r in rows {
                facts.push(r.map_err(StoreError::from)?);
            }
        }
    }
    if !page_facts {
        for kind in HEADER_EXTRA_LATEST_KINDS {
            let rows = latest_stmt
                .query_map(params![session_id, kind, 1i64], provider_fact_row_dto)
                .map_err(StoreError::from)?;
            for r in rows {
                facts.push(r.map_err(StoreError::from)?);
            }
        }
    }

    // delegation.scheduled (limit 256)
    {
        let mut stmt = conn
            .prepare(
                "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
                 FROM session_provider_facts \
                 WHERE session_id = ?1 AND kind = 'delegation.scheduled' \
                 ORDER BY at DESC, source_position DESC, id DESC LIMIT 256",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map([session_id], provider_fact_row_dto)
            .map_err(StoreError::from)?;
        for r in rows {
            facts.push(r.map_err(StoreError::from)?);
        }
    }

    if page_facts {
        let q = format!(
            "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
             FROM session_provider_facts \
             WHERE session_id = ?1 AND kind IN ({TURN_FACT_KINDS_SQL}) \
             ORDER BY at DESC, source_position DESC, id DESC LIMIT 2000"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map([session_id], provider_fact_row_dto)
            .map_err(StoreError::from)?;
        for r in rows {
            facts.push(r.map_err(StoreError::from)?);
        }
    }

    // delegation facts (limit 256, asc)
    {
        let q = format!(
            "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
             FROM session_provider_facts \
             WHERE session_id = ?1 AND kind IN ({DELEGATION_FACT_KINDS_SQL}) \
             ORDER BY source_position ASC, kind ASC, id ASC LIMIT 256"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map([session_id], provider_fact_row_dto)
            .map_err(StoreError::from)?;
        for r in rows {
            facts.push(r.map_err(StoreError::from)?);
        }
    }

    // session.checklist (limit 256)
    {
        let mut stmt = conn
            .prepare(
                "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
                 FROM session_provider_facts \
                 WHERE session_id = ?1 AND kind = 'session.checklist' \
                 ORDER BY at DESC, source_position DESC, id DESC LIMIT 256",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map([session_id], provider_fact_row_dto)
            .map_err(StoreError::from)?;
        for r in rows {
            facts.push(r.map_err(StoreError::from)?);
        }
    }

    let runtime_meta: Option<String> = conn
        .query_row(
            "SELECT runtime_meta_json FROM live_session_state \
             WHERE session_id = ?1 AND runtime_meta_json IS NOT NULL LIMIT 1",
            [session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    facts.extend(runtime_failure_facts(runtime_meta.as_deref()));

    Ok(facts)
}

fn read_session_input_receipts_tx(
    conn: &Connection,
    session_id: &str,
    obs_ts: &str,
) -> Result<Vec<Value>, StoreError> {
    let mut rows_out: Vec<(String, Value, Option<String>)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT r.id, r.owner_id, r.session_id, r.provider, r.text, r.intent, r.status, \
                        r.client_request_id, r.origin, r.payload_digest, r.archive_session_input_id, \
                        r.durable_event_id, r.durable_event_at, r.delivery_request_id, r.error_json, \
                        r.created_at, r.updated_at, t.state AS turn_state \
                 FROM live_session_input_receipts r \
                 LEFT JOIN live_console_turns t ON t.receipt_id = r.id \
                 WHERE r.session_id = ?1 \
                 ORDER BY r.created_at DESC, r.id DESC LIMIT 50",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map([session_id], |r| {
                let rid: String = r.get("id")?;
                let origin = r
                    .get::<_, Option<String>>("origin")?
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "user".to_string());
                let turn_state: Option<String> = r.get("turn_state")?;
                let dto = json!({
                    "id": rid,
                    "owner_id": r.get::<_, i64>("owner_id")?,
                    "session_id": r.get::<_, String>("session_id")?,
                    "provider": r.get::<_, String>("provider")?,
                    "text": r.get::<_, String>("text")?,
                    "intent": r.get::<_, String>("intent")?,
                    "status": r.get::<_, String>("status")?,
                    "client_request_id": r.get::<_, Option<String>>("client_request_id")?,
                    "origin": origin,
                    "payload_digest": r.get::<_, Option<String>>("payload_digest")?,
                    "archive_session_input_id": r.get::<_, Option<i64>>("archive_session_input_id")?,
                    "durable_event_id": r.get::<_, Option<String>>("durable_event_id")?,
                    "durable_event_at": enc_opt_ts(r.get::<_, Option<String>>("durable_event_at")?),
                    "delivery_request_id": r.get::<_, Option<String>>("delivery_request_id")?,
                    "error_json": r.get::<_, Option<String>>("error_json")?,
                    "turn": Value::Null,
                    "attachments": [],
                    "created_at": enc_opt_ts(r.get::<_, Option<String>>("created_at")?),
                    "updated_at": enc_opt_ts(r.get::<_, Option<String>>("updated_at")?),
                });
                Ok((rid, dto, turn_state))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            rows_out.push(r.map_err(StoreError::from)?);
        }
    }

    let mut att_map: HashMap<String, Vec<Value>> = HashMap::new();
    if !rows_out.is_empty() {
        let ph: String = (0..rows_out.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let aq = format!(
            "SELECT input_receipt_id, original_filename, mime_type, byte_size \
             FROM live_session_input_attachments \
             WHERE session_id = ?1 AND expires_at > ?2 AND input_receipt_id IN ({ph}) \
             ORDER BY created_at ASC, id ASC"
        );
        let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(rows_out.len() + 2);
        binds.push(&session_id);
        binds.push(&obs_ts);
        for (rid, _, _) in &rows_out {
            binds.push(rid);
        }
        let mut astmt = conn.prepare(&aq).map_err(StoreError::from)?;
        let arows = astmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(StoreError::from)?;
        for ar in arows {
            let (rid, fname, mime, sz) = ar.map_err(StoreError::from)?;
            att_map.entry(rid).or_default().push(json!({
                "filename": fname.filter(|s| !s.is_empty()).unwrap_or_else(|| "image".to_string()),
                "mime_type": mime,
                "byte_size": sz,
            }));
        }
    }

    Ok(rows_out
        .into_iter()
        .map(|(rid, mut dto, turn_state)| {
            if let Some(obj) = dto.as_object_mut() {
                obj.insert(
                    "turn_state".into(),
                    turn_state.map(Value::String).unwrap_or(Value::Null),
                );
                obj.insert(
                    "attachments".into(),
                    Value::Array(att_map.remove(&rid).unwrap_or_default()),
                );
            }
            dto
        })
        .collect())
}

fn read_session_media_refs_tx(conn: &Connection, session_id: &str) -> Result<Vec<Value>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT refs.media_hash, refs.envelope_id, refs.ref_key, \
                    m.state AS media_state, m.mime_type, m.byte_size, m.thumb_hash, \
                    m.width, m.height, \
                    th.state AS thumb_state, th.derived_from AS thumb_derived_from \
             FROM session_media_refs refs \
             LEFT JOIN media_objects m ON m.media_hash = refs.media_hash \
             LEFT JOIN media_objects th ON th.media_hash = m.thumb_hash \
             WHERE refs.session_id = ?1 AND refs.state = 'active' \
             ORDER BY refs.id ASC LIMIT 500",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([session_id], |r| {
            let media_hash: String = r.get("media_hash")?;
            let thumb_hash: Option<String> = r.get("thumb_hash")?;
            let thumb_state: Option<String> = r.get("thumb_state")?;
            let thumb_derived: Option<String> = r.get("thumb_derived_from")?;
            let offered_thumb = if thumb_state.as_deref() == Some("present")
                && thumb_derived.as_deref() == Some(media_hash.as_str())
            {
                thumb_hash
            } else {
                None
            };
            Ok(json!({
                "media_hash": media_hash,
                "envelope_id": r.get::<_, Option<String>>("envelope_id")?,
                "ref_key": r.get::<_, String>("ref_key")?,
                "media_state": r.get::<_, Option<String>>("media_state")?,
                "mime_type": r.get::<_, Option<String>>("mime_type")?,
                "byte_size": r.get::<_, Option<i64>>("byte_size")?,
                "thumb_hash": offered_thumb,
                "width": r.get::<_, Option<i64>>("width")?,
                "height": r.get::<_, Option<i64>>("height")?,
            }))
        })
        .map_err(StoreError::from)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(StoreError::from)?);
    }
    Ok(out)
}

impl CatalogReadStore {
    pub fn read_storage_session(
        &self,
        session_id: &str,
        scope: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_snapshot(deadline_mono_ns, |conn| {
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;

            let sess_sql = format!(
                "SELECT {STORAGE_SESSION_COLS} FROM sessions WHERE session_id = ?1 LIMIT 1"
            );
            let row = conn
                .query_row(&sess_sql, [session_id], storage_session_dto)
                .optional()
                .map_err(StoreError::from)?;
            let found = row.is_some() && deleted.is_none();
            let cseq = Self::current_commit_seq(conn)?;

            let mut out = json!({
                "found": found,
                "deleted": deleted.is_some(),
                "deletion_revision": deleted.map(|d| d.to_string()),
                "session": if found { row.unwrap_or(Value::Null) } else { Value::Null },
                "commit_seq": cseq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
            });
            if scope == "session" {
                return Ok(out);
            }
            let page_facts = scope == "page";
            let provider_facts = if found {
                read_session_provider_facts_tx(conn, session_id, page_facts)?
            } else {
                Vec::new()
            };
            let input_receipts = if found {
                read_session_input_receipts_tx(conn, session_id, &obs_ts)?
            } else {
                Vec::new()
            };
            let media_refs = if found && page_facts {
                read_session_media_refs_tx(conn, session_id)?
            } else {
                Vec::new()
            };
            if let Some(obj) = out.as_object_mut() {
                obj.insert("provider_facts".into(), Value::Array(provider_facts));
                obj.insert("input_receipts".into(), Value::Array(input_receipts));
                obj.insert("media_refs".into(), Value::Array(media_refs));
            }
            Ok(out)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_storage_sessions(
        &self,
        owner_id: &str,
        before_last_activity_at: Option<DateTime<Utc>>,
        before_session_id: Option<&str>,
        project: Option<&str>,
        provider: Option<&str>,
        include_test: bool,
        limit: usize,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let fetch_limit = (limit + 1) as i64;
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut clauses: Vec<String> = vec![
                "owner_id = ?1".into(),
                "COALESCE(user_hidden_from_timeline, 0) = 0".into(),
                "NOT EXISTS (SELECT 1 FROM session_tombstones tb WHERE tb.session_id = sessions.session_id)".into(),
            ];
            let mut owned_strings: Vec<String> = Vec::new();
            let mut next_idx = 2usize;

            if let Some(proj) = project {
                clauses.push(format!("project = ?{next_idx}"));
                owned_strings.push(proj.to_string());
                next_idx += 1;
            }
            if let Some(prov) = provider {
                clauses.push(format!("provider = ?{next_idx}"));
                owned_strings.push(prov.to_string());
                next_idx += 1;
            }
            if !include_test {
                clauses.push("LOWER(COALESCE(environment, '')) NOT IN ('test', 'e2e')".into());
                clauses.push(format!(
                    "NOT (COALESCE(hidden_from_default_timeline, 0) != 0 \
                          OR LOWER(COALESCE(environment, '')) IN ('test', 'e2e') \
                          OR LOWER(COALESCE(launch_surface, '')) IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance') \
                          OR {KNOWN_HIDDEN_NON_TEST_SQL})"
                ));
            } else {
                clauses.push(format!(
                    "NOT ((COALESCE(hidden_from_default_timeline, 0) != 0 \
                           AND LOWER(COALESCE(environment, '')) NOT IN ('test', 'e2e') \
                           AND LOWER(COALESCE(launch_surface, '')) NOT IN ('product-e2e', 'e2e', 'test', 'qa', 'ci', 'canary', 'factory_assurance')) \
                          OR {KNOWN_HIDDEN_NON_TEST_SQL})"
                ));
            }
            if let (Some(bt), Some(bsid)) = (before_last_activity_at, before_session_id) {
                let bt_ts = format_sqlite_naive_utc(bt);
                let i_ts = next_idx;
                let i_sid = next_idx + 1;
                clauses.push(format!(
                    "(last_activity_at < ?{i_ts} OR (last_activity_at = ?{i_ts} AND session_id > ?{i_sid}))"
                ));
                owned_strings.push(bt_ts);
                owned_strings.push(bsid.to_string());
                next_idx += 2;
            }

            let q = format!(
                "SELECT {STORAGE_SESSION_COLS} FROM sessions \
                 WHERE {} \
                 ORDER BY last_activity_at DESC, session_id ASC \
                 LIMIT ?{next_idx}",
                clauses.join(" AND ")
            );
            let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(owned_strings.len() + 2);
            binds.push(&owner_id);
            for s in &owned_strings {
                binds.push(s);
            }
            binds.push(&fetch_limit);

            let mut rows = Vec::new();
            {
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rs = stmt
                    .query_map(rusqlite::params_from_iter(binds), storage_session_dto)
                    .map_err(StoreError::from)?;
                for r in rs {
                    rows.push(r.map_err(StoreError::from)?);
                }
            }
            let has_more = rows.len() > limit;
            rows.truncate(limit);
            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "sessions": rows,
                "has_more": has_more,
                "commit_seq": cseq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
            }))
        })
    }
}
