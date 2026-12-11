//! SQLite row -> JSON DTO mappers matching `zerg/catalogd/store_mixins/_storage_render.py`.

use longhouse_catalog_core::time::encode_sqlite_datetime;
use rusqlite::{Result as SqlResult, Row};
use serde_json::{json, Map, Value};

pub const STORAGE_SESSION_SELECT_COLS: &str = "\
    session_id, tenant_id, owner_id, provider, environment, machine_id, \
    project, cwd, git_repo, git_branch, \
    started_at, last_activity_at, ended_at, \
    user_messages, assistant_messages, tool_calls, \
    summary_title, anchor_title, anchor_title_source, \
    title_attempt_count, title_last_attempt_at, title_retry_at, \
    title_last_error, title_dependency_incident_id, \
    first_user_message_preview, last_visible_text_preview, \
    transcript_revision, semantic_projection_version, current_render_generation, \
    raw_state, render_state, media_state, missing_media_hashes_json, \
    notification_muted, origin_kind, \
    hidden_from_default_timeline, user_hidden_from_timeline, user_hidden_at, \
    launch_actor, launch_surface, is_subagent, \
    subagent_parent_provider_session_id, subagent_parent_session_id, \
    subagent_parent_tool_call_id, subagent_run_id, \
    commit_seq, created_at, updated_at";

pub fn storage_session_dto(row: &Row<'_>) -> SqlResult<Map<String, Value>> {
    let missing_raw: Option<String> = row.get("missing_media_hashes_json")?;
    let missing_media_hashes: Value = missing_raw
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!([]));

    let started_at: Option<String> = row.get("started_at")?;
    let last_activity_at: Option<String> = row.get("last_activity_at")?;
    let ended_at: Option<String> = row.get("ended_at")?;
    let title_last_attempt_at: Option<String> = row.get("title_last_attempt_at")?;
    let title_retry_at: Option<String> = row.get("title_retry_at")?;
    let user_hidden_at: Option<String> = row.get("user_hidden_at")?;
    let created_at: Option<String> = row.get("created_at")?;
    let updated_at: Option<String> = row.get("updated_at")?;

    let transcript_revision: i64 = row.get("transcript_revision")?;
    let commit_seq: i64 = row.get("commit_seq")?;

    let mut map = Map::new();
    map.insert(
        "session_id".into(),
        json!(row.get::<_, String>("session_id")?),
    );
    map.insert(
        "tenant_id".into(),
        json!(row.get::<_, String>("tenant_id")?),
    );
    map.insert(
        "owner_id".into(),
        json!(row.get::<_, Option<String>>("owner_id")?),
    );
    map.insert("provider".into(), json!(row.get::<_, String>("provider")?));
    map.insert(
        "environment".into(),
        json!(row.get::<_, String>("environment")?),
    );
    map.insert(
        "machine_id".into(),
        json!(row.get::<_, String>("machine_id")?),
    );
    map.insert(
        "project".into(),
        json!(row.get::<_, Option<String>>("project")?),
    );
    map.insert("cwd".into(), json!(row.get::<_, Option<String>>("cwd")?));
    map.insert(
        "git_repo".into(),
        json!(row.get::<_, Option<String>>("git_repo")?),
    );
    map.insert(
        "git_branch".into(),
        json!(row.get::<_, Option<String>>("git_branch")?),
    );
    map.insert(
        "started_at".into(),
        json!(encode_sqlite_datetime(started_at.as_deref())),
    );
    map.insert(
        "last_activity_at".into(),
        json!(encode_sqlite_datetime(last_activity_at.as_deref())),
    );
    map.insert(
        "ended_at".into(),
        json!(encode_sqlite_datetime(ended_at.as_deref())),
    );
    map.insert(
        "user_messages".into(),
        json!(row.get::<_, i64>("user_messages")?),
    );
    map.insert(
        "assistant_messages".into(),
        json!(row.get::<_, i64>("assistant_messages")?),
    );
    map.insert("tool_calls".into(), json!(row.get::<_, i64>("tool_calls")?));
    map.insert(
        "summary_title".into(),
        json!(row.get::<_, Option<String>>("summary_title")?),
    );
    map.insert(
        "anchor_title".into(),
        json!(row.get::<_, Option<String>>("anchor_title")?),
    );
    map.insert(
        "anchor_title_source".into(),
        json!(row.get::<_, Option<String>>("anchor_title_source")?),
    );
    map.insert(
        "title_attempt_count".into(),
        json!(row
            .get::<_, Option<i64>>("title_attempt_count")?
            .unwrap_or(0)),
    );
    map.insert(
        "title_last_attempt_at".into(),
        json!(encode_sqlite_datetime(title_last_attempt_at.as_deref())),
    );
    map.insert(
        "title_retry_at".into(),
        json!(encode_sqlite_datetime(title_retry_at.as_deref())),
    );
    map.insert(
        "title_last_error".into(),
        json!(row.get::<_, Option<String>>("title_last_error")?),
    );
    map.insert(
        "title_dependency_incident_id".into(),
        json!(row.get::<_, Option<String>>("title_dependency_incident_id")?),
    );
    map.insert(
        "first_user_message_preview".into(),
        json!(row.get::<_, Option<String>>("first_user_message_preview")?),
    );
    map.insert(
        "last_visible_text_preview".into(),
        json!(row.get::<_, Option<String>>("last_visible_text_preview")?),
    );
    map.insert(
        "transcript_revision".into(),
        json!(transcript_revision.to_string()),
    );
    map.insert(
        "semantic_projection_version".into(),
        json!(row
            .get::<_, Option<i64>>("semantic_projection_version")?
            .unwrap_or(0)),
    );
    map.insert(
        "current_render_generation".into(),
        json!(row.get::<_, Option<String>>("current_render_generation")?),
    );
    map.insert(
        "raw_state".into(),
        json!(row.get::<_, String>("raw_state")?),
    );
    map.insert(
        "render_state".into(),
        json!(row.get::<_, String>("render_state")?),
    );
    map.insert(
        "media_state".into(),
        json!(row.get::<_, String>("media_state")?),
    );
    map.insert("missing_media_hashes".into(), missing_media_hashes);
    map.insert(
        "notification_muted".into(),
        json!(
            row.get::<_, Option<i64>>("notification_muted")?
                .unwrap_or(0)
                != 0
        ),
    );
    map.insert(
        "origin_kind".into(),
        json!(row.get::<_, Option<String>>("origin_kind")?),
    );
    map.insert(
        "hidden_from_default_timeline".into(),
        json!(
            row.get::<_, Option<i64>>("hidden_from_default_timeline")?
                .unwrap_or(0)
                != 0
        ),
    );
    map.insert(
        "user_hidden_from_timeline".into(),
        json!(
            row.get::<_, Option<i64>>("user_hidden_from_timeline")?
                .unwrap_or(0)
                != 0
        ),
    );
    map.insert(
        "user_hidden_at".into(),
        json!(encode_sqlite_datetime(user_hidden_at.as_deref())),
    );
    map.insert(
        "launch_actor".into(),
        json!(row.get::<_, Option<String>>("launch_actor")?),
    );
    map.insert(
        "launch_surface".into(),
        json!(row.get::<_, Option<String>>("launch_surface")?),
    );
    map.insert(
        "is_subagent".into(),
        json!(row.get::<_, Option<i64>>("is_subagent")?.unwrap_or(0) != 0),
    );
    map.insert(
        "subagent_parent_provider_session_id".into(),
        json!(row.get::<_, Option<String>>("subagent_parent_provider_session_id")?),
    );
    map.insert(
        "subagent_parent_session_id".into(),
        json!(row.get::<_, Option<String>>("subagent_parent_session_id")?),
    );
    map.insert(
        "subagent_parent_tool_call_id".into(),
        json!(row.get::<_, Option<String>>("subagent_parent_tool_call_id")?),
    );
    map.insert(
        "subagent_run_id".into(),
        json!(row.get::<_, Option<String>>("subagent_run_id")?),
    );
    map.insert("commit_seq".into(), json!(commit_seq.to_string()));
    map.insert(
        "created_at".into(),
        json!(encode_sqlite_datetime(created_at.as_deref())),
    );
    map.insert(
        "updated_at".into(),
        json!(encode_sqlite_datetime(updated_at.as_deref())),
    );
    Ok(map)
}

pub const RENDER_GENERATION_SELECT_COLS: &str = "\
    generation_id, session_id, parser_revision, ordering_revision, state, \
    source_chain_hash, object_count, event_count, first_order_key, last_order_key, \
    commit_seq, created_at, updated_at, superseded_at";

pub fn render_generation_dto(row: &Row<'_>) -> SqlResult<Value> {
    let commit_seq: i64 = row.get("commit_seq")?;
    let created_at: Option<String> = row.get("created_at")?;
    let updated_at: Option<String> = row.get("updated_at")?;
    let superseded_at: Option<String> = row.get("superseded_at")?;
    Ok(json!({
        "generation_id": row.get::<_, String>("generation_id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "parser_revision": row.get::<_, String>("parser_revision")?,
        "ordering_revision": row.get::<_, String>("ordering_revision")?,
        "state": row.get::<_, String>("state")?,
        "source_chain_hash": row.get::<_, String>("source_chain_hash")?,
        "object_count": row.get::<_, i64>("object_count")?,
        "event_count": row.get::<_, i64>("event_count")?,
        "first_order_key": row.get::<_, Option<String>>("first_order_key")?,
        "last_order_key": row.get::<_, Option<String>>("last_order_key")?,
        "commit_seq": commit_seq.to_string(),
        "created_at": encode_sqlite_datetime(created_at.as_deref()),
        "updated_at": encode_sqlite_datetime(updated_at.as_deref()),
        "superseded_at": encode_sqlite_datetime(superseded_at.as_deref()),
    }))
}

pub const RENDER_OBJECT_SELECT_COLS: &str = "\
    object_id, generation_id, session_id, source_envelope_id, \
    object_hash, payload_hash, object_path, uncompressed_size, compressed_size, \
    event_count, user_messages, assistant_messages, tool_calls, abandoned_events, \
    first_user_message_preview, last_visible_text_preview, semantic_projection_version, \
    first_order_key, last_order_key, commit_seq, created_at, retired_at, retirement_revision";

pub fn render_object_manifest_dto(row: &Row<'_>) -> SqlResult<Value> {
    let commit_seq: i64 = row.get("commit_seq")?;
    let created_at: Option<String> = row.get("created_at")?;
    let retired_at: Option<String> = row.get("retired_at")?;
    let retirement_revision: Option<i64> = row.get("retirement_revision")?;
    Ok(json!({
        "object_id": row.get::<_, String>("object_id")?,
        "generation_id": row.get::<_, String>("generation_id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "source_envelope_id": row.get::<_, String>("source_envelope_id")?,
        "object_hash": row.get::<_, String>("object_hash")?,
        "payload_hash": row.get::<_, String>("payload_hash")?,
        "object_path": row.get::<_, String>("object_path")?,
        "uncompressed_size": row.get::<_, i64>("uncompressed_size")?,
        "compressed_size": row.get::<_, i64>("compressed_size")?,
        "event_count": row.get::<_, i64>("event_count")?,
        "user_messages": row.get::<_, i64>("user_messages")?,
        "assistant_messages": row.get::<_, i64>("assistant_messages")?,
        "tool_calls": row.get::<_, i64>("tool_calls")?,
        "abandoned_events": row.get::<_, Option<i64>>("abandoned_events")?,
        "first_user_message_preview": row.get::<_, Option<String>>("first_user_message_preview")?,
        "last_visible_text_preview": row.get::<_, Option<String>>("last_visible_text_preview")?,
        "semantic_projection_version": row.get::<_, Option<i64>>("semantic_projection_version")?.unwrap_or(0),
        "first_order_key": row.get::<_, Option<String>>("first_order_key")?,
        "last_order_key": row.get::<_, Option<String>>("last_order_key")?,
        "commit_seq": commit_seq.to_string(),
        "created_at": encode_sqlite_datetime(created_at.as_deref()),
        "retired_at": encode_sqlite_datetime(retired_at.as_deref()),
        "retirement_revision": retirement_revision.map(|r| r.to_string()),
    }))
}

pub const RAW_OBJECT_SELECT_COLS: &str = "\
    envelope_id, tenant_id, session_id, machine_id, provider, opaque_source_id, \
    source_epoch, range_kind, range_start, range_end, record_count, \
    object_hash, payload_hash, object_path, uncompressed_size, compressed_size, \
    provenance_kind, commit_seq, render_state, media_state, retired_at, retirement_revision";

pub fn read_int_or_decimal_text(row: &Row<'_>, col: &str) -> SqlResult<i64> {
    match row.get_ref(col)? {
        rusqlite::types::ValueRef::Integer(n) => Ok(n),
        rusqlite::types::ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            text.parse::<i64>().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        }
        other => Err(rusqlite::Error::InvalidColumnType(
            0,
            col.to_string(),
            other.data_type(),
        )),
    }
}

pub fn raw_object_manifest_dto(row: &Row<'_>) -> SqlResult<Value> {
    let range_start = read_int_or_decimal_text(row, "range_start")?;
    let range_end = read_int_or_decimal_text(row, "range_end")?;
    let commit_seq: i64 = row.get("commit_seq")?;
    let retired_at: Option<String> = row.get("retired_at")?;
    let retirement_revision: Option<i64> = row.get("retirement_revision")?;
    Ok(json!({
        "envelope_id": row.get::<_, String>("envelope_id")?,
        "tenant_id": row.get::<_, String>("tenant_id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "machine_id": row.get::<_, String>("machine_id")?,
        "provider": row.get::<_, String>("provider")?,
        "opaque_source_id": row.get::<_, String>("opaque_source_id")?,
        "source_epoch": row.get::<_, String>("source_epoch")?,
        "range_kind": row.get::<_, String>("range_kind")?,
        "range_start": range_start.to_string(),
        "range_end": range_end.to_string(),
        "record_count": row.get::<_, i64>("record_count")?,
        "object_hash": row.get::<_, String>("object_hash")?,
        "payload_hash": row.get::<_, String>("payload_hash")?,
        "object_path": row.get::<_, String>("object_path")?,
        "uncompressed_size": row.get::<_, i64>("uncompressed_size")?,
        "compressed_size": row.get::<_, i64>("compressed_size")?,
        "provenance_kind": row.get::<_, String>("provenance_kind")?,
        "commit_seq": commit_seq.to_string(),
        "render_state": row.get::<_, String>("render_state")?,
        "media_state": row.get::<_, String>("media_state")?,
        "retired_at": encode_sqlite_datetime(retired_at.as_deref()),
        "retirement_revision": retirement_revision.map(|r| r.to_string()),
    }))
}
