//! RPC dispatcher for Slice 2b-W8k-b1 (`storage.raw_object.commit.v2`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use longhouse_catalog_core::envelope::{decode_sha256_hex, is_valid_storage_provider};
use longhouse_catalog_core::provider_facts::partition_provider_facts;
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{is_canonical_uuid, is_lower_sha256, strict_i64};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_render_repair::validate_render_manifest;
use crate::dispatch_writer::{map_writer_err, WriterContext};
use crate::store_inputs::InputLinkCandidateInput;
use crate::store_raw_commit::{ConversationResetInput, MediaRefInput, RawObjectCommitInput};

const EXPECTED_KEYS: &[&str] = &[
    "protocol_version",
    "tenant_id",
    "owner_id",
    "session_id",
    "machine_id",
    "provider",
    "opaque_source_id",
    "source_epoch",
    "predecessor_source_epoch",
    "epoch_opened_at",
    "range_kind",
    "range_start",
    "range_end",
    "record_hashes",
    "envelope_id",
    "object_hash",
    "payload_hash",
    "compressed_hash",
    "object_path",
    "uncompressed_size",
    "compressed_size",
    "provenance_kind",
    "render_state",
    "media_refs",
    "projectors",
    "render_manifest",
    "session_facts",
    "sealed_at",
];

const OPTIONAL_KEYS: &[&str] = &[
    "conversation_resets",
    "provider_facts",
    "input_link_candidates",
    "ingest_lane",
];

const SESSION_REQUIRED_KEYS: &[&str] = &[
    "environment",
    "project",
    "cwd",
    "git_repo",
    "git_branch",
    "started_at",
    "last_activity_at",
    "ended_at",
    "origin_kind",
    "hidden_from_default_timeline",
    "launch_actor",
    "launch_surface",
];

const SESSION_OPTIONAL_KEYS: &[&str] = &[
    "provider_session_id",
    "provider_version",
    "is_subagent",
    "parent_provider_session_id",
    "parent_tool_call_id",
    "workflow_run_id",
    "parent_longhouse_session_id",
];

fn bounded_text(val: Option<&Value>, field: &str, max_bytes: usize) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be a non-empty string"));
    };
    if s.is_empty() {
        return Err(format!("{field} must be a non-empty string"));
    }
    if s.len() > max_bytes {
        return Err(format!("{field} exceeds {max_bytes} UTF-8 bytes"));
    }
    Ok(s.to_string())
}

fn canonical_text(val: Option<&Value>, field: &str, max_bytes: usize) -> Result<String, String> {
    bounded_text(val, field, max_bytes)
}

fn parse_rfc3339_utc(val: Option<&Value>, field: &str) -> Result<DateTime<Utc>, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be an RFC3339 timestamp"));
    };
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be an RFC3339 timestamp"))
}

fn strict_u64(val: Option<&Value>, field: &str) -> Result<u64, String> {
    let Some(v) = val else {
        return Err(format!("{field} must be an unsigned 64-bit integer"));
    };
    if v.is_boolean() {
        return Err(format!("{field} must be an unsigned 64-bit integer"));
    }
    v.as_u64()
        .ok_or_else(|| format!("{field} must be an unsigned 64-bit integer"))
}

fn is_valid_projector_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-' || b == b'.')
}

fn parse_session_facts(
    val: Option<&Value>,
) -> Result<(Map<String, Value>, DateTime<Utc>, DateTime<Utc>, Option<DateTime<Utc>>), String> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("session fields do not match protocol v2".to_string());
    };
    if !SESSION_REQUIRED_KEYS.iter().all(|k| obj.contains_key(*k))
        || !obj
            .keys()
            .all(|k| SESSION_REQUIRED_KEYS.contains(&k.as_str()) || SESSION_OPTIONAL_KEYS.contains(&k.as_str()))
    {
        return Err("session fields do not match protocol v2".to_string());
    }
    let mut result = obj.clone();
    if !result.contains_key("is_subagent") {
        result.insert("is_subagent".to_string(), Value::Bool(false));
    }
    for k in SESSION_OPTIONAL_KEYS {
        if !result.contains_key(*k) {
            result.insert((*k).to_string(), Value::Null);
        }
    }
    // provider_version_or_none
    let pv = result
        .get("provider_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    result.insert("provider_version".to_string(), pv);

    let env = canonical_text(result.get("environment"), "session.environment", 32)?;
    result.insert("environment".to_string(), Value::String(env));

    for (field, max_b) in [
        ("project", 255usize),
        ("cwd", 4_096),
        ("git_repo", 500),
        ("git_branch", 255),
    ] {
        if let Some(v) = result.get(field) {
            if !v.is_null() {
                let s = bounded_text(Some(v), &format!("session.{field}"), max_b)?;
                result.insert(field.to_string(), Value::String(s));
            }
        }
    }
    for (field, max_b) in [
        ("origin_kind", 64usize),
        ("launch_actor", 32),
        ("launch_surface", 32),
        ("provider_session_id", 255),
        ("parent_provider_session_id", 255),
        ("parent_tool_call_id", 255),
        ("workflow_run_id", 255),
        ("parent_longhouse_session_id", 64),
    ] {
        if let Some(v) = result.get(field) {
            if !v.is_null() {
                let s = canonical_text(Some(v), &format!("session.{field}"), max_b)?;
                result.insert(field.to_string(), Value::String(s));
            }
        }
    }

    let started_at = parse_rfc3339_utc(result.get("started_at"), "session.started_at")?;
    let last_activity_at =
        parse_rfc3339_utc(result.get("last_activity_at"), "session.last_activity_at")?;
    let ended_at = match result.get("ended_at") {
        Some(Value::Null) | None => None,
        Some(v) => Some(parse_rfc3339_utc(Some(v), "session.ended_at")?),
    };
    if last_activity_at < started_at {
        return Err("session.last_activity_at cannot precede session.started_at".to_string());
    }
    if let Some(ea) = ended_at {
        if ea < started_at {
            return Err("session.ended_at cannot precede session.started_at".to_string());
        }
    }
    for field in ["hidden_from_default_timeline", "is_subagent"] {
        if !result.get(field).is_some_and(Value::is_boolean) {
            return Err(format!("session.{field} must be a boolean"));
        }
    }
    Ok((result, started_at, last_activity_at, ended_at))
}

// An archive envelope may contain a user message in every record. Keep
// receipt linking bounded by the same limit as the records it describes.
const MAX_ENVELOPE_RECORDS: usize = 10_000;

fn parse_input_link_candidates(val: &Value) -> Result<Vec<InputLinkCandidateInput>, String> {
    let Some(arr) = val.as_array() else {
        return Err("candidates must be a list".to_string());
    };
    if arr.len() > MAX_ENVELOPE_RECORDS {
        return Err("candidates must contain at most 10000 items".to_string());
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err("each input link candidate must be an object".to_string());
        };
        let event_id = obj
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 255)
            .ok_or_else(|| "candidate event_id is invalid".to_string())?
            .to_string();
        let ts = parse_rfc3339_utc(obj.get("timestamp"), "candidate timestamp")?;
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| "candidate text must be a string".to_string())?
            .to_string();
        let input_id = match obj.get("input_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() && s.len() <= 255 => Some(s.clone()),
            _ => return Err("candidate input_id is invalid".to_string()),
        };
        out.push(InputLinkCandidateInput {
            event_id,
            timestamp: ts,
            text,
            input_id,
        });
    }
    Ok(out)
}

pub async fn try_dispatch_raw_commit_request(
    ctx: Arc<WriterContext>,
    req: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    if req.method != "storage.raw_object.commit.v2" {
        return None;
    }
    Some(dispatch_raw_object_commit(req, &ctx, deadline_mono_ns).await)
}

async fn dispatch_raw_object_commit(
    req: &CatalogRpcRequest,
    ctx: &Arc<WriterContext>,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = req.id.clone();
    let Some(params) = req.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "storage.raw_object.commit.v2 has invalid parameters",
            false,
            None,
        );
    };
    if !EXPECTED_KEYS.iter().all(|k| params.contains_key(*k))
        || !params
            .keys()
            .all(|k| EXPECTED_KEYS.contains(&k.as_str()) || OPTIONAL_KEYS.contains(&k.as_str()))
    {
        return error_response(
            id,
            "invalid_request",
            "storage.raw_object.commit.v2 has invalid parameters",
            false,
            None,
        );
    }

    let writer_lane = if params.get("ingest_lane").and_then(Value::as_str) == Some("repair") {
        WriterLane::History
    } else {
        WriterLane::Primary
    };

    let parsed = (|| -> Result<(RawObjectCommitInput, usize), String> {
        if params.get("protocol_version").and_then(Value::as_i64) != Some(2)
            || params.get("protocol_version").is_some_and(Value::is_boolean)
        {
            return Err("protocol_version must be 2".to_string());
        }
        let tenant_id = canonical_text(params.get("tenant_id"), "tenant_id", 255)?;
        let machine_id = canonical_text(params.get("machine_id"), "machine_id", 255)?;
        let opaque_source_id =
            canonical_text(params.get("opaque_source_id"), "opaque_source_id", 4_096)?;
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| is_valid_storage_provider(s))
            .ok_or_else(|| "provider must be canonical lowercase ASCII".to_string())?
            .to_string();
        let range_kind = params
            .get("range_kind")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "byte_offset" | "record_ordinal"))
            .ok_or_else(|| "range_kind must be byte_offset or record_ordinal".to_string())?
            .to_string();

        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| is_canonical_uuid(s))
            .ok_or_else(|| "session_id must be a canonical UUID".to_string())?
            .to_string();
        let source_epoch_str = params
            .get("source_epoch")
            .and_then(Value::as_str)
            .filter(|s| is_canonical_uuid(s))
            .ok_or_else(|| "source_epoch must be a canonical UUID".to_string())?;
        let source_epoch = Uuid::parse_str(source_epoch_str)
            .map_err(|_| "source_epoch must be a canonical UUID".to_string())?;
        let predecessor_source_epoch = match params.get("predecessor_source_epoch") {
            Some(Value::Null) | None => None,
            Some(Value::String(s)) if is_canonical_uuid(s) => Some(
                Uuid::parse_str(s)
                    .map_err(|_| "predecessor_source_epoch must be a canonical UUID".to_string())?,
            ),
            _ => return Err("predecessor_source_epoch must be a canonical UUID".to_string()),
        };
        let epoch_opened_at = parse_rfc3339_utc(params.get("epoch_opened_at"), "epoch_opened_at")?;

        let range_start = strict_u64(params.get("range_start"), "range_start")?;
        let range_end = strict_u64(params.get("range_end"), "range_end")?;
        if range_start > range_end {
            return Err("source range must be half-open with start <= end".to_string());
        }

        let Some(hashes_arr) = params.get("record_hashes").and_then(Value::as_array) else {
            return Err("record_hashes must contain at most 10000 lowercase SHA-256 values".to_string());
        };
        if hashes_arr.len() > MAX_ENVELOPE_RECORDS {
            return Err("record_hashes must contain at most 10000 lowercase SHA-256 values".to_string());
        }
        let mut record_hashes = Vec::with_capacity(hashes_arr.len());
        for h in hashes_arr {
            let Some(hs) = h.as_str().filter(|s| is_lower_sha256(s)) else {
                return Err("record_hashes must contain at most 10000 lowercase SHA-256 values".to_string());
            };
            let decoded = decode_sha256_hex(hs)
                .ok_or_else(|| "record_hashes must contain at most 10000 lowercase SHA-256 values".to_string())?;
            record_hashes.push(decoded);
        }
        if range_start == range_end && !record_hashes.is_empty() {
            return Err("an empty range cannot contain records".to_string());
        }
        if range_start < range_end && record_hashes.is_empty() {
            return Err("a non-empty range must contain records".to_string());
        }

        let check_hash = |field: &str| -> Result<String, String> {
            params
                .get(field)
                .and_then(Value::as_str)
                .filter(|s| is_lower_sha256(s))
                .map(ToString::to_string)
                .ok_or_else(|| format!("{field} must be lowercase SHA-256 hex"))
        };
        let envelope_id = check_hash("envelope_id")?;
        let object_hash = check_hash("object_hash")?;
        let payload_hash = check_hash("payload_hash")?;
        let compressed_hash = check_hash("compressed_hash")?;
        if object_hash != compressed_hash {
            return Err("object_hash must equal the compressed-file hash".to_string());
        }

        let object_path = canonical_text(params.get("object_path"), "object_path", 2_048)?;
        let p = Path::new(&object_path);
        if p.is_absolute()
            || object_path == "."
            || p.components().any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("object_path must be a safe relative path".to_string());
        }
        if !object_path.contains(&object_hash) {
            return Err("object_path must be content-addressed by object_hash".to_string());
        }

        let uncompressed_size = params
            .get("uncompressed_size")
            .and_then(strict_i64)
            .filter(|&n| (0..=(33 * 1024 * 1024)).contains(&n))
            .ok_or_else(|| "uncompressed_size exceeds its storage-v2 bound".to_string())?;
        let compressed_size = params
            .get("compressed_size")
            .and_then(strict_i64)
            .filter(|&n| (0..=(40 * 1024 * 1024)).contains(&n))
            .ok_or_else(|| "compressed_size exceeds its storage-v2 bound".to_string())?;

        let provenance_kind = params
            .get("provenance_kind")
            .and_then(Value::as_str)
            .filter(|s| {
                matches!(
                    *s,
                    "native"
                        | "legacy_source_lines"
                        | "legacy_fallback"
                        | "legacy_normalized_event"
                )
            })
            .ok_or_else(|| "provenance_kind is invalid".to_string())?
            .to_string();

        let render_state = params
            .get("render_state")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "ready" | "pending" | "failed"))
            .ok_or_else(|| "render_state is invalid".to_string())?
            .to_string();

        let Some(media_arr) = params.get("media_refs").and_then(Value::as_array) else {
            return Err("media_refs must contain at most 1000 references".to_string());
        };
        if media_arr.len() > 1_000 {
            return Err("media_refs must contain at most 1000 references".to_string());
        }
        let mut media_refs = Vec::with_capacity(media_arr.len());
        let mut seen_refs: HashSet<(String, u64, String)> = HashSet::new();
        for item in media_arr {
            let Some(obj) = item.as_object() else {
                return Err("media_refs contains an invalid reference".to_string());
            };
            if obj.len() != 4
                || !["media_hash", "source_position", "ref_key", "availability"]
                    .iter()
                    .all(|k| obj.contains_key(*k))
            {
                return Err("media_refs contains an invalid reference".to_string());
            }
            let mh = obj
                .get("media_hash")
                .and_then(Value::as_str)
                .filter(|s| is_lower_sha256(s))
                .ok_or_else(|| "media ref hash must be lowercase SHA-256 hex".to_string())?
                .to_string();
            let sp = strict_u64(obj.get("source_position"), "source_position")
                .map_err(|_| "media ref source_position is outside the envelope".to_string())?;
            if sp < range_start || sp >= range_end {
                return Err("media ref source_position is outside the envelope".to_string());
            }
            let rk = bounded_text(obj.get("ref_key"), "media ref_key", 255)?;
            let av = obj
                .get("availability")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "available" | "missing"))
                .ok_or_else(|| "media ref availability must be available or missing".to_string())?
                .to_string();
            if !seen_refs.insert((mh.clone(), sp, rk.clone())) {
                return Err("media_refs must not contain duplicates".to_string());
            }
            media_refs.push(MediaRefInput {
                media_hash: mh,
                source_position: sp,
                ref_key: rk,
                availability: av,
            });
        }

        let Some(proj_arr) = params.get("projectors").and_then(Value::as_array) else {
            return Err("projectors must contain at most 16 names".to_string());
        };
        if proj_arr.len() > 16 {
            return Err("projectors must contain at most 16 names".to_string());
        }
        let mut projectors = Vec::with_capacity(proj_arr.len());
        let mut seen_proj: HashSet<String> = HashSet::new();
        for pval in proj_arr {
            let Some(ps) = pval.as_str().filter(|s| is_valid_projector_name(s)) else {
                return Err("projector name is invalid".to_string());
            };
            if !seen_proj.insert(ps.to_string()) {
                return Err("projectors must not contain duplicates".to_string());
            }
            projectors.push(ps.to_string());
        }

        let render_manifest = match params.get("render_manifest") {
            Some(Value::Null) | None => {
                if render_state == "ready" {
                    return Err("ready render_state requires render_manifest".to_string());
                }
                None
            }
            Some(Value::Object(m)) => {
                if !matches!(render_state.as_str(), "ready" | "pending") {
                    return Err(
                        "render_manifest is allowed only for ready or pending render_state"
                            .to_string(),
                    );
                }
                Some(validate_render_manifest(m, &render_state)?)
            }
            _ => {
                return Err(
                    "render_manifest is allowed only for ready or pending render_state".to_string(),
                )
            }
        };

        let owner_id = match params.get("owner_id") {
            Some(Value::Null) | None => None,
            Some(v) => Some(canonical_text(Some(v), "owner_id", 64)?),
        };

        let (session_facts, started_at, last_activity_at, ended_at) =
            parse_session_facts(params.get("session_facts"))?;

        let mut conversation_resets = Vec::new();
        if let Some(resets_val) = params.get("conversation_resets") {
            let Some(arr) = resets_val.as_array() else {
                return Err("conversation_resets must contain at most 32 rotations".to_string());
            };
            if arr.len() > 32 {
                return Err("conversation_resets must contain at most 32 rotations".to_string());
            }
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Err("conversation_resets contains an invalid rotation".to_string());
                };
                if obj.len() != 2
                    || !obj.contains_key("previous_provider_session_id")
                    || !obj.contains_key("provider_session_id")
                {
                    return Err("conversation_resets contains an invalid rotation".to_string());
                }
                let new_id = canonical_text(
                    obj.get("provider_session_id"),
                    "provider_session_id",
                    255,
                )?;
                let prev = match obj.get("previous_provider_session_id") {
                    Some(Value::Null) | None => None,
                    Some(v) => Some(canonical_text(
                        Some(v),
                        "previous_provider_session_id",
                        255,
                    )?),
                };
                conversation_resets.push(ConversationResetInput {
                    previous_provider_session_id: prev,
                    provider_session_id: new_id,
                });
            }
        }

        let sealed_at = parse_rfc3339_utc(params.get("sealed_at"), "sealed_at")?;

        let input_link_candidates = match params.get("input_link_candidates") {
            None => None,
            Some(v) => Some(parse_input_link_candidates(v)?),
        };

        let raw_pf_items: Vec<Value> = match params.get("provider_facts") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err("provider_facts must be a list".to_string()),
        };
        let (provider_facts, dropped) = partition_provider_facts(
            &raw_pf_items,
            Some(range_start as i64),
            Some(range_end as i64),
        );
        let dropped_count = dropped.len();
        let raw_provider_facts: Vec<Value> = provider_facts
            .iter()
            .map(|f| {
                json!({
                    "kind": f.kind,
                    "source_position": f.source_position,
                    "payload": Value::Object(f.payload.clone()),
                })
            })
            .collect();

        Ok((
            RawObjectCommitInput {
                tenant_id,
                owner_id,
                session_id,
                machine_id,
                provider,
                opaque_source_id,
                source_epoch,
                predecessor_source_epoch,
                epoch_opened_at,
                range_kind,
                range_start,
                range_end,
                record_hashes,
                envelope_id,
                object_hash,
                payload_hash,
                compressed_hash,
                object_path,
                uncompressed_size,
                compressed_size,
                provenance_kind,
                render_state,
                media_refs,
                projectors,
                render_manifest,
                session_facts,
                started_at,
                last_activity_at,
                ended_at,
                sealed_at,
                conversation_resets,
                provider_facts,
                raw_provider_facts,
                input_link_candidates,
            },
            dropped_count,
        ))
    })();

    let (commit_input, dropped_count) = match parsed {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };

    let res = ctx
        .writer
        .submit(
            "storage.raw_object.commit.v2",
            writer_lane,
            deadline_mono_ns,
            move |store| store.commit_raw_object(commit_input),
        )
        .await;

    match res {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("provider_facts_dropped".to_string(), json!(dropped_count));
            }
            if v.get("identity_mismatch").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "invalid_request",
                    "envelope_id does not match the frozen v2 identity",
                    false,
                    None,
                )
            } else if v.get("session_deleted").and_then(Value::as_bool) == Some(true) {
                error_response_with_details(
                    id,
                    "session_deleted",
                    "session has a durable deletion tombstone",
                    false,
                    None,
                    json!({"deletion_revision": v.get("deletion_revision").cloned().unwrap_or(Value::Null)}),
                )
            } else if v.get("source_epoch_missing").and_then(Value::as_bool) == Some(true) {
                error_response_with_details(
                    id,
                    "source_epoch_conflict",
                    "source epoch is not registered",
                    false,
                    None,
                    json!({"reason": "source_epoch_missing"}),
                )
            } else if v.get("source_epoch_conflict").and_then(Value::as_bool) == Some(true) {
                let details = v
                    .get("conflict_details")
                    .cloned()
                    .filter(|d| d.is_object())
                    .unwrap_or_else(|| json!({}));
                error_response_with_details(
                    id,
                    "source_epoch_conflict",
                    "source range overlaps or conflicts with the registered epoch",
                    false,
                    None,
                    details,
                )
            } else if v.get("media_unavailable").and_then(Value::as_bool) == Some(true) {
                error_response_with_details(
                    id,
                    "media_unavailable",
                    "available media bytes must be durable before their transcript envelope",
                    false,
                    None,
                    json!({"media_hashes": v.get("media_hashes").cloned().unwrap_or_else(|| json!([]))}),
                )
            } else {
                ok_response(id, v)
            }
        }
        Err(e) => map_writer_err(id, e),
    }
}

#[test]
fn input_links_accept_a_full_envelope_and_validate_the_last_record() {
    let mut rows = vec![json!({
        "event_id": "event", "timestamp": "2026-01-01T00:00:00Z", "text": "hello"
    }); MAX_ENVELOPE_RECORDS];
    rows[256]["event_id"] = json!("after-boundary");
    let mut value = Value::Array(rows);
    let parsed = parse_input_link_candidates(&value).unwrap();
    assert_eq!(parsed.len(), MAX_ENVELOPE_RECORDS);
    assert_eq!(parsed[256].event_id, "after-boundary");
    let extra = value[0].clone();
    value.as_array_mut().unwrap().push(extra);
    assert!(parse_input_link_candidates(&value).is_err());
    value.as_array_mut().unwrap().pop();
    value[MAX_ENVELOPE_RECORDS - 1]["text"] = Value::Null;
    assert!(parse_input_link_candidates(&value).is_err());
}
