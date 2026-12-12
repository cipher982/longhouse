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

pub const LIVE_USER_SELECT_COLS: &str = "\
    id, email, provider, provider_user_id, cp_user_id, email_verified, is_active, \
    role, display_name, avatar_url, prefs, context, last_login, created_at, updated_at";

fn parse_optional_json_col(raw: Option<String>) -> Value {
    match raw {
        Some(ref s) if !s.is_empty() => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

pub fn user_dto(row: &Row<'_>) -> SqlResult<Value> {
    let prefs_raw: Option<String> = row.get("prefs")?;
    let context_raw: Option<String> = row.get("context")?;
    let last_login: Option<String> = row.get("last_login")?;
    let created_at: Option<String> = row.get("created_at")?;
    let updated_at: Option<String> = row.get("updated_at")?;
    let context_val = match parse_optional_json_col(context_raw) {
        Value::Null => json!({}),
        other => other,
    };
    Ok(json!({
        "id": row.get::<_, i64>("id")?,
        "email": row.get::<_, String>("email")?,
        "provider": row.get::<_, Option<String>>("provider")?,
        "provider_user_id": row.get::<_, Option<String>>("provider_user_id")?,
        "cp_user_id": row.get::<_, Option<i64>>("cp_user_id")?,
        "email_verified": row.get::<_, Option<i64>>("email_verified")?.unwrap_or(0) != 0,
        "is_active": row.get::<_, Option<i64>>("is_active")?.unwrap_or(0) != 0,
        "role": row.get::<_, String>("role")?,
        "display_name": row.get::<_, Option<String>>("display_name")?,
        "avatar_url": row.get::<_, Option<String>>("avatar_url")?,
        "prefs": parse_optional_json_col(prefs_raw),
        "context": context_val,
        "last_login": encode_sqlite_datetime(last_login.as_deref()),
        "created_at": encode_sqlite_datetime(created_at.as_deref()),
        "updated_at": encode_sqlite_datetime(updated_at.as_deref()),
    }))
}

pub const SOURCE_EPOCH_SELECT_COLS: &str = "\
    source_epoch, tenant_id, machine_id, provider, opaque_source_id, range_kind, \
    state, predecessor_source_epoch, replaced_by_source_epoch, accepted_through, \
    object_count, commit_seq, closed_commit_seq, opened_at, closed_at, close_reason";

pub fn source_epoch_dto(row: &Row<'_>) -> SqlResult<Value> {
    let accepted_through = read_int_or_decimal_text(row, "accepted_through")?;
    let commit_seq: i64 = row.get("commit_seq")?;
    let closed_commit_seq: Option<i64> = row.get("closed_commit_seq")?;
    let opened_at: Option<String> = row.get("opened_at")?;
    let closed_at: Option<String> = row.get("closed_at")?;
    Ok(json!({
        "source_epoch": row.get::<_, String>("source_epoch")?,
        "tenant_id": row.get::<_, String>("tenant_id")?,
        "machine_id": row.get::<_, String>("machine_id")?,
        "provider": row.get::<_, String>("provider")?,
        "opaque_source_id": row.get::<_, String>("opaque_source_id")?,
        "range_kind": row.get::<_, String>("range_kind")?,
        "state": row.get::<_, String>("state")?,
        "predecessor_source_epoch": row.get::<_, Option<String>>("predecessor_source_epoch")?,
        "replaced_by_source_epoch": row.get::<_, Option<String>>("replaced_by_source_epoch")?,
        "accepted_through": accepted_through.to_string(),
        "object_count": row.get::<_, i64>("object_count")?,
        "commit_seq": commit_seq.to_string(),
        "closed_commit_seq": closed_commit_seq.map(|c| c.to_string()),
        "opened_at": encode_sqlite_datetime(opened_at.as_deref()),
        "closed_at": encode_sqlite_datetime(closed_at.as_deref()),
        "close_reason": row.get::<_, Option<String>>("close_reason")?,
    }))
}

pub const MEDIA_OBJECT_SELECT_COLS: &str = "\
    media_hash, state, mime_type, byte_size, object_path, thumb_hash, \
    derived_from, width, height, commit_seq, observed_at, verified_at, deleted_at";

pub fn media_object_dto(row: &Row<'_>) -> SqlResult<Value> {
    let commit_seq: i64 = row.get("commit_seq")?;
    let observed_at: Option<String> = row.get("observed_at")?;
    let verified_at: Option<String> = row.get("verified_at")?;
    let deleted_at: Option<String> = row.get("deleted_at")?;
    Ok(json!({
        "media_hash": row.get::<_, String>("media_hash")?,
        "state": row.get::<_, String>("state")?,
        "mime_type": row.get::<_, Option<String>>("mime_type")?,
        "byte_size": row.get::<_, Option<i64>>("byte_size")?,
        "object_path": row.get::<_, Option<String>>("object_path")?,
        "thumb_hash": row.get::<_, Option<String>>("thumb_hash")?,
        "derived_from": row.get::<_, Option<String>>("derived_from")?,
        "width": row.get::<_, Option<i64>>("width")?,
        "height": row.get::<_, Option<i64>>("height")?,
        "commit_seq": commit_seq.to_string(),
        "observed_at": encode_sqlite_datetime(observed_at.as_deref()),
        "verified_at": encode_sqlite_datetime(verified_at.as_deref()),
        "deleted_at": encode_sqlite_datetime(deleted_at.as_deref()),
    }))
}

pub const MEDIA_REF_SELECT_COLS: &str = "\
    id, session_id, media_hash, envelope_id, ref_key, state, \
    commit_seq, created_at, retired_at, deletion_revision";

pub fn media_ref_dto(row: &Row<'_>) -> SqlResult<Value> {
    let commit_seq: i64 = row.get("commit_seq")?;
    let created_at: Option<String> = row.get("created_at")?;
    let retired_at: Option<String> = row.get("retired_at")?;
    let deletion_revision: Option<i64> = row.get("deletion_revision")?;
    Ok(json!({
        "id": row.get::<_, i64>("id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "media_hash": row.get::<_, String>("media_hash")?,
        "envelope_id": row.get::<_, Option<String>>("envelope_id")?,
        "ref_key": row.get::<_, String>("ref_key")?,
        "state": row.get::<_, String>("state")?,
        "commit_seq": commit_seq.to_string(),
        "created_at": encode_sqlite_datetime(created_at.as_deref()),
        "retired_at": encode_sqlite_datetime(retired_at.as_deref()),
        "deletion_revision": deletion_revision.map(|d| d.to_string()),
    }))
}

pub fn raw_object_receipt_dto(row: &Row<'_>) -> SqlResult<Value> {
    let missing_raw: Option<String> = row.get("missing_media_hashes_json")?;
    let missing: Value = missing_raw
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!([]));
    let commit_seq: i64 = row.get("commit_seq")?;
    Ok(json!({
        "v": 2,
        "envelope_id": row.get::<_, String>("envelope_id")?,
        "object_hash": row.get::<_, String>("object_hash")?,
        "commit_seq": commit_seq.to_string(),
        "raw_state": "durable",
        "render_state": row.get::<_, String>("render_state")?,
        "media_state": row.get::<_, String>("media_state")?,
        "missing_media_hashes": missing,
    }))
}

pub const PROJECTOR_STATE_SELECT_COLS: &str = "\
    projector, session_id, desired_revision, completed_revision, claimed_revision, \
    claim_token, worker_id, claim_expires_at, status, failure_count, \
    last_error_code, last_error_message, retry_at, commit_seq, updated_at";

pub fn projector_state_dto(row: &Row<'_>) -> SqlResult<Value> {
    let desired_revision: i64 = row.get("desired_revision")?;
    let completed_revision: i64 = row.get("completed_revision")?;
    let claimed_revision: Option<i64> = row.get("claimed_revision")?;
    let commit_seq: i64 = row.get("commit_seq")?;
    let claim_expires_at: Option<String> = row.get("claim_expires_at")?;
    let retry_at: Option<String> = row.get("retry_at")?;
    let updated_at: Option<String> = row.get("updated_at")?;
    Ok(json!({
        "projector": row.get::<_, String>("projector")?,
        "session_id": row.get::<_, String>("session_id")?,
        "desired_revision": desired_revision.to_string(),
        "completed_revision": completed_revision.to_string(),
        "claimed_revision": claimed_revision.map(|r| r.to_string()),
        "claim_token": row.get::<_, Option<String>>("claim_token")?,
        "worker_id": row.get::<_, Option<String>>("worker_id")?,
        "claim_expires_at": encode_sqlite_datetime(claim_expires_at.as_deref()),
        "status": row.get::<_, String>("status")?,
        "failure_count": row.get::<_, i64>("failure_count")?,
        "last_error_code": row.get::<_, Option<String>>("last_error_code")?,
        "last_error_message": row.get::<_, Option<String>>("last_error_message")?,
        "retry_at": encode_sqlite_datetime(retry_at.as_deref()),
        "commit_seq": commit_seq.to_string(),
        "updated_at": encode_sqlite_datetime(updated_at.as_deref()),
    }))
}
