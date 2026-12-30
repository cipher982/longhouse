//! Store implementation for Slice 2b-W8k-b1 (`storage.raw_object.commit.v2`).
//!
//! Mirrors `IngestMixin.commit_raw_object` in `server/zerg/catalogd/store_mixins/ingest.py`.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::envelope::{
    compute_envelope_id, decode_sha256_hex, delegation_native_ids, delegation_parent_id, hex_lower,
    normalized_parent_source_id, primary_source_from_order_key, u64_key, EnvelopeIdentity,
};
use longhouse_catalog_core::launch::canonical_json_compact;
use longhouse_catalog_core::provider_facts::ValidatedProviderFact;
use longhouse_catalog_core::render_projection::{
    compare_order_key_json, encode_turn_json, fold_turn_state, fold_turn_tails, max_order_key,
    min_order_key, parse_render_order_key, KNOWN_PROJECTORS,
};
use longhouse_catalog_core::time::{format_sqlite_naive_utc, parse_sqlite_utc};
use longhouse_catalog_core::title::{sanitize_timeline_title, MAX_TITLE_ATTEMPTS};
use longhouse_catalog_core::visibility::{
    classify_provider_proof_environment, evaluate_origin_visibility, SessionVisibilityFacts,
};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::store::StoreError;
use crate::store_inputs::{link_input_receipts_in_tx, InputLinkCandidateInput};
use crate::store_launch_facts::{
    insert_provider_facts_tx, insert_provider_facts_tx_with_written,
    reconcile_delegation_from_task_notifications,
};
use crate::store_raw_lineage::{
    apply_delegation_lineage, bind_orphan_subagents_to_parent, caller_session_id,
    machine_is_automation, new_epoch_admission_conflict, raw_object_receipt_from_conn,
    resolve_session_id_by_provider_session_id, resolve_session_id_by_source_path,
    resolve_session_owner_id, retire_cursor_transcript_twin, source_epoch_conflict,
    upsert_provider_session_aliases,
};
use crate::store_render_repair::{
    advance_projector_desired_revision, promote_generation_if_covering,
    recompute_render_generation_projection,
};
use crate::store_session_facts::AGENT_FORK_SQL;
use crate::store_storage_writes::advance_transcript_revision;
use crate::store_title_dep::title_obligation_sql;
use crate::writer_runtime::CatalogWriteStore;

const SLEEP_ROW_MIN_GAP_US: i64 = 60_000_000;
const HUMAN_LAUNCH_ACTORS: &[&str] = &["human", "user"];
const SLOW_RAW_COMMIT_TX_MS: u64 = 250;

#[derive(Default)]
struct RawCommitTxTimings {
    begin_ms: u64,
    preflight_ms: u64,
    epoch_retire_ms: u64,
    raw_write_ms: u64,
    session_upsert_ms: u64,
    render_write_ms: u64,
    provider_facts_ms: u64,
    input_links_ms: u64,
    finalize_ms: u64,
    has_predecessor: bool,
    pred_envelopes: usize,
    replaced_sessions: usize,
    recomputed_projection: bool,
    exact_replay: bool,
}

struct ElapsedGuard<'a> {
    started: Instant,
    out_ms: &'a mut u64,
}

impl<'a> ElapsedGuard<'a> {
    fn new(out_ms: &'a mut u64) -> Self {
        Self {
            started: Instant::now(),
            out_ms,
        }
    }
}

impl Drop for ElapsedGuard<'_> {
    fn drop(&mut self) {
        *self.out_ms = self.started.elapsed().as_millis() as u64;
    }
}

#[derive(Debug, Clone)]
pub struct MediaRefInput {
    pub media_hash: String,
    pub source_position: u64,
    pub ref_key: String,
    pub availability: String,
}

#[derive(Debug, Clone)]
pub struct ConversationResetInput {
    pub previous_provider_session_id: Option<String>,
    pub provider_session_id: String,
}

#[derive(Debug, Clone)]
pub struct RawObjectCommitInput {
    pub tenant_id: String,
    pub owner_id: Option<String>,
    pub session_id: String,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: Uuid,
    pub predecessor_source_epoch: Option<Uuid>,
    pub epoch_opened_at: DateTime<Utc>,
    pub range_kind: String,
    pub range_start: u64,
    pub range_end: u64,
    pub record_hashes: Vec<[u8; 32]>,
    pub envelope_id: String,
    pub object_hash: String,
    pub payload_hash: String,
    pub compressed_hash: String,
    pub object_path: String,
    pub uncompressed_size: i64,
    pub compressed_size: i64,
    pub provenance_kind: String,
    pub render_state: String,
    pub media_refs: Vec<MediaRefInput>,
    pub projectors: Vec<String>,
    pub render_manifest: Option<Map<String, Value>>,
    pub session_facts: Map<String, Value>,
    pub started_at: DateTime<Utc>,
    pub last_activity_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub sealed_at: DateTime<Utc>,
    pub conversation_resets: Vec<ConversationResetInput>,
    pub provider_facts: Vec<ValidatedProviderFact>,
    pub raw_provider_facts: Vec<Value>,
    pub input_link_candidates: Option<Vec<InputLinkCandidateInput>>,
}

#[derive(Debug, Clone)]
struct ExistingSessionRow {
    tenant_id: String,
    owner_id: Option<String>,
    provider: String,
    provider_session_id: Option<String>,
    origin_kind: Option<String>,
    launch_actor: Option<String>,
    launch_surface: Option<String>,
    render_state: String,
    current_render_generation: Option<String>,
    media_state: String,
    missing_media_hashes_json: Option<String>,
    started_at: Option<String>,
    last_activity_at: Option<String>,
    user_messages: i64,
    assistant_messages: i64,
    tool_calls: i64,
    semantic_projection_version: i64,
    summary_title: Option<String>,
    first_user_message_preview: Option<String>,
    turn_state: Option<String>,
    transcript_revision: i64,
    is_subagent: i64,
    subagent_parent_provider_session_id: Option<String>,
    subagent_parent_session_id: Option<String>,
}

#[derive(Debug, Clone)]
struct LiveCatalogRow {
    environment: Option<String>,
    project: Option<String>,
    cwd: Option<String>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    origin_kind: Option<String>,
    launch_actor: Option<String>,
    launch_surface: Option<String>,
    user_hidden_from_timeline: i64,
    user_hidden_at: Option<String>,
    notification_muted: i64,
    anchor_title: Option<String>,
    anchor_title_source: Option<String>,
    summary_title: Option<String>,
}

#[derive(Debug, Clone)]
struct ExistingGenRow {
    session_id: String,
    parser_revision: String,
    ordering_revision: String,
    state: String,
    source_chain_hash: String,
    object_count: i64,
    event_count: i64,
    first_order_key: Option<String>,
    last_order_key: Option<String>,
}

fn session_keeps_published_render(
    conn: &Connection,
    existing: Option<&ExistingSessionRow>,
) -> Result<bool, StoreError> {
    let Some(sess) = existing else {
        return Ok(false);
    };
    if sess.render_state != "ready" {
        return Ok(false);
    }
    let Some(ref gen_id) = sess.current_render_generation else {
        return Ok(false);
    };
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM render_objects ro \
             JOIN render_generations rg ON rg.generation_id = ro.generation_id \
             WHERE ro.generation_id = ?1 AND ro.retired_at IS NULL AND rg.state = 'current' \
             LIMIT 1",
            params![gen_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(found.is_some())
}

#[allow(clippy::too_many_arguments)]
fn compute_render_append(
    conn: &Connection,
    render_manifest: Option<&Map<String, Value>>,
    publish_render: bool,
    promoted: bool,
    has_predecessor: bool,
    existing_session: Option<&ExistingSessionRow>,
    existing_generation: Option<&ExistingGenRow>,
    session_key: &str,
    epoch_key: &str,
    range_start: u64,
    range_end: u64,
    owner_id: Option<&str>,
) -> Result<Value, StoreError> {
    let Some(rm) = render_manifest else {
        return Ok(json!("no_render"));
    };
    if !publish_render || promoted {
        return Ok(json!("render_not_served"));
    }
    let (Some(ex_sess), Some(ex_gen)) = (existing_session, existing_generation) else {
        return Ok(json!("new_transcript"));
    };
    let gen_key = rm
        .get("generation_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if ex_sess.current_render_generation.as_deref() != Some(gen_key) {
        return Ok(json!("new_generation"));
    }
    if ex_gen.state != "current" {
        return Ok(json!("new_generation"));
    }
    if has_predecessor {
        return Ok(json!("source_replaced"));
    }
    let previous_last = ex_gen.last_order_key.as_deref();
    let first = rm.get("first_order_key").and_then(Value::as_str);
    let primary = primary_source_from_order_key(ex_gen.first_order_key.as_deref());
    if let (Some(f), Some(prim)) = (first, primary) {
        if primary_source_from_order_key(Some(f)) != Some(prim) {
            return Ok(json!("secondary_source"));
        }
    }
    if let (Some(f), Some(prev)) = (first, previous_last) {
        if f == prev || max_order_key(Some(prev), Some(f)).as_deref() != Some(f) {
            return Ok(json!("out_of_order"));
        }
    }
    let shared: Option<i64> = conn
        .query_row(
            "SELECT id FROM session_provider_facts \
             WHERE session_id = ?1 AND source_epoch != ?2 \
               AND source_position >= ?3 AND source_position <= ?4 LIMIT 1",
            params![session_key, epoch_key, range_start as i64, range_end as i64],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if shared.is_some() {
        return Ok(json!("shared_positions"));
    }
    if let (Some(prev), Some(f)) = (previous_last, first) {
        let prev_us = serde_json::from_str::<Value>(prev)
            .ok()
            .and_then(|v| v.as_array().and_then(|a| a.first()).and_then(Value::as_i64));
        let first_us = serde_json::from_str::<Value>(f)
            .ok()
            .and_then(|v| v.as_array().and_then(|a| a.first()).and_then(Value::as_i64));
        if let (Some(pu), Some(fu)) = (prev_us, first_us) {
            if fu - pu > SLEEP_ROW_MIN_GAP_US {
                if let Some(oid) = owner_id.and_then(|s| s.parse::<i64>().ok()) {
                    let first_dt = DateTime::<Utc>::from_timestamp_micros(fu);
                    let prev_dt = DateTime::<Utc>::from_timestamp_micros(pu)
                        .map(|d| d - Duration::minutes(2));
                    if let (Some(fdt), Some(pdt)) = (first_dt, prev_dt) {
                        let slept: Option<i64> = conn
                            .query_row(
                                "SELECT id FROM machine_sleeps \
                                 WHERE owner_id = ?1 AND slept_at <= ?2 AND woke_at >= ?3 LIMIT 1",
                                params![
                                    oid,
                                    format_sqlite_naive_utc(fdt),
                                    format_sqlite_naive_utc(pdt)
                                ],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(StoreError::from)?;
                        if slept.is_some() {
                            return Ok(json!("machine_slept"));
                        }
                    }
                }
            }
        }
    }
    Ok(json!({
        "generation_id": gen_key,
        "previous_transcript_revision": ex_sess.transcript_revision,
        "events_added": rm.get("event_count").and_then(Value::as_i64).unwrap_or(0),
    }))
}

// A managed binding may replace a shadow parent after a child has already
// linked to it. A path can be reused across conversations. Require both
// the predecessor epoch and a unique native identity.
fn rebind_predecessor_children(
    conn: &Connection,
    input: &RawObjectCommitInput,
    owner_id: Option<&str>,
    retired_predecessors: &[String],
    commit_seq: i64,
    commit_ts: &str,
) -> Result<(), StoreError> {
    let Some(owner) = owner_id else {
        return Ok(());
    };
    let Some(native) = input
        .session_facts
        .get("provider_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let canonical = resolve_session_id_by_provider_session_id(
        conn,
        &input.provider,
        native,
        Some(owner),
        &input.machine_id,
    )?;
    if canonical.as_deref() != Some(input.session_id.as_str()) {
        return Ok(());
    }
    for prior in retired_predecessors {
        conn.execute(
            "UPDATE sessions SET subagent_parent_session_id = ?1, commit_seq = ?2, updated_at = ?3 \
             WHERE subagent_parent_session_id = ?4 AND subagent_parent_provider_session_id = ?5 \
               AND provider = ?6 AND machine_id = ?7 AND owner_id = ?8 AND tenant_id = ?9 \
               AND session_id != ?1 AND is_subagent = 1 \
               AND raw_state != 'retired' AND render_state != 'retired' \
               AND EXISTS (SELECT 1 FROM sessions p WHERE p.session_id = ?4 \
                 AND p.provider_session_id = ?5 AND p.provider = ?6 AND p.machine_id = ?7 \
                 AND p.owner_id = ?8 AND p.tenant_id = ?9)",
            params![input.session_id, commit_seq, commit_ts, prior, native,
                    input.provider, input.machine_id, owner, input.tenant_id],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}

impl CatalogWriteStore {
    pub fn commit_raw_object(&mut self, input: RawObjectCommitInput) -> Result<Value, StoreError> {
        let identity = EnvelopeIdentity {
            tenant_id: &input.tenant_id,
            machine_id: &input.machine_id,
            provider: &input.provider,
            opaque_source_id: &input.opaque_source_id,
            source_epoch: input.source_epoch,
            range_kind: &input.range_kind,
            range_start: input.range_start,
            range_end: input.range_end,
            record_hashes: &input.record_hashes,
        };
        let computed = match compute_envelope_id(&identity) {
            Ok(id) => id,
            Err(_) => return Ok(json!({"identity_mismatch": true})),
        };
        if computed != input.envelope_id {
            return Ok(json!({"identity_mismatch": true}));
        }

        let session_key = input.session_id.clone();
        let epoch_key = input.source_epoch.hyphenated().to_string();
        let expected_predecessor = input
            .predecessor_source_epoch
            .map(|u| u.hyphenated().to_string());

        let mut rh_hasher = Sha256::new();
        for h in &input.record_hashes {
            rh_hasher.update(h);
        }
        let record_hashes_hash = hex_lower(&rh_hasher.finalize());

        let media_refs_vals: Vec<Value> = input
            .media_refs
            .iter()
            .map(|r| {
                json!({
                    "availability": r.availability,
                    "media_hash": r.media_hash,
                    "ref_key": r.ref_key,
                    "source_position": r.source_position,
                })
            })
            .collect();
        let canonical_media_refs = canonical_json_compact(&Value::Array(media_refs_vals));
        let media_refs_hash = hex_lower(&Sha256::digest(canonical_media_refs.as_bytes()));
        let range_start_key = u64_key(input.range_start);
        let range_end_key = u64_key(input.range_end);
        let record_count = input.record_hashes.len() as i64;

        let tx_start = Instant::now();
        let mut timings = RawCommitTxTimings::default();
        let mut body_ms: u64 = 0;

        let result = self.with_write_tx(|conn| {
            timings.begin_ms = tx_start.elapsed().as_millis() as u64;
            let _body_guard = ElapsedGuard::new(&mut body_ms);
            let mut phase_start = Instant::now();

            // 1. Tombstone check
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    params![session_key],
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

            // 2. Existing envelope (exact replay or conflict)
            let existing_raw: Option<(
                String,
                String,
                String,
                String,
                String,
                String,
                String,
                String,
                i64,
                String,
                String,
                Option<String>,
                Option<i64>,
            )> = conn
                .query_row(
                    "SELECT tenant_id, machine_id, provider, opaque_source_id, source_epoch, \
                            range_kind, range_start, range_end, record_count, record_hashes_hash, \
                            media_refs_hash, retired_at, retirement_revision \
                     FROM raw_objects WHERE envelope_id = ?1",
                    params![input.envelope_id],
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
                            r.get(11)?,
                            r.get(12)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some(ex) = existing_raw {
                let retired = ex.11.is_some() || ex.12.is_some();
                let matches = ex.0 == input.tenant_id
                    && ex.1 == input.machine_id
                    && ex.2 == input.provider
                    && ex.3 == input.opaque_source_id
                    && ex.4 == epoch_key
                    && ex.5 == input.range_kind
                    && ex.6 == range_start_key
                    && ex.7 == range_end_key
                    && ex.8 == record_count
                    && ex.9 == record_hashes_hash
                    && ex.10 == media_refs_hash;
                if retired || !matches {
                    return source_epoch_conflict(conn, None);
                }
                let replay_now = Utc::now();
                let cur_cseq = Self::current_commit_seq(conn)?;
                if insert_provider_facts_tx(
                    conn,
                    &session_key,
                    &epoch_key,
                    &input.provider_facts,
                    cur_cseq,
                    replay_now,
                )? > 0
                {
                    let new_cseq = Self::advance_commit_seq(conn, replay_now)?;
                    advance_transcript_revision(conn, &[session_key.clone()], new_cseq)?;
                }
                reconcile_delegation_from_task_notifications(
                    conn,
                    &session_key,
                    &input.provider_facts,
                    None,
                    replay_now,
                )?;
                let existing_owner: Option<String> = conn
                    .query_row(
                        "SELECT owner_id FROM sessions WHERE session_id = ?1",
                        params![session_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                    .flatten();
                let exact_owner = existing_owner
                    .or_else(|| input.owner_id.clone())
                    .filter(|s| !s.is_empty());
                let exact_native_ids =
                    delegation_native_ids(&input.raw_provider_facts, &input.session_facts);
                upsert_provider_session_aliases(
                    conn,
                    &session_key,
                    &input.provider,
                    &exact_native_ids,
                    input.last_activity_at,
                )?;
                let cseq_now = Self::current_commit_seq(conn)?;
                apply_delegation_lineage(
                    conn,
                    &session_key,
                    &input.provider,
                    exact_owner.as_deref(),
                    &input.machine_id,
                    &exact_native_ids,
                    &input.raw_provider_facts,
                    &input.session_facts,
                    cseq_now,
                    Utc::now(),
                )?;
                let receipt = raw_object_receipt_from_conn(conn, &input.envelope_id)?;
                timings.exact_replay = true;
                timings.preflight_ms = phase_start.elapsed().as_millis() as u64;
                return Ok(json!({
                    "created": false,
                    "exact_replay": true,
                    "receipt": receipt,
                }));
            }

            // 3. Media refs validation
            let referenced_hashes: Vec<String> = input
                .media_refs
                .iter()
                .map(|r| r.media_hash.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut media_by_hash: HashMap<String, String> = HashMap::new();
            if !referenced_hashes.is_empty() {
                let ph = vec!["?"; referenced_hashes.len()].join(",");
                let sql = format!(
                    "SELECT media_hash, state FROM media_objects WHERE media_hash IN ({ph})"
                );
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params_from_iter(referenced_hashes.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (h, st) = r.map_err(StoreError::from)?;
                    media_by_hash.insert(h, st);
                }
            }
            let unavailable: Vec<String> = input
                .media_refs
                .iter()
                .filter(|r| {
                    r.availability == "available"
                        && media_by_hash.get(&r.media_hash).map(String::as_str) != Some("present")
                })
                .map(|r| r.media_hash.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !unavailable.is_empty() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "media_unavailable": true,
                    "media_hashes": unavailable,
                    "commit_seq": cseq.to_string(),
                }));
            }
            let missing_media_hashes: Vec<String> = input
                .media_refs
                .iter()
                .filter(|r| {
                    r.availability == "missing"
                        && media_by_hash.get(&r.media_hash).map(String::as_str) != Some("present")
                })
                .map(|r| r.media_hash.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let media_state = if missing_media_hashes.is_empty() {
                "complete"
            } else {
                "missing"
            };
            let missing_json =
                serde_json::to_string(&missing_media_hashes).unwrap_or_else(|_| "[]".to_string());

            // 4. Existing session & live catalog lookup + fencing
            let existing_session: Option<ExistingSessionRow> = conn
                .query_row(
                    "SELECT tenant_id, owner_id, provider, provider_session_id, origin_kind, \
                            launch_actor, launch_surface, render_state, current_render_generation, \
                            media_state, missing_media_hashes_json, started_at, last_activity_at, \
                            user_messages, assistant_messages, tool_calls, \
                            COALESCE(semantic_projection_version, 0), summary_title, \
                            first_user_message_preview, turn_state, COALESCE(transcript_revision, 0), \
                            COALESCE(is_subagent, 0), subagent_parent_provider_session_id, \
                            subagent_parent_session_id \
                     FROM sessions WHERE session_id = ?1",
                    params![session_key],
                    |r| {
                        Ok(ExistingSessionRow {
                            tenant_id: r.get(0)?,
                            owner_id: r.get(1)?,
                            provider: r.get(2)?,
                            provider_session_id: r.get(3)?,
                            origin_kind: r.get(4)?,
                            launch_actor: r.get(5)?,
                            launch_surface: r.get(6)?,
                            render_state: r.get(7)?,
                            current_render_generation: r.get(8)?,
                            media_state: r.get(9)?,
                            missing_media_hashes_json: r.get(10)?,
                            started_at: r.get(11)?,
                            last_activity_at: r.get(12)?,
                            user_messages: r.get(13)?,
                            assistant_messages: r.get(14)?,
                            tool_calls: r.get(15)?,
                            semantic_projection_version: r.get(16)?,
                            summary_title: r.get(17)?,
                            first_user_message_preview: r.get(18)?,
                            turn_state: r.get(19)?,
                            transcript_revision: r.get(20)?,
                            is_subagent: r.get(21)?,
                            subagent_parent_provider_session_id: r.get(22)?,
                            subagent_parent_session_id: r.get(23)?,
                        })
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let live_catalog: Option<LiveCatalogRow> = conn
                .query_row(
                    "SELECT environment, project, cwd, git_repo, git_branch, origin_kind, \
                            launch_actor, launch_surface, \
                            COALESCE(user_hidden_from_timeline, 0), user_hidden_at, \
                            COALESCE(notification_muted, 0), anchor_title, \
                            anchor_title_source, summary_title \
                     FROM live_session_catalog WHERE session_id = ?1",
                    params![session_key],
                    |r| {
                        Ok(LiveCatalogRow {
                            environment: r.get(0)?,
                            project: r.get(1)?,
                            cwd: r.get(2)?,
                            git_repo: r.get(3)?,
                            git_branch: r.get(4)?,
                            origin_kind: r.get(5)?,
                            launch_actor: r.get(6)?,
                            launch_surface: r.get(7)?,
                            user_hidden_from_timeline: r.get(8)?,
                            user_hidden_at: r.get(9)?,
                            notification_muted: r.get(10)?,
                            anchor_title: r.get(11)?,
                            anchor_title_source: r.get(12)?,
                            summary_title: r.get(13)?,
                        })
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let live_console_session = live_catalog
                .as_ref()
                .filter(|c| c.origin_kind.as_deref() == Some("console"));

            let mut effective_owner_id = input.owner_id.clone();
            if existing_session.is_none() {
                let resolved_owner = resolve_session_owner_id(conn, &session_key)?;
                if let (Some(ref req_oid), Some(ref res_oid)) = (&input.owner_id, &resolved_owner) {
                    if req_oid != res_oid {
                        return source_epoch_conflict(
                            conn,
                            Some(json!({"reason": "session_owner_conflict"})),
                        );
                    }
                }
                if input.owner_id.is_none() {
                    effective_owner_id = resolved_owner;
                }
            }

            if let Some(ref ex_sess) = existing_session {
                let legacy_antigravity_alias = ex_sess.provider.trim().eq_ignore_ascii_case("gemini")
                    && input.provider.trim().eq_ignore_ascii_case("antigravity");
                if ex_sess.tenant_id != input.tenant_id
                    || (ex_sess.provider != input.provider && !legacy_antigravity_alias)
                {
                    return source_epoch_conflict(
                        conn,
                        Some(json!({
                            "reason": "session_identity_conflict",
                            "existing_tenant_id": ex_sess.tenant_id,
                            "requested_tenant_id": input.tenant_id,
                            "existing_provider": ex_sess.provider,
                            "requested_provider": input.provider,
                        })),
                    );
                }
                if let (Some(ref ex_oid), Some(ref req_oid)) = (&ex_sess.owner_id, &input.owner_id)
                {
                    if ex_oid != req_oid {
                        return source_epoch_conflict(
                            conn,
                            Some(json!({"reason": "session_owner_conflict"})),
                        );
                    }
                }
            }

            // 5. Render manifest conflict checks
            let mut existing_generation: Option<ExistingGenRow> = None;
            if let Some(ref rm) = input.render_manifest {
                let gen_key = rm.get("generation_id").and_then(Value::as_str).unwrap_or_default();
                let parser_rev = rm.get("parser_revision").and_then(Value::as_str).unwrap_or_default();
                let order_rev = rm.get("ordering_revision").and_then(Value::as_str).unwrap_or_default();
                let obj_id = rm.get("object_id").and_then(Value::as_str).unwrap_or_default();

                existing_generation = conn
                    .query_row(
                        "SELECT session_id, parser_revision, ordering_revision, state, \
                                source_chain_hash, object_count, event_count, \
                                first_order_key, last_order_key \
                         FROM render_generations WHERE generation_id = ?1",
                        params![gen_key],
                        |r| {
                            Ok(ExistingGenRow {
                                session_id: r.get(0)?,
                                parser_revision: r.get(1)?,
                                ordering_revision: r.get(2)?,
                                state: r.get(3)?,
                                source_chain_hash: r.get(4)?,
                                object_count: r.get(5)?,
                                event_count: r.get(6)?,
                                first_order_key: r.get(7)?,
                                last_order_key: r.get(8)?,
                            })
                        },
                    )
                    .optional()
                    .map_err(StoreError::from)?;

                let rev_gen: Option<String> = conn
                    .query_row(
                        "SELECT generation_id FROM render_generations \
                         WHERE session_id = ?1 AND parser_revision = ?2 AND ordering_revision = ?3",
                        params![session_key, parser_rev, order_rev],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(ref ex_gen_id) = rev_gen {
                    if ex_gen_id != gen_key {
                        return source_epoch_conflict(
                            conn,
                            Some(json!({
                                "reason": "render_generation_revision_conflict",
                                "existing_generation_id": ex_gen_id,
                                "requested_generation_id": gen_key,
                                "parser_revision": parser_rev,
                                "ordering_revision": order_rev,
                            })),
                        );
                    }
                }
                if let Some(ref eg) = existing_generation {
                    if eg.session_id != session_key
                        || eg.parser_revision != parser_rev
                        || eg.ordering_revision != order_rev
                        || eg.state == "failed"
                    {
                        return source_epoch_conflict(conn, None);
                    }
                }
                let existing_render: Option<String> = conn
                    .query_row(
                        "SELECT object_id FROM render_objects \
                         WHERE object_id = ?1 OR (generation_id = ?2 AND source_envelope_id = ?3) LIMIT 1",
                        params![obj_id, gen_key, input.envelope_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if existing_render.is_some() {
                    return source_epoch_conflict(conn, None);
                }
            }

            // 6. Source epoch check & range contiguity
            let epoch_row: Option<(
                String,
                String,
                String,
                String,
                String,
                String,
                Option<String>,
                String,
                String,
                i64,
            )> = conn
                .query_row(
                    "SELECT tenant_id, machine_id, provider, opaque_source_id, range_kind, \
                            state, predecessor_source_epoch, opened_at, accepted_through, \
                            COALESCE(object_count, 0) \
                     FROM source_epochs WHERE source_epoch = ?1",
                    params![epoch_key],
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

            let epoch_is_new = epoch_row.is_none();
            let mut has_predecessor = false;
            let accepted_through: String;
            let mut existing_epoch_obj_count: i64 = 0;

            if epoch_is_new {
                let (conflict, pred_ok) = new_epoch_admission_conflict(
                    conn,
                    &input.tenant_id,
                    &input.machine_id,
                    &input.provider,
                    &input.opaque_source_id,
                    expected_predecessor.as_deref(),
                )?;
                if let Some(c) = conflict {
                    return Ok(c);
                }
                has_predecessor = pred_ok;
                accepted_through = range_start_key.clone();
            } else {
                let er = epoch_row.as_ref().unwrap();
                existing_epoch_obj_count = er.9;
                let opened_matches =
                    parse_sqlite_utc(&er.7)
                        // Stored at microsecond precision; a Machine Agent sends nanoseconds.
                        .map(|dt| dt.timestamp_micros() == input.epoch_opened_at.timestamp_micros())
                        .unwrap_or(false);
                if er.0 != input.tenant_id
                    || er.1 != input.machine_id
                    || er.2 != input.provider
                    || er.3 != input.opaque_source_id
                    || er.4 != input.range_kind
                    || er.6 != expected_predecessor
                    || !opened_matches
                    || er.5 != "open"
                {
                    return source_epoch_conflict(conn, None);
                }
                let linked_session: Option<String> = conn
                    .query_row(
                        "SELECT session_id FROM raw_objects WHERE source_epoch = ?1 LIMIT 1",
                        params![epoch_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(ref ls) = linked_session {
                    if ls != &session_key {
                        return source_epoch_conflict(conn, None);
                    }
                }
                let last_range_end: Option<String> = conn
                    .query_row(
                        "SELECT range_end FROM raw_objects \
                         WHERE source_epoch = ?1 AND retired_at IS NULL \
                         ORDER BY range_start DESC, range_end DESC LIMIT 1",
                        params![epoch_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                accepted_through = if last_range_end.is_none() && er.9 == 0 {
                    range_start_key.clone()
                } else {
                    last_range_end.clone().unwrap_or_else(|| er.8.clone())
                };
                if last_range_end.is_some() && accepted_through != er.8 {
                    conn.execute(
                        "UPDATE source_epochs SET accepted_through = ?1, updated_at = ?2 \
                         WHERE source_epoch = ?3",
                        params![accepted_through, format_sqlite_naive_utc(Utc::now()), epoch_key],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            let accepted_num: u64 = accepted_through.parse().unwrap_or(0);
            let same_range: Option<String> = conn
                .query_row(
                    "SELECT envelope_id FROM raw_objects \
                     WHERE source_epoch = ?1 AND range_start = ?2 AND range_end = ?3 LIMIT 1",
                    params![epoch_key, range_start_key, range_end_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some(sr_env) = same_range {
                return source_epoch_conflict(
                    conn,
                    Some(json!({
                        "reason": "same_range_different_identity",
                        "accepted_through": accepted_num.to_string(),
                        "requested_range_start": input.range_start.to_string(),
                        "requested_range_end": input.range_end.to_string(),
                        "overlapping_envelope_ids": [sr_env],
                    })),
                );
            }
            if range_start_key != accepted_through {
                let reason = if range_start_key < accepted_through {
                    "range_overlap"
                } else {
                    "range_gap"
                };
                return source_epoch_conflict(
                    conn,
                    Some(json!({
                        "reason": reason,
                        "accepted_through": accepted_num.to_string(),
                        "requested_range_start": input.range_start.to_string(),
                        "requested_range_end": input.range_end.to_string(),
                        "overlapping_envelope_ids": [],
                    })),
                );
            }
            if input.range_start < input.range_end {
                let overlap: Option<String> = conn
                    .query_row(
                        "SELECT envelope_id FROM raw_objects \
                         WHERE source_epoch = ?1 AND range_start < ?2 AND range_end > ?3 LIMIT 1",
                        params![epoch_key, range_end_key, range_start_key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(ov_env) = overlap {
                    return source_epoch_conflict(
                        conn,
                        Some(json!({
                            "reason": "range_overlap",
                            "accepted_through": accepted_num.to_string(),
                            "requested_range_start": input.range_start.to_string(),
                            "requested_range_end": input.range_end.to_string(),
                            "overlapping_envelope_ids": [ov_env],
                        })),
                    );
                }
            }

            // 7. Commit writes
            let commit_time = Utc::now();
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            timings.preflight_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();

            let mut retired_predecessors = Vec::new();
            if epoch_is_new {
                if has_predecessor {
                    timings.has_predecessor = true;
                    let pred_key = expected_predecessor.as_deref().unwrap();
                    let opened_ts = format_sqlite_naive_utc(input.epoch_opened_at);
                    conn.execute(
                        "UPDATE source_epochs SET state = 'closed', replaced_by_source_epoch = ?1, \
                         closed_at = ?2, close_reason = 'replaced', closed_commit_seq = ?3, \
                         updated_at = ?4 WHERE source_epoch = ?5",
                        params![epoch_key, opened_ts, commit_seq, commit_ts, pred_key],
                    )
                    .map_err(StoreError::from)?;

                    let pred_envelopes: Vec<String> = {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT envelope_id FROM raw_objects WHERE source_epoch = ?1",
                            )
                            .map_err(StoreError::from)?;
                        let rows = stmt
                            .query_map(params![pred_key], |r| r.get(0))
                            .map_err(StoreError::from)?;
                        rows.collect::<Result<Vec<_>, _>>()
                            .map_err(StoreError::from)?
                    };
                    let replaced_sessions: Vec<String> = {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT DISTINCT session_id FROM raw_objects \
                                 WHERE source_epoch = ?1 AND retired_at IS NULL AND session_id != ?2",
                            )
                            .map_err(StoreError::from)?;
                        let rows = stmt
                            .query_map(params![pred_key, session_key], |r| r.get(0))
                            .map_err(StoreError::from)?;
                        rows.collect::<Result<Vec<_>, _>>()
                            .map_err(StoreError::from)?
                    };
                    timings.pred_envelopes = pred_envelopes.len();
                    timings.replaced_sessions = replaced_sessions.len();

                    conn.execute(
                        "UPDATE raw_objects SET retired_at = ?1, retirement_revision = ?2 \
                         WHERE source_epoch = ?3 AND retired_at IS NULL",
                        params![commit_ts, commit_seq, pred_key],
                    )
                    .map_err(StoreError::from)?;

                    for chunk in pred_envelopes.chunks(500) {
                        let ph = vec!["?"; chunk.len()].join(",");
                        let mut p1: Vec<rusqlite::types::Value> =
                            vec![commit_ts.clone().into(), commit_seq.into()];
                        for eid in chunk {
                            p1.push(eid.clone().into());
                        }
                        conn.execute(
                            &format!(
                                "UPDATE render_objects SET retired_at = ?1, retirement_revision = ?2 \
                                 WHERE source_envelope_id IN ({ph}) AND retired_at IS NULL"
                            ),
                            params_from_iter(p1.iter()),
                        )
                        .map_err(StoreError::from)?;

                        let mut p2: Vec<rusqlite::types::Value> =
                            vec![commit_ts.clone().into(), commit_seq.into()];
                        for eid in chunk {
                            p2.push(eid.clone().into());
                        }
                        conn.execute(
                            &format!(
                                "UPDATE session_media_refs SET state = 'retired', retired_at = ?1, \
                                 deletion_revision = ?2, commit_seq = ?2 \
                                 WHERE envelope_id IN ({ph}) AND state = 'active'"
                            ),
                            params_from_iter(p2.iter()),
                        )
                        .map_err(StoreError::from)?;
                    }

                    conn.execute(
                        "DELETE FROM session_provider_facts WHERE source_epoch = ?1",
                        params![pred_key],
                    )
                    .map_err(StoreError::from)?;

                    if let Some(moved_nid) = input
                        .session_facts
                        .get("provider_session_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if !replaced_sessions.is_empty() {
                            let ph = vec!["?"; replaced_sessions.len()].join(",");
                            let mut p: Vec<rusqlite::types::Value> = vec![
                                input.provider.clone().into(),
                                moved_nid.to_string().into(),
                            ];
                            for rsid in &replaced_sessions {
                                p.push(rsid.clone().into());
                            }
                            conn.execute(
                                &format!(
                                    "DELETE FROM live_session_thread_aliases \
                                     WHERE provider = ?1 AND alias_kind = 'provider_session_id' \
                                       AND alias_value = ?2 \
                                       AND thread_id IN (SELECT id FROM live_session_threads WHERE session_id IN ({ph}))"
                                ),
                                params_from_iter(p.iter()),
                            )
                            .map_err(StoreError::from)?;
                        }
                    }

                    for rsid in &replaced_sessions {
                        let has_active: Option<String> = conn
                            .query_row(
                                "SELECT envelope_id FROM raw_objects \
                                 WHERE session_id = ?1 AND retired_at IS NULL LIMIT 1",
                                params![rsid],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(StoreError::from)?;
                        if has_active.is_none() {
                            retired_predecessors.push(rsid.clone());
                            conn.execute(
                                "UPDATE sessions SET hidden_from_default_timeline = 1, \
                                 raw_state = 'retired', render_state = 'retired', \
                                 commit_seq = ?1, updated_at = ?2 WHERE session_id = ?3",
                                params![commit_seq, commit_ts, rsid],
                            )
                            .map_err(StoreError::from)?;
                            conn.execute(
                                "UPDATE render_generations SET state = 'superseded', \
                                 superseded_at = ?1, commit_seq = ?2, updated_at = ?1 \
                                 WHERE session_id = ?3 AND state = 'current'",
                                params![commit_ts, commit_seq, rsid],
                            )
                            .map_err(StoreError::from)?;
                            for proj in KNOWN_PROJECTORS {
                                conn.execute(
                                    "UPDATE projector_state SET desired_revision = ?1, \
                                     desired_at = ?2, claimed_revision = NULL, claim_token = NULL, \
                                     worker_id = NULL, claim_expires_at = NULL, status = 'idle', \
                                     retry_at = NULL, commit_seq = ?1, updated_at = ?2 \
                                     WHERE projector = ?3 AND session_id = ?4",
                                    params![commit_seq, commit_ts, proj, rsid],
                                )
                                .map_err(StoreError::from)?;
                            }
                        }
                    }
                    timings.epoch_retire_ms = phase_start.elapsed().as_millis() as u64;
                    phase_start = Instant::now();
                }

                conn.execute(
                    "INSERT INTO source_epochs ( \
                        source_epoch, tenant_id, machine_id, provider, opaque_source_id, \
                        range_kind, state, predecessor_source_epoch, accepted_through, \
                        object_count, commit_seq, opened_at, created_at, updated_at \
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7, ?8, 1, ?9, ?10, ?11, ?11)",
                    params![
                        epoch_key,
                        input.tenant_id,
                        input.machine_id,
                        input.provider,
                        input.opaque_source_id,
                        input.range_kind,
                        expected_predecessor,
                        range_end_key,
                        commit_seq,
                        format_sqlite_naive_utc(input.epoch_opened_at),
                        commit_ts,
                    ],
                )
                .map_err(StoreError::from)?;
            }

            // Insert raw_objects row
            conn.execute(
                "INSERT INTO raw_objects ( \
                    envelope_id, tenant_id, session_id, machine_id, provider, opaque_source_id, \
                    source_epoch, range_kind, range_start, range_end, record_count, \
                    record_hashes_hash, object_hash, payload_hash, compressed_hash, object_path, \
                    uncompressed_size, compressed_size, provenance_kind, media_refs_hash, \
                    sealed_at, render_state, media_state, missing_media_hashes_json, \
                    commit_seq, created_at \
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
                           ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
                params![
                    input.envelope_id,
                    input.tenant_id,
                    session_key,
                    input.machine_id,
                    input.provider,
                    input.opaque_source_id,
                    epoch_key,
                    input.range_kind,
                    range_start_key,
                    range_end_key,
                    record_count,
                    record_hashes_hash,
                    input.object_hash,
                    input.payload_hash,
                    input.compressed_hash,
                    input.object_path,
                    input.uncompressed_size,
                    input.compressed_size,
                    input.provenance_kind,
                    media_refs_hash,
                    format_sqlite_naive_utc(input.sealed_at),
                    input.render_state,
                    media_state,
                    missing_json,
                    commit_seq,
                    commit_ts,
                ],
            )
            .map_err(StoreError::from)?;

            for mh in &missing_media_hashes {
                if !media_by_hash.contains_key(mh) {
                    conn.execute(
                        "INSERT INTO media_objects ( \
                            media_hash, state, mime_type, byte_size, object_path, commit_seq, \
                            observed_at, verified_at, deleted_at, created_at, updated_at \
                         ) VALUES (?1, 'missing', NULL, NULL, NULL, ?2, ?3, NULL, NULL, ?3, ?3)",
                        params![mh, commit_seq, commit_ts],
                    )
                    .map_err(StoreError::from)?;
                }
            }
            for mref in &input.media_refs {
                conn.execute(
                    "INSERT INTO session_media_refs ( \
                        session_id, media_hash, envelope_id, ref_key, state, commit_seq, created_at \
                     ) VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6)",
                    params![
                        session_key,
                        mref.media_hash,
                        input.envelope_id,
                        mref.ref_key,
                        commit_seq,
                        commit_ts,
                    ],
                )
                .map_err(StoreError::from)?;
            }

            if !epoch_is_new {
                conn.execute(
                    "UPDATE source_epochs SET accepted_through = ?1, object_count = ?2, \
                     updated_at = ?3 WHERE source_epoch = ?4",
                    params![range_end_key, existing_epoch_obj_count + 1, commit_ts, epoch_key],
                )
                .map_err(StoreError::from)?;
            }

            // 8. Compute session_values
            timings.raw_write_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            let sf = &input.session_facts;
            let sf_str = |k: &str| sf.get(k).and_then(Value::as_str).map(ToString::to_string);
            let s_provider_session_id = sf_str("provider_session_id").or_else(|| {
                existing_session
                    .as_ref()
                    .and_then(|e| e.provider_session_id.clone())
            });
            let mut s_environment = sf_str("environment").unwrap_or_else(|| "development".to_string());
            let mut s_project = sf_str("project");
            let mut s_cwd = sf_str("cwd");
            let mut s_git_repo = sf_str("git_repo");
            let mut s_git_branch = sf_str("git_branch");
            let s_provider_version = sf_str("provider_version");
            let mut s_ended_at = input.ended_at;
            let mut s_origin_kind = sf_str("origin_kind");
            let mut s_launch_actor = sf_str("launch_actor");
            let mut s_launch_surface = sf_str("launch_surface");
            let mut s_render_state: Option<String> = Some(input.render_state.clone());

            // Launch provenance is sticky: a recorded actor (managed launch, Console
            // session, or the provider) is never overwritten and an actor-less envelope
            // never clears one. Only a session with no provenance at all, on a machine
            // credential marked automation, is stamped "automation" (which hides it by
            // default); origin_kind and launch_surface are left alone.
            if s_launch_actor.as_deref().unwrap_or("").is_empty() {
                let recorded_actor = existing_session
                    .as_ref()
                    .and_then(|e| e.launch_actor.clone().filter(|s| !s.is_empty()))
                    .map(|a| {
                        (
                            a,
                            existing_session.as_ref().and_then(|e| e.launch_surface.clone()),
                        )
                    })
                    .or_else(|| {
                        live_catalog
                            .as_ref()
                            .and_then(|c| c.launch_actor.clone().filter(|s| !s.is_empty()))
                            .map(|a| (a, live_catalog.as_ref().and_then(|c| c.launch_surface.clone())))
                    });
                if let Some((act, surf)) = recorded_actor {
                    s_launch_actor = Some(act);
                    if s_launch_surface.is_none() {
                        s_launch_surface = surf;
                    }
                } else if live_console_session.is_none()
                    && existing_session
                        .as_ref()
                        .and_then(|e| e.origin_kind.as_deref())
                        != Some("console")
                    && machine_is_automation(conn, effective_owner_id.as_deref(), &input.machine_id)?
                {
                    s_launch_actor = Some("automation".to_string());
                }
                if let Some(ref act) = s_launch_actor {
                    for tbl in ["live_session_catalog", "live_timeline_cards"] {
                        conn.execute(
                            &format!(
                                "UPDATE {tbl} SET launch_actor = ?1, updated_at = ?2 \
                                 WHERE session_id = ?3 AND launch_actor IS NULL"
                            ),
                            params![act, commit_ts, session_key],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }

            if input.render_manifest.is_none()
                && session_keeps_published_render(conn, existing_session.as_ref())?
            {
                s_render_state = None;
            }

            let proof_env =
                classify_provider_proof_environment(s_cwd.as_deref(), Some(&input.machine_id));
            let provider_automation = proof_env == Some("test")
                && live_console_session.is_none()
                && existing_session
                    .as_ref()
                    .and_then(|e| e.origin_kind.as_deref())
                    != Some("console")
                && live_catalog
                    .as_ref()
                    .and_then(|c| c.origin_kind.as_deref())
                    != Some("console");
            let hatch_automation = (s_origin_kind.as_deref() == Some("hatch_automation")
                || existing_session
                    .as_ref()
                    .and_then(|e| e.origin_kind.as_deref())
                    == Some("hatch_automation")
                || live_catalog
                    .as_ref()
                    .and_then(|c| c.origin_kind.as_deref())
                    == Some("hatch_automation"))
                && live_console_session.is_none()
                && existing_session
                    .as_ref()
                    .and_then(|e| e.origin_kind.as_deref())
                    != Some("console");

            let retained_launch_provenance = live_catalog.as_ref().is_some_and(|c| {
                c.launch_actor.as_deref().is_some_and(|s| !s.is_empty())
                    && c.launch_surface.as_deref().is_some_and(|s| !s.is_empty())
            });
            let retained_test_policy = live_catalog
                .as_ref()
                .is_some_and(|c| c.origin_kind.as_deref() == Some("test_or_canary"));

            if retained_launch_provenance {
                let lc = live_catalog.as_ref().unwrap();
                s_origin_kind = lc.origin_kind.clone();
                s_launch_actor = lc.launch_actor.clone();
                s_launch_surface = lc.launch_surface.clone();
                if lc.launch_actor.as_deref() == Some("automation") {
                    s_environment = "test".to_string();
                }
            } else if retained_test_policy {
                let lc = live_catalog.as_ref().unwrap();
                if let Some(ref env) = lc.environment {
                    s_environment = env.clone();
                }
                s_project = lc.project.clone();
                s_cwd = lc.cwd.clone();
                s_git_repo = lc.git_repo.clone();
                s_git_branch = lc.git_branch.clone();
                s_origin_kind = lc.origin_kind.clone();
                s_launch_actor = lc.launch_actor.clone();
                s_launch_surface = lc.launch_surface.clone();
            } else if provider_automation {
                s_environment = "test".to_string();
                s_origin_kind = Some("test_or_canary".to_string());
                s_launch_actor = Some("automation".to_string());
                s_launch_surface = Some("test".to_string());
                for tbl in ["live_session_catalog", "live_timeline_cards"] {
                    conn.execute(
                        &format!(
                            "UPDATE {tbl} SET environment = 'test', origin_kind = 'test_or_canary', \
                             hidden_from_default_timeline = 1, launch_actor = 'automation', \
                             launch_surface = 'test', updated_at = ?1 WHERE session_id = ?2"
                        ),
                        params![commit_ts, session_key],
                    )
                    .map_err(StoreError::from)?;
                }
                conn.execute(
                    "UPDATE live_session_threads SET origin_kind = 'test_or_canary', \
                     hidden_from_default_timeline = 1, updated_at = ?1 WHERE session_id = ?2",
                    params![commit_ts, session_key],
                )
                .map_err(StoreError::from)?;
            }

            if let Some(lc) = live_console_session {
                s_origin_kind = Some("console".to_string());
                s_launch_actor = lc.launch_actor.clone();
                s_launch_surface = lc.launch_surface.clone();
                s_ended_at = None;
            }

            if let Some(ref rm) = input.render_manifest {
                if rm.get("assistant_messages").and_then(Value::as_i64).unwrap_or(0) > 0 {
                    let durable_ts = format_sqlite_naive_utc(input.last_activity_at);
                    conn.execute(
                        "UPDATE live_session_live_previews \
                         SET superseded_at = ?1, superseded_by_event_id = NULL, \
                             superseded_reason = 'superseded_by_storage_v2', preview_updated_at = ?2 \
                         WHERE session_id = ?3 AND superseded_at IS NULL AND preview_observed_at <= ?1",
                        params![durable_ts, commit_ts, session_key],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            if hatch_automation && !retained_launch_provenance {
                s_origin_kind = Some("hatch_automation".to_string());
                s_launch_actor = Some("automation".to_string());
                s_launch_surface = Some("hatch".to_string());
                for tbl in ["live_session_catalog", "live_timeline_cards"] {
                    conn.execute(
                        &format!(
                            "UPDATE {tbl} SET origin_kind = 'hatch_automation', \
                             hidden_from_default_timeline = 1, launch_actor = 'automation', \
                             launch_surface = 'hatch', updated_at = ?1 WHERE session_id = ?2"
                        ),
                        params![commit_ts, session_key],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            // Subagent lineage
            let source_native_ids = delegation_native_ids(&input.raw_provider_facts, sf);
            let parent_provider_id = delegation_parent_id(&input.raw_provider_facts, sf);
            let parent_source_id = parent_provider_id
                .as_deref()
                .and_then(normalized_parent_source_id);

            let mut s_subagent_parent_provider_session_id: Option<String> = None;
            let mut s_subagent_parent_source_id: Option<String> = None;
            let mut s_subagent_parent_session_id: Option<String> = None;
            let mut s_subagent_parent_tool_call_id: Option<String> = None;
            let mut s_subagent_run_id: Option<String> = None;
            let mut s_is_subagent: Option<i64> = None;
            let mut parent_matches = parent_provider_id.is_none();

            if let Some(ref ppi) = parent_provider_id {
                if !source_native_ids.iter().any(|n| n == ppi) {
                    let mut resolved_parent = resolve_session_id_by_provider_session_id(
                        conn,
                        &input.provider,
                        ppi,
                        effective_owner_id.as_deref(),
                        &input.machine_id,
                    )?;
                    if resolved_parent.is_none() {
                        resolved_parent = resolve_session_id_by_source_path(
                            conn,
                            &input.provider,
                            ppi,
                            effective_owner_id.as_deref(),
                            &input.machine_id,
                        )?;
                    }
                    let ex_ppi = existing_session
                        .as_ref()
                        .and_then(|e| e.subagent_parent_provider_session_id.as_deref())
                        .map(str::trim)
                        .unwrap_or("");
                    let ex_psid = existing_session
                        .as_ref()
                        .and_then(|e| e.subagent_parent_session_id.as_deref())
                        .map(str::trim)
                        .unwrap_or("");
                    parent_matches = ppi != &session_key
                        && resolved_parent.as_deref() != Some(session_key.as_str())
                        && (ex_ppi.is_empty() || ex_ppi == ppi)
                        && (ex_psid.is_empty() || resolved_parent.as_deref() == Some(ex_psid));
                    if parent_matches && ex_ppi.is_empty() && ex_psid.is_empty() {
                        s_subagent_parent_provider_session_id = Some(ppi.clone());
                        if let Some(ref psrc) = parent_source_id {
                            s_subagent_parent_source_id = Some(psrc.clone());
                        }
                        if let Some(rp) = resolved_parent {
                            s_subagent_parent_session_id = Some(rp);
                        }
                    }
                }
            }

            let human_launch = retained_launch_provenance
                && live_catalog
                    .as_ref()
                    .and_then(|c| c.launch_actor.as_deref())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .is_some_and(|a| HUMAN_LAUNCH_ACTORS.contains(&a.as_str()));
            let caller_sid = if human_launch {
                None
            } else {
                caller_session_id(conn, sf, &session_key, effective_owner_id.as_deref())?
            };
            if let Some(ref csid) = caller_sid {
                let ex_parent = existing_session
                    .as_ref()
                    .and_then(|e| e.subagent_parent_session_id.as_deref())
                    .map(str::trim)
                    .unwrap_or("");
                if ex_parent.is_empty() && s_subagent_parent_session_id.is_none() {
                    s_subagent_parent_session_id = Some(csid.clone());
                }
                let eff_parent = if !ex_parent.is_empty() {
                    Some(ex_parent)
                } else {
                    s_subagent_parent_session_id.as_deref()
                };
                if eff_parent == Some(csid.as_str()) {
                    s_is_subagent = Some(1);
                }
            }
            if sf.get("is_subagent").and_then(Value::as_bool).unwrap_or(false) {
                // Envelopes are incremental. OMP records its call only in session_init,
                // and later chunks can contain child messages without any lineage fields.
                let nonempty_id = |key: &str| {
                    sf.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                };
                // Calls and workflow runs only identify work inside their own parent.
                if parent_matches {
                    s_subagent_parent_tool_call_id = nonempty_id("parent_tool_call_id");
                    s_subagent_run_id = nonempty_id("workflow_run_id");
                }
                s_is_subagent = Some(1);
            }

            let primary_branch_kind: Option<String> = conn
                .query_row(
                    "SELECT branch_kind FROM live_session_threads \
                     WHERE session_id = ?1 AND is_primary = 1",
                    params![session_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .flatten();

            let eff_is_subagent = s_is_subagent
                .map(|v| v != 0)
                .unwrap_or_else(|| existing_session.as_ref().is_some_and(|e| e.is_subagent != 0));

            let mut canonical_hidden = evaluate_origin_visibility(&SessionVisibilityFacts {
                provider: Some(input.provider.clone()),
                project: s_project.clone(),
                environment: Some(s_environment.clone()),
                origin_kind: s_origin_kind.clone(),
                launch_actor: s_launch_actor.clone(),
                launch_surface: s_launch_surface.clone(),
                cwd: s_cwd.clone(),
                machine_id: Some(input.machine_id.clone()),
                primary_thread_is_worker_only: primary_branch_kind.as_deref() == Some("subagent"),
                is_subagent: eff_is_subagent,
                ..Default::default()
            })
            .system_hidden;

            if existing_session
                .as_ref()
                .is_some_and(|e| e.render_state == "retired")
                && input.render_manifest.is_none()
            {
                s_render_state = None;
                canonical_hidden = true;
            }
            let hidden_int = i64::from(canonical_hidden);

            for tbl in ["live_session_catalog", "live_timeline_cards"] {
                conn.execute(
                    &format!(
                        "UPDATE {tbl} SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                         WHERE session_id = ?3"
                    ),
                    params![hidden_int, commit_ts, session_key],
                )
                .map_err(StoreError::from)?;
            }
            conn.execute(
                "UPDATE live_session_threads SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                 WHERE session_id = ?3 AND is_primary = 1",
                params![hidden_int, commit_ts, session_key],
            )
            .map_err(StoreError::from)?;

            // 9. Insert or update `sessions` row
            let mut s_media_state = media_state.to_string();
            let mut s_missing_json = missing_json.clone();

            let mut seeded_fork_title = false;
            let mut seeded_live_title = false;
            if existing_session.is_none() {
                let (user_hidden, user_hidden_at, notif_muted) = match &live_catalog {
                    Some(lc) => (
                        lc.user_hidden_from_timeline,
                        lc.user_hidden_at.clone(),
                        lc.notification_muted,
                    ),
                    None => (0, None, 0),
                };
                conn.execute(
                    "INSERT INTO sessions ( \
                        session_id, tenant_id, owner_id, provider, machine_id, \
                        provider_session_id, environment, project, cwd, git_repo, git_branch, \
                        provider_version, started_at, last_activity_at, ended_at, origin_kind, \
                        hidden_from_default_timeline, launch_actor, launch_surface, \
                        raw_state, render_state, media_state, missing_media_hashes_json, \
                        transcript_revision, commit_seq, created_at, updated_at, \
                        user_hidden_from_timeline, user_hidden_at, notification_muted, \
                        is_subagent, subagent_parent_provider_session_id, \
                        subagent_parent_source_id, subagent_parent_session_id, \
                        subagent_parent_tool_call_id, subagent_run_id \
                     ) VALUES ( \
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
                        ?17, ?18, ?19, 'durable', ?20, ?21, ?22, ?23, ?23, ?24, ?24, \
                        ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33 \
                     )",
                    params![
                        session_key,
                        input.tenant_id,
                        effective_owner_id,
                        input.provider,
                        input.machine_id,
                        s_provider_session_id,
                        s_environment,
                        s_project,
                        s_cwd,
                        s_git_repo,
                        s_git_branch,
                        s_provider_version,
                        format_sqlite_naive_utc(input.started_at),
                        format_sqlite_naive_utc(input.last_activity_at),
                        s_ended_at.map(format_sqlite_naive_utc),
                        s_origin_kind,
                        hidden_int,
                        s_launch_actor,
                        s_launch_surface,
                        s_render_state.as_deref().unwrap_or(&input.render_state),
                        s_media_state,
                        s_missing_json,
                        commit_seq,
                        commit_ts,
                        user_hidden,
                        user_hidden_at,
                        notif_muted,
                        s_is_subagent.unwrap_or(0),
                        s_subagent_parent_provider_session_id,
                        s_subagent_parent_source_id,
                        s_subagent_parent_session_id,
                        s_subagent_parent_tool_call_id,
                        s_subagent_run_id,
                    ],
                )
                .map_err(StoreError::from)?;
                if let Some(anchor) = live_catalog
                    .as_ref()
                    .and_then(|lc| lc.anchor_title.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let source = live_catalog
                        .as_ref()
                        .and_then(|lc| lc.anchor_title_source.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let summary = live_catalog
                        .as_ref()
                        .and_then(|lc| lc.summary_title.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(anchor);
                    seeded_live_title = conn
                        .execute(
                            "UPDATE sessions \
                             SET anchor_title = ?1, anchor_title_source = ?2, summary_title = ?3 \
                             WHERE session_id = ?4 AND NULLIF(anchor_title, '') IS NULL",
                            params![anchor, source, summary, session_key],
                        )
                        .map_err(StoreError::from)?
                        > 0;
                }
                // Keep the task name copied at launch across the first transcript
                // commit. The handoff text itself is never a title candidate.
                if matches!(primary_branch_kind.as_deref(), Some("fork" | "continuation")) {
                    seeded_fork_title = conn.execute(
                        &format!("UPDATE sessions SET anchor_title = catalog.anchor_title, \
                            anchor_title_source = catalog.anchor_title_source, summary_title = catalog.summary_title, \
                            first_user_message_preview = catalog.first_user_message_preview, \
                            title_source_text = catalog.first_user_message_preview \
                         FROM live_session_catalog catalog \
                         WHERE sessions.session_id = ?1 AND catalog.session_id = ?1 AND {AGENT_FORK_SQL}"),
                        params![session_key],
                    ).map_err(StoreError::from)? > 0;
                }
            } else {
                let ex_sess = existing_session.as_ref().unwrap();
                if has_predecessor {
                    let mut active_missing: BTreeSet<String> = BTreeSet::new();
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT missing_media_hashes_json FROM raw_objects \
                             WHERE session_id = ?1 AND retired_at IS NULL",
                        )
                        .map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(params![session_key], |r| r.get::<_, Option<String>>(0))
                        .map_err(StoreError::from)?;
                    for r in rows {
                        if let Some(j) = r.map_err(StoreError::from)? {
                            if let Ok(arr) = serde_json::from_str::<Vec<String>>(&j) {
                                active_missing.extend(arr);
                            }
                        }
                    }
                    let bounded: Vec<String> = active_missing.into_iter().take(1_000).collect();
                    s_media_state = if bounded.is_empty() {
                        "complete".to_string()
                    } else {
                        "missing".to_string()
                    };
                    s_missing_json =
                        serde_json::to_string(&bounded).unwrap_or_else(|_| "[]".to_string());
                } else if ex_sess.media_state == "missing" {
                    let mut combined: BTreeSet<String> = ex_sess
                        .missing_media_hashes_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
                    combined.extend(missing_media_hashes.iter().cloned());
                    let bounded: Vec<String> = combined.into_iter().take(1_000).collect();
                    s_media_state = "missing".to_string();
                    s_missing_json =
                        serde_json::to_string(&bounded).unwrap_or_else(|_| "[]".to_string());
                }

                let ex_started = ex_sess
                    .started_at
                    .as_deref()
                    .and_then(parse_sqlite_utc)
                    .unwrap_or(input.started_at);
                let ex_last = ex_sess
                    .last_activity_at
                    .as_deref()
                    .and_then(parse_sqlite_utc)
                    .unwrap_or(input.last_activity_at);
                let new_started = ex_started.min(input.started_at);
                let new_last = ex_last.max(input.last_activity_at);

                let mut sets: Vec<String> = vec![
                    "provider_session_id = ?".into(),
                    "environment = ?".into(),
                    "hidden_from_default_timeline = ?".into(),
                    "raw_state = 'durable'".into(),
                    "media_state = ?".into(),
                    "missing_media_hashes_json = ?".into(),
                    "transcript_revision = ?".into(),
                    "commit_seq = ?".into(),
                    "updated_at = ?".into(),
                    "started_at = ?".into(),
                    "last_activity_at = ?".into(),
                ];
                let mut vals: Vec<rusqlite::types::Value> = vec![
                    s_provider_session_id
                        .clone()
                        .map(Into::into)
                        .unwrap_or(rusqlite::types::Value::Null),
                    s_environment.clone().into(),
                    hidden_int.into(),
                    s_media_state.clone().into(),
                    s_missing_json.clone().into(),
                    commit_seq.into(),
                    commit_seq.into(),
                    commit_ts.clone().into(),
                    format_sqlite_naive_utc(new_started).into(),
                    format_sqlite_naive_utc(new_last).into(),
                ];

                if let Some(ref rs) = s_render_state {
                    sets.push("render_state = ?".into());
                    vals.push(rs.clone().into());
                }
                for (col, opt) in [
                    ("owner_id", effective_owner_id.as_ref()),
                    ("project", s_project.as_ref()),
                    ("cwd", s_cwd.as_ref()),
                    ("git_repo", s_git_repo.as_ref()),
                    ("git_branch", s_git_branch.as_ref()),
                    ("provider_version", s_provider_version.as_ref()),
                    ("origin_kind", s_origin_kind.as_ref()),
                    ("launch_actor", s_launch_actor.as_ref()),
                    ("launch_surface", s_launch_surface.as_ref()),
                    ("subagent_parent_provider_session_id", s_subagent_parent_provider_session_id.as_ref()),
                    ("subagent_parent_source_id", s_subagent_parent_source_id.as_ref()),
                    ("subagent_parent_session_id", s_subagent_parent_session_id.as_ref()),
                    ("subagent_parent_tool_call_id", s_subagent_parent_tool_call_id.as_ref()),
                    ("subagent_run_id", s_subagent_run_id.as_ref()),
                ] {
                    if let Some(v) = opt {
                        sets.push(format!("{col} = ?"));
                        vals.push(v.clone().into());
                    }
                }
                if let Some(ea) = s_ended_at {
                    sets.push("ended_at = ?".into());
                    vals.push(format_sqlite_naive_utc(ea).into());
                }
                if let Some(v) = s_is_subagent {
                    sets.push("is_subagent = ?".into());
                    vals.push(v.into());
                }

                vals.push(session_key.clone().into());
                let sql = format!("UPDATE sessions SET {} WHERE session_id = ?", sets.join(", "));
                conn.execute(&sql, params_from_iter(vals.iter()))
                    .map_err(StoreError::from)?;
            }

            if input.provider == "cursor" {
                retire_cursor_transcript_twin(
                    conn,
                    &session_key,
                    s_provider_session_id.as_deref(),
                    commit_time,
                )?;
            }

            // 10. Thread aliases
            let mut alias_values = source_native_ids.clone();
            for reset in &input.conversation_resets {
                let rotated = reset.provider_session_id.trim();
                if !rotated.is_empty() && !alias_values.iter().any(|a| a == rotated) {
                    alias_values.push(rotated.to_string());
                }
            }
            upsert_provider_session_aliases(
                conn,
                &session_key,
                &input.provider,
                &alias_values,
                input.last_activity_at,
            )?;

            if !retired_predecessors.is_empty() {
                rebind_predecessor_children(
                    conn, &input, effective_owner_id.as_deref(), &retired_predecessors,
                    commit_seq, &commit_ts,
                )?;
            }

            // 11. Render generation & render_object & live projection
            timings.session_upsert_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            let mut promoted = false;
            let mut publish_render = false;
            if let Some(ref rm) = input.render_manifest {
                let gen_key = rm.get("generation_id").and_then(Value::as_str).unwrap_or_default();
                let current_key = existing_session
                    .as_ref()
                    .and_then(|e| e.current_render_generation.as_deref());
                // The first chunk under a different parser can arrive from either
                // the host or a machine. Store it pending. After insertion the
                // coverage check below can publish the whole generation at once.
                publish_render = input.render_state == "ready"
                    && current_key.is_none_or(|cur| cur == gen_key);

                let rm_event_count = rm.get("event_count").and_then(Value::as_i64).unwrap_or(0);
                let rm_first_ok = rm.get("first_order_key").and_then(Value::as_str);
                let rm_last_ok = rm.get("last_order_key").and_then(Value::as_str);
                let env_bytes = decode_sha256_hex(&input.envelope_id).unwrap_or([0u8; 32]);

                if existing_generation.is_none() {
                    let chain_hash = hex_lower(&Sha256::digest(env_bytes));
                    conn.execute(
                        "INSERT INTO render_generations ( \
                            generation_id, session_id, parser_revision, ordering_revision, \
                            state, source_chain_hash, object_count, event_count, \
                            first_order_key, last_order_key, commit_seq, created_at, updated_at \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11, ?11)",
                        params![
                            gen_key,
                            session_key,
                            rm.get("parser_revision").and_then(Value::as_str).unwrap_or_default(),
                            rm.get("ordering_revision").and_then(Value::as_str).unwrap_or_default(),
                            if publish_render { "current" } else { "pending" },
                            chain_hash,
                            rm_event_count,
                            rm_first_ok,
                            rm_last_ok,
                            commit_seq,
                            commit_ts,
                        ],
                    )
                    .map_err(StoreError::from)?;
                } else {
                    let eg = existing_generation.as_ref().unwrap();
                    let prev_chain =
                        decode_sha256_hex(&eg.source_chain_hash).unwrap_or([0u8; 32]);
                    let mut h = Sha256::new();
                    h.update(prev_chain);
                    h.update(env_bytes);
                    let chain_hash = hex_lower(&h.finalize());
                    let new_first = min_order_key(eg.first_order_key.as_deref(), rm_first_ok);
                    let new_last = max_order_key(eg.last_order_key.as_deref(), rm_last_ok);
                    let new_state = if publish_render {
                        "current"
                    } else {
                        eg.state.as_str()
                    };
                    conn.execute(
                        "UPDATE render_generations SET state = ?1, source_chain_hash = ?2, \
                         object_count = ?3, event_count = ?4, first_order_key = ?5, \
                         last_order_key = ?6, commit_seq = ?7, updated_at = ?8 \
                         WHERE generation_id = ?9",
                        params![
                            new_state,
                            chain_hash,
                            eg.object_count + 1,
                            eg.event_count + rm_event_count,
                            new_first,
                            new_last,
                            commit_seq,
                            commit_ts,
                            gen_key,
                        ],
                    )
                    .map_err(StoreError::from)?;
                }

                if publish_render {
                    conn.execute(
                        "UPDATE render_generations SET state = 'superseded', superseded_at = ?1, \
                         commit_seq = ?2, updated_at = ?1 \
                         WHERE session_id = ?3 AND generation_id != ?4 AND state = 'current'",
                        params![commit_ts, commit_seq, session_key, gen_key],
                    )
                    .map_err(StoreError::from)?;
                }

                let first_cols = rm_first_ok.and_then(parse_render_order_key);
                let last_cols = rm_last_ok.and_then(parse_render_order_key);
                let rm_um = rm.get("user_messages").and_then(Value::as_i64).unwrap_or(0);
                let rm_am = rm.get("assistant_messages").and_then(Value::as_i64).unwrap_or(0);
                let rm_tc = rm.get("tool_calls").and_then(Value::as_i64).unwrap_or(0);
                let rm_sem_ver = rm
                    .get("semantic_projection_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let rm_first_preview = rm.get("first_user_message_preview").and_then(Value::as_str);
                let rm_title_src = rm
                    .get("first_user_message_title_source")
                    .and_then(Value::as_str);
                let rm_last_preview = rm.get("last_visible_text_preview").and_then(Value::as_str);
                let rm_turn_tail = rm.get("turn_tail").and_then(Value::as_str);

                conn.execute(
                    "INSERT INTO render_objects ( \
                        object_id, generation_id, session_id, source_envelope_id, \
                        object_hash, payload_hash, object_path, uncompressed_size, compressed_size, \
                        event_count, user_messages, assistant_messages, tool_calls, abandoned_events, \
                        first_user_message_preview, first_user_message_title_source, \
                        last_visible_text_preview, user_turns, turn_tail, \
                        semantic_projection_version, render_source, object_parser_revision, \
                        first_order_key, last_order_key, \
                        first_order_time_us, first_machine_id, first_provider, \
                        first_opaque_source_id, first_source_epoch, first_source_position, first_event_subordinal, \
                        last_order_time_us, last_machine_id, last_provider, \
                        last_opaque_source_id, last_source_epoch, last_source_position, last_event_subordinal, \
                        commit_seq, created_at \
                     ) VALUES ( \
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
                        ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, \
                        ?25, ?26, ?27, ?28, ?29, ?30, ?31, \
                        ?32, ?33, ?34, ?35, ?36, ?37, ?38, \
                        ?39, ?40 \
                     )",
                    params![
                        rm.get("object_id").and_then(Value::as_str).unwrap_or_default(),
                        gen_key,
                        session_key,
                        input.envelope_id,
                        rm.get("object_hash").and_then(Value::as_str).unwrap_or_default(),
                        rm.get("payload_hash").and_then(Value::as_str).unwrap_or_default(),
                        rm.get("object_path").and_then(Value::as_str).unwrap_or_default(),
                        rm.get("uncompressed_size").and_then(Value::as_i64).unwrap_or(0),
                        rm.get("compressed_size").and_then(Value::as_i64).unwrap_or(0),
                        rm_event_count,
                        rm_um,
                        rm_am,
                        rm_tc,
                        rm.get("abandoned_events").and_then(Value::as_i64),
                        rm_first_preview,
                        rm_title_src,
                        rm_last_preview,
                        rm.get("user_turns").and_then(Value::as_str),
                        rm_turn_tail,
                        rm_sem_ver,
                        rm.get("render_source").and_then(Value::as_str),
                        rm.get("object_parser_revision").and_then(Value::as_str),
                        rm_first_ok,
                        rm_last_ok,
                        first_cols.as_ref().map(|c| c.order_time_us),
                        first_cols.as_ref().map(|c| c.machine_id.as_str()),
                        first_cols.as_ref().map(|c| c.provider.as_str()),
                        first_cols.as_ref().map(|c| c.opaque_source_id.as_str()),
                        first_cols.as_ref().map(|c| c.source_epoch.as_str()),
                        first_cols.as_ref().map(|c| c.source_position),
                        first_cols.as_ref().map(|c| c.event_subordinal),
                        last_cols.as_ref().map(|c| c.order_time_us),
                        last_cols.as_ref().map(|c| c.machine_id.as_str()),
                        last_cols.as_ref().map(|c| c.provider.as_str()),
                        last_cols.as_ref().map(|c| c.opaque_source_id.as_str()),
                        last_cols.as_ref().map(|c| c.source_epoch.as_str()),
                        last_cols.as_ref().map(|c| c.source_position),
                        last_cols.as_ref().map(|c| c.event_subordinal),
                        commit_seq,
                        commit_ts,
                    ],
                )
                .map_err(StoreError::from)?;

                if publish_render {
                    let prev_um = existing_session.as_ref().map_or(0, |e| e.user_messages);
                    let prev_am = existing_session.as_ref().map_or(0, |e| e.assistant_messages);
                    let prev_tc = existing_session.as_ref().map_or(0, |e| e.tool_calls);
                    let new_sem_ver = if input.provider.trim().eq_ignore_ascii_case("claude") {
                        0
                    } else if existing_session
                        .as_ref()
                        .and_then(|e| e.current_render_generation.as_ref())
                        .is_none()
                    {
                        rm_sem_ver
                    } else {
                        existing_session
                            .as_ref()
                            .map_or(0, |e| e.semantic_projection_version)
                            .min(rm_sem_ver)
                    };

                    let immediate_title = sanitize_timeline_title(rm_first_preview, 6);
                    let set_summary_title = if !input.provider.trim().eq_ignore_ascii_case("claude")
                        && primary_branch_kind.as_deref() != Some("continuation")
                        && !seeded_fork_title
                        && !seeded_live_title
                        && existing_session
                            .as_ref()
                            .and_then(|e| e.summary_title.as_deref())
                            .map_or(true, str::is_empty)
                    {
                        immediate_title
                    } else {
                        None
                    };

                    let set_first_preview = !seeded_fork_title && existing_session
                        .as_ref()
                        .and_then(|e| e.first_user_message_preview.as_deref())
                        .map_or(true, str::is_empty)
                        && rm_first_preview.is_some_and(|s| !s.is_empty());

                    let prior_turn_state: Option<Map<String, Value>> = if existing_session
                        .as_ref()
                        .and_then(|e| e.current_render_generation.as_ref())
                        .is_some()
                    {
                        existing_session
                            .as_ref()
                            .and_then(|e| e.turn_state.as_deref())
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .and_then(|v| v.as_object().cloned())
                    } else {
                        let mut m = Map::new();
                        m.insert("turn_at_us".to_string(), Value::Null);
                        m.insert("open".to_string(), Value::Array(Vec::new()));
                        Some(m)
                    };
                    let through = prior_turn_state
                        .as_ref()
                        .and_then(|m| m.get("through"))
                        .and_then(Value::as_str);
                    let out_of_order = through.is_some()
                        && rm_first_ok.is_some()
                        && max_order_key(through, rm_first_ok) != rm_first_ok;

                    let turn_state_map = if out_of_order {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT first_order_key, last_order_key, turn_tail \
                                 FROM render_objects \
                                 WHERE session_id = ?1 AND generation_id = ?2 AND retired_at IS NULL",
                            )
                            .map_err(StoreError::from)?;
                        let mut objs: Vec<(Option<String>, Option<String>, Option<String>)> = stmt
                            .query_map(params![session_key, gen_key], |r| {
                                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                            })
                            .map_err(StoreError::from)?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(StoreError::from)?;
                        objs.sort_by(|a, b| match (a.0.as_deref(), b.0.as_deref()) {
                            (Some(l), Some(r)) => compare_order_key_json(l, r),
                            (None, Some(_)) => std::cmp::Ordering::Less,
                            (Some(_), None) => std::cmp::Ordering::Greater,
                            (None, None) => std::cmp::Ordering::Equal,
                        });
                        let tails: Vec<Option<Map<String, Value>>> = objs
                            .iter()
                            .map(|(_, _, tt)| {
                                tt.as_deref()
                                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                    .and_then(|v| v.as_object().cloned())
                            })
                            .collect();
                        let mut folded = fold_turn_tails(&tails);
                        let mut max_ok: Option<String> = None;
                        for (_, lok, _) in &objs {
                            max_ok = max_order_key(max_ok.as_deref(), lok.as_deref())
                                .map(ToString::to_string);
                        }
                        folded.insert(
                            "through".to_string(),
                            max_ok.map(Value::String).unwrap_or(Value::Null),
                        );
                        folded
                    } else {
                        let tail_map = rm_turn_tail
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .and_then(|v| v.as_object().cloned());
                        let mut folded =
                            fold_turn_state(prior_turn_state.as_ref(), tail_map.as_ref());
                        let new_through = max_order_key(through, rm_last_ok);
                        folded.insert(
                            "through".to_string(),
                            new_through
                                .map(|s| Value::String(s.to_string()))
                                .unwrap_or(Value::Null),
                        );
                        folded
                    };
                    let turn_state_json = encode_turn_json(&turn_state_map);

                    let mut psets: Vec<String> = vec![
                        "current_render_generation = ?".into(),
                        "render_state = 'ready'".into(),
                        "user_messages = ?".into(),
                        "assistant_messages = ?".into(),
                        "tool_calls = ?".into(),
                        "semantic_projection_version = ?".into(),
                        "turn_state = ?".into(),
                    ];
                    let mut pvals: Vec<rusqlite::types::Value> = vec![
                        gen_key.to_string().into(),
                        (prev_um + rm_um).into(),
                        (prev_am + rm_am).into(),
                        (prev_tc + rm_tc).into(),
                        new_sem_ver.into(),
                        turn_state_json.into(),
                    ];
                    if let Some(st) = set_summary_title {
                        psets.push("summary_title = ?".into());
                        pvals.push(st.into());
                    }
                    if set_first_preview {
                        psets.push("first_user_message_preview = ?".into());
                        pvals.push(rm_first_preview.unwrap().to_string().into());
                        psets.push("title_source_text = ?".into());
                        pvals.push(
                            rm_title_src
                                .map(|s| s.to_string().into())
                                .unwrap_or(rusqlite::types::Value::Null),
                        );
                    }
                    if let Some(lp) = rm_last_preview.filter(|s| !s.is_empty()) {
                        psets.push("last_visible_text_preview = ?".into());
                        pvals.push(lp.to_string().into());
                    }
                    pvals.push(session_key.clone().into());
                    let psql = format!(
                        "UPDATE sessions SET {} WHERE session_id = ?",
                        psets.join(", ")
                    );
                    conn.execute(&psql, params_from_iter(pvals.iter()))
                        .map_err(StoreError::from)?;
                }
            }

            // 12. Adopt orphan subagents
            bind_orphan_subagents_to_parent(
                conn,
                &input.provider,
                &session_key,
                &alias_values,
                Some(&input.opaque_source_id),
                effective_owner_id.as_deref(),
                &input.machine_id,
                commit_seq,
                commit_time,
            )?;

            // 13. Promote held generation or recompute after replacement
            if let Some(ref rm) = input.render_manifest {
                if input.render_state == "ready" && !publish_render {
                    let gen_key = rm.get("generation_id").and_then(Value::as_str).unwrap_or_default();
                    promoted = promote_generation_if_covering(
                        conn,
                        &session_key,
                        gen_key,
                        commit_seq,
                        commit_time,
                    )?;
                }
            }
            if has_predecessor && input.render_state == "ready" && !promoted {
                let gen_to_recompute = if publish_render {
                    input
                        .render_manifest
                        .as_ref()
                        .and_then(|rm| rm.get("generation_id").and_then(Value::as_str))
                        .map(ToString::to_string)
                } else {
                    existing_session
                        .as_ref()
                        .and_then(|e| e.current_render_generation.clone())
                };
                if let Some(ref gtr) = gen_to_recompute.filter(|s| !s.is_empty()) {
                    timings.recomputed_projection = true;
                    recompute_render_generation_projection(
                        conn,
                        &session_key,
                        gtr,
                        commit_seq,
                        commit_time,
                        false,
                        None,
                        true,
                    )?;
                }
            }

            // 14. Advance projector desired revisions
            for proj in &input.projectors {
                advance_projector_desired_revision(
                    conn,
                    proj,
                    &session_key,
                    commit_seq,
                    commit_time,
                )?;
            }

            // 15. Render append + provider facts + delegation reconciliation + lineage
            timings.render_write_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            let mut render_append = compute_render_append(
                conn,
                input.render_manifest.as_ref(),
                publish_render,
                promoted,
                has_predecessor,
                existing_session.as_ref(),
                existing_generation.as_ref(),
                &session_key,
                &epoch_key,
                input.range_start,
                input.range_end,
                effective_owner_id.as_deref(),
            )?;

            let mut written_facts: Vec<Value> = Vec::new();
            let track_written = render_append.is_object();
            insert_provider_facts_tx_with_written(
                conn,
                &session_key,
                &epoch_key,
                &input.provider_facts,
                commit_seq,
                commit_time,
                if track_written {
                    Some(&mut written_facts)
                } else {
                    None
                },
            )?;
            if track_written {
                if !input.provider_facts.is_empty() && written_facts.is_empty() {
                    render_append = json!("fact_already_stored");
                } else if let Some(obj) = render_append.as_object_mut() {
                    obj.insert("facts".to_string(), Value::Array(written_facts));
                }
            }

            reconcile_delegation_from_task_notifications(
                conn,
                &session_key,
                &input.provider_facts,
                Some(commit_seq),
                commit_time,
            )?;

            apply_delegation_lineage(
                conn,
                &session_key,
                &input.provider,
                effective_owner_id.as_deref(),
                &input.machine_id,
                &alias_values,
                &input.raw_provider_facts,
                sf,
                commit_seq,
                commit_time,
            )?;

            // The sessions this one works for, nearest first: their open pages
            // draw what a worker does, and the worker's own commit is the only
            // word of it.
            let ancestor_session_ids: Vec<String> = match effective_owner_id {
                Some(ref oid) => conn
                    .prepare_cached(
                        "WITH RECURSIVE up(id, parent, hops) AS ( \
                             SELECT session_id, subagent_parent_session_id, 0 FROM sessions \
                             WHERE session_id = ?1 \
                             UNION ALL \
                             SELECT s.session_id, s.subagent_parent_session_id, up.hops + 1 \
                             FROM up JOIN sessions s ON s.session_id = up.parent \
                             WHERE up.hops < 8 AND s.owner_id = ?2 \
                         ) SELECT id FROM up WHERE hops > 0 ORDER BY hops",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_map(params![session_key, oid], |r| r.get(0))?
                            .collect()
                    })
                    .map_err(StoreError::from)?,
                None => Vec::new(),
            };

            // 16. Best-effort input receipt linking in savepoint
            timings.provider_facts_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();
            if let Some(ref cands) = input.input_link_candidates {
                if !cands.is_empty() {
                    let _ = conn.execute_batch("SAVEPOINT raw_commit_input_links");
                    match link_input_receipts_in_tx(conn, &session_key, cands, commit_time) {
                        Ok(_) => {
                            let _ = conn.execute_batch("RELEASE SAVEPOINT raw_commit_input_links");
                        }
                        Err(_) => {
                            let _ = conn.execute_batch(
                                "ROLLBACK TO SAVEPOINT raw_commit_input_links; \
                                 RELEASE SAVEPOINT raw_commit_input_links",
                            );
                        }
                    }
                }
            }

            timings.input_links_ms = phase_start.elapsed().as_millis() as u64;
            phase_start = Instant::now();

            let transcript_revision: i64 = conn
                .query_row(
                    "SELECT COALESCE(transcript_revision, ?2) FROM sessions WHERE session_id = ?1",
                    params![session_key, commit_seq],
                    |r| r.get(0),
                )
                .unwrap_or(commit_seq);

            let receipt = raw_object_receipt_from_conn(conn, &input.envelope_id)?;

            let obligation_sql = title_obligation_sql();
            let title_sql = format!(
                "SELECT s.session_id FROM sessions s \
                 WHERE s.session_id = ?1 AND {obligation_sql} \
                   AND COALESCE(s.title_attempt_count, 0) < ?2 \
                   AND (s.title_retry_at IS NULL OR s.title_retry_at <= ?3) \
                 LIMIT 1"
            );
            let title_generation_required: bool = conn
                .query_row(
                    &title_sql,
                    params![session_key, MAX_TITLE_ATTEMPTS, commit_ts],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .is_some();

            timings.finalize_ms = phase_start.elapsed().as_millis() as u64;

            Ok(json!({
                "created": true,
                "exact_replay": false,
                "receipt": receipt,
                "title_generation_required": title_generation_required,
                "ancestor_session_ids": ancestor_session_ids,
                "render_served": publish_render || promoted,
                "commit_seq": commit_seq.to_string(),
                "transcript_revision": transcript_revision,
                "render_append": render_append,
            }))
        });

        let total_ms = tx_start.elapsed().as_millis() as u64;
        if total_ms > SLOW_RAW_COMMIT_TX_MS {
            let commit_ms = total_ms.saturating_sub(timings.begin_ms.saturating_add(body_ms));
            tracing::warn!(
                session_id = %session_key,
                envelope_id = %input.envelope_id,
                provider = %input.provider,
                total_ms,
                begin_ms = timings.begin_ms,
                preflight_ms = timings.preflight_ms,
                epoch_retire_ms = timings.epoch_retire_ms,
                raw_write_ms = timings.raw_write_ms,
                session_upsert_ms = timings.session_upsert_ms,
                render_write_ms = timings.render_write_ms,
                provider_facts_ms = timings.provider_facts_ms,
                input_links_ms = timings.input_links_ms,
                finalize_ms = timings.finalize_ms,
                commit_ms,
                has_predecessor = timings.has_predecessor,
                pred_envelopes = timings.pred_envelopes,
                replaced_sessions = timings.replaced_sessions,
                recomputed_projection = timings.recomputed_projection,
                record_count,
                provider_facts_count = input.provider_facts.len(),
                media_refs_count = input.media_refs.len(),
                exact_replay = timings.exact_replay,
                ok = result.is_ok(),
                "slow raw_object.commit transaction"
            );
        }

        result
    }
}

#[cfg(test)]
mod delegation_tests {
    use super::*;

    fn catalog() -> CatalogWriteStore {
        let store = CatalogWriteStore::open(std::path::Path::new(":memory:"), None).unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&store.conn).unwrap();
        store
    }

    fn append(store: &mut CatalogWriteStore, session: Uuid, offset: u64, facts: Value) {
        append_epoch(store, session, offset, facts, None);
    }

    fn append_epoch(
        store: &mut CatalogWriteStore,
        session: Uuid,
        offset: u64,
        facts: Value,
        predecessor: Option<Uuid>,
    ) {
        let result = store
            .commit_raw_object(raw_input(session, offset, facts, predecessor))
            .unwrap();
        assert_eq!(result["created"], true, "{result}");
    }

    fn raw_input(
        session: Uuid,
        offset: u64,
        facts: Value,
        predecessor: Option<Uuid>,
    ) -> RawObjectCommitInput {
        let now = Utc::now();
        let source = predecessor.unwrap_or(session).to_string();
        let hashes = vec![[offset as u8; 32]];
        let id = compute_envelope_id(&EnvelopeIdentity {
            tenant_id: "test",
            machine_id: "device",
            provider: "omp",
            opaque_source_id: &source,
            source_epoch: session,
            range_kind: "byte_offset",
            range_start: offset,
            range_end: offset + 1,
            record_hashes: &hashes,
        })
        .unwrap();
        RawObjectCommitInput {
            tenant_id: "test".into(),
            owner_id: Some("1".into()),
            session_id: session.to_string(),
            machine_id: "device".into(),
            provider: "omp".into(),
            opaque_source_id: source,
            source_epoch: session,
            predecessor_source_epoch: predecessor,
            epoch_opened_at: DateTime::UNIX_EPOCH,
            range_kind: "byte_offset".into(),
            range_start: offset,
            range_end: offset + 1,
            record_hashes: hashes,
            envelope_id: id.clone(),
            object_hash: id.clone(),
            payload_hash: id.clone(),
            compressed_hash: id.clone(),
            object_path: id,
            uncompressed_size: 1,
            compressed_size: 1,
            provenance_kind: "native".into(),
            render_state: "pending".into(),
            media_refs: vec![],
            projectors: vec!["render-v2".into()],
            render_manifest: None,
            session_facts: facts.as_object().unwrap().clone(),
            started_at: now,
            last_activity_at: now,
            ended_at: None,
            sealed_at: now,
            conversation_resets: vec![],
            provider_facts: vec![],
            raw_provider_facts: vec![],
            input_link_candidates: None,
        }
    }

    /// An open page draws what its workers do, and a worker's commit is its only word.
    #[test]
    fn a_workers_commit_names_every_session_it_works_for() {
        let mut store = catalog();
        let [root, worker, nested] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (session, parent) in [(root, None), (worker, Some(root)), (nested, Some(worker))] {
            append(&mut store, session, 0, json!({}));
            store
                .conn
                .execute(
                    "UPDATE sessions SET subagent_parent_session_id = ?2 WHERE session_id = ?1",
                    params![session.to_string(), parent.map(|id: Uuid| id.to_string())],
                )
                .unwrap();
        }
        let mut ancestors = |session: Uuid| {
            let input = raw_input(session, 1, json!({}), None);
            store.commit_raw_object(input).unwrap()["ancestor_session_ids"].clone()
        };
        assert_eq!(ancestors(root), json!([]));
        assert_eq!(ancestors(worker), json!([root.to_string()]));
        assert_eq!(
            ancestors(nested),
            json!([worker.to_string(), root.to_string()])
        );
    }

    #[test]
    fn transcript_continuity_machine_upgrade_waits_for_previous_history() {
        let mut store = catalog();
        let session = Uuid::new_v4();
        let first = Uuid::new_v4().to_string();
        let next = Uuid::new_v4().to_string();
        for (offset, generation) in [(0, &first), (1, &next)] {
            let mut input = raw_input(session, offset, json!({}), None);
            input.render_state = "ready".into();
            input.render_manifest = Some(
                json!({
                    "generation_id": generation,
                    "parser_revision": format!("engine-parser-v{}", 5 + offset),
                    "ordering_revision": "order-v1",
                    "object_id": input.object_hash,
                    "object_hash": input.object_hash,
                    "payload_hash": input.payload_hash,
                    "object_path": input.object_path,
                    "event_count": 1, "user_messages": 1, "render_source": "laptop",
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            let result = store.commit_raw_object(input).unwrap();
            assert_eq!(result["created"], true, "{result}");
            assert_eq!(result["render_served"], offset == 0, "{result}");
            let served: String = store
                .conn
                .query_row(
                    "SELECT current_render_generation FROM sessions WHERE session_id = ?1",
                    [session.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(served, first);
        }
    }

    #[test]
    fn append_without_the_init_record_keeps_the_parent_call_and_run() {
        let mut store = catalog();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        append(&mut store, parent, 0, json!({"provider_session_id":"root"}));
        append(
            &mut store,
            child,
            0,
            json!({"provider_session_id":"worker", "is_subagent":true,
                   "parent_provider_session_id":"root", "parent_tool_call_id":"task", "workflow_run_id":"run"}),
        );
        append(
            &mut store,
            child,
            1,
            json!({"provider_session_id":"worker", "is_subagent":true,
                   "parent_tool_call_id":null, "workflow_run_id":" "}),
        );
        append(
            &mut store,
            child,
            2,
            json!({"provider_session_id":"worker", "is_subagent":true,
                   "parent_provider_session_id":"different", "parent_tool_call_id":"other", "workflow_run_id":"other"}),
        );
        let count: i64 = store.conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE session_id=?1 AND subagent_parent_session_id=?2
             AND subagent_parent_provider_session_id='root' AND subagent_parent_tool_call_id='task'
             AND subagent_run_id='run'",
            params![child.to_string(), parent.to_string()], |r| r.get(0),
        ).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn replacing_a_shadow_parent_moves_only_children_of_the_same_native_session() {
        for (replacement_native, ambiguous) in [
            (Some("root"), false),
            (Some("root"), true),
            (Some("new-conversation"), false),
            (None, false),
        ] {
            let mut store = catalog();
            let shadow = Uuid::new_v4();
            let managed = Uuid::new_v4();
            let child = Uuid::new_v4();
            append(&mut store, shadow, 0, json!({"provider_session_id":"root"}));
            append(
                &mut store,
                child,
                0,
                json!({"provider_session_id":"worker", "is_subagent":true,
                       "parent_provider_session_id":"root", "parent_tool_call_id":"task"}),
            );
            if ambiguous {
                append(
                    &mut store,
                    Uuid::new_v4(),
                    0,
                    json!({"provider_session_id":"root"}),
                );
            }
            append_epoch(
                &mut store,
                managed,
                0,
                json!({"provider_session_id":replacement_native}),
                Some(shadow),
            );
            let (parent, call): (String, String) = store
                .conn
                .query_row(
                    "SELECT subagent_parent_session_id, subagent_parent_tool_call_id
                     FROM sessions WHERE session_id=?1",
                    params![child.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            let expected = if replacement_native == Some("root") && !ambiguous {
                managed
            } else {
                shadow
            };
            assert_eq!(parent, expected.to_string());
            assert_eq!(call, "task");
        }
    }

    #[test]
    fn missing_spawn_target_never_binds_its_only_known_sibling() {
        let mut store = catalog();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        append(&mut store, parent, 0, json!({"provider_session_id":"root"}));
        append(
            &mut store,
            child,
            0,
            json!({"provider_session_id":"known", "is_subagent":true, "parent_provider_session_id":"root"}),
        );
        for (native, expected) in [("missing", None), ("known", Some("call-known"))] {
            let fact = json!({"kind":"delegation.spawn","payload":{"children":[{
                "provider_session_id":native, "parent_tool_call_id":format!("call-{native}")
            }]}});
            apply_delegation_lineage(
                &store.conn,
                &parent.to_string(),
                "omp",
                Some("1"),
                "device",
                &["root".into()],
                &[fact],
                &Map::new(),
                3,
                Utc::now(),
            )
            .unwrap();
            let call: Option<String> = store
                .conn
                .query_row(
                    "SELECT subagent_parent_tool_call_id FROM sessions WHERE session_id=?1",
                    params![child.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(call.as_deref(), expected);
        }
    }
}
