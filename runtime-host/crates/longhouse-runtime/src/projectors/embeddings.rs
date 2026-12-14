//! Embeddings v2 projector (`step_embeddings_v2_once`) and turn-bounded episode chunking.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::object_store::sha256_hex;
use crate::transcript_render::{redact_secrets, semantic_event_included, strip_noise};
use crate::AppState;

use super::{ensure_store_binding, parse_i64_or_str, race_cancel, StoreBindingCache};

const EMBEDDING_SOURCE_PAGE_SIZE: i64 = 1_000;
const SYNTHETIC_BENCH_PROJECTS: &[&str] = &["longhouse-bench", "zerg-bench"];

// ---------------------------------------------------------------------------
// 3. Embeddings v2 Projector (`step_embeddings_v2_once`)
// ---------------------------------------------------------------------------

/// Adapter trait so `HostEmbedder::truncate_documents` works seamlessly whether
/// it returns `Vec<String>` or `Vec<(String, bool)>`.
trait TruncatedDocItem {
    fn into_text_and_flag(self) -> (String, bool);
}

impl TruncatedDocItem for String {
    fn into_text_and_flag(self) -> (String, bool) {
        (self, false)
    }
}

impl TruncatedDocItem for (String, bool) {
    fn into_text_and_flag(self) -> (String, bool) {
        self
    }
}

#[derive(Debug, Clone)]
struct EpisodeChunk {
    chunk_index: i64,
    text: String,
    content_hash: String,
    event_index_start: i64,
    event_index_end: i64,
    start_order_time_us: i64,
}

/// Execute one deterministic claim-and-embed batch for embeddings-v2.
pub async fn step_embeddings_v2_once(
    state: &AppState,
    store_binding: &mut StoreBindingCache,
    limit: i64,
) -> Result<usize> {
    let cfg = state.projectors.config();
    if cfg.embeddings_projector_disabled
        || !state.search.is_enabled()
        || !state.host.embedder.is_configured()
    {
        return Ok(0);
    }
    let cancel = &state.lifecycle.cancel;
    let projector_id = state.host.embedder.projector_id().to_string();
    if !ensure_store_binding(state, &projector_id, store_binding).await? {
        return Ok(0);
    }

    let claim_token = Uuid::new_v4().hyphenated().to_string();
    let worker_id = format!("embeddings-v2:{}", cfg.runtime_boot_id);
    let Some(claim_res) = race_cancel(
        cancel,
        state.catalog.call(
            "projector.state.claim.v2",
            json!({
                "projector": projector_id,
                "worker_id": worker_id,
                "claim_token": claim_token,
                "now": Utc::now().to_rfc3339(),
                "lease_seconds": cfg.embedding_lease_secs,
                "limit": limit.clamp(1, 32),
            }),
        ),
    )
    .await
    else {
        return Ok(0);
    };
    let claim = claim_res.map_err(|e| anyhow!("embeddings claim failed: {e}"))?;
    let claimed = claim
        .get("claimed")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("catalog returned invalid embedding claims"))?;

    for row in claimed {
        if cancel.is_cancelled() {
            break;
        }
        run_embeddings_v2_claim(state, &projector_id, row, &claim_token, store_binding).await;
    }

    Ok(claimed.len())
}

async fn run_embeddings_v2_claim(
    state: &AppState,
    projector_id: &str,
    row: &Value,
    claim_token: &str,
    store_binding: &mut StoreBindingCache,
) {
    let cancel = &state.lifecycle.cancel;
    let Some(session_id) = row
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .map(str::to_string)
    else {
        return;
    };
    let Some(claimed_revision) = parse_i64_or_str(row.get("claimed_revision")) else {
        return;
    };

    match project_embeddings_v2_session(state, &session_id, claimed_revision).await {
        Ok(Some(true)) => {
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.complete.v2",
                    json!({
                        "projector": projector_id,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "completed_revision": claimed_revision,
                        "completed_at": Utc::now().to_rfc3339(),
                    }),
                ),
            )
            .await;
        }
        Ok(Some(false)) => {
            // Partial progress (hit max chunks per pass): release quickly for next pass.
            let failed_at = Utc::now();
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.fail.v2",
                    json!({
                        "projector": projector_id,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": "partial_progress",
                        "error_message": "embedding pass reached chunk limit",
                        "failed_at": failed_at.to_rfc3339(),
                        "retry_at": (failed_at + ChronoDuration::seconds(1)).to_rfc3339(),
                    }),
                ),
            )
            .await;
        }
        Ok(None) => {}
        Err((code, msg)) => {
            store_binding.invalidate();
            let failures = row
                .get("failure_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(6) as u32;
            let delay_secs = (5i64 * (1i64 << failures)).min(300);
            let failed_at = Utc::now();
            let retry_at = if code.ends_with("_permanent") {
                failed_at
            } else {
                failed_at + ChronoDuration::seconds(delay_secs)
            };
            let truncated_msg: String = msg.chars().take(2_048).collect();
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.fail.v2",
                    json!({
                        "projector": projector_id,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": code,
                        "error_message": truncated_msg,
                        "failed_at": failed_at.to_rfc3339(),
                        "retry_at": retry_at.to_rfc3339(),
                    }),
                ),
            )
            .await;
            tracing::warn!(
                tenant = %state.lifecycle.tenant_id,
                session_id = %session_id,
                code = %code,
                error = %truncated_msg,
                "embeddings-v2 projection failed"
            );
        }
    }
}

/// Returns `Ok(Some(true))` when fully embedded, `Ok(Some(false))` on partial pass,
/// `Ok(None)` when cancelled cleanly.
async fn project_embeddings_v2_session(
    state: &AppState,
    session_id: &str,
    claimed_revision: i64,
) -> std::result::Result<Option<bool>, (&'static str, String)> {
    let cancel = &state.lifecycle.cancel;
    let cfg = state.projectors.config();
    let embedder = &state.host.embedder;
    let model = embedder.model_name().to_string();
    let dims = embedder.dims();

    let Some(snap_res) = race_cancel(
        cancel,
        state.catalog.call(
            "storage.session.render_objects.ids.v2",
            json!({
                "session_id": session_id,
                "generation_id": Value::Null,
                "snapshot_revision": claimed_revision,
                "after_object_id": Value::Null,
                "limit": 1,
            }),
        ),
    )
    .await
    else {
        return Ok(None);
    };
    let snapshot = snap_res.map_err(|e| ("embedding_projection_failed", e.to_string()))?;
    if snapshot.get("deleted").and_then(Value::as_bool) == Some(true)
        || snapshot.get("retired").and_then(Value::as_bool) == Some(true)
    {
        let _ = race_cancel(
            cancel,
            state.search.call(
                "search.session.delete.v2",
                json!({ "session_id": session_id }),
            ),
        )
        .await;
        return Ok(Some(true));
    }
    if snapshot.get("found").and_then(Value::as_bool) != Some(true)
        || parse_i64_or_str(snapshot.get("snapshot_revision")) != Some(claimed_revision)
    {
        return Err((
            "embedding_projection_failed",
            "catalog render snapshot unavailable or drifted".into(),
        ));
    }
    let Some(generation_id) = snapshot
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .map(str::to_string)
    else {
        return Ok(Some(true));
    };
    let snap_session = snapshot
        .get("session")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            (
                "embedding_projection_failed",
                "missing session metadata".into(),
            )
        })?;
    if let Some(proj) = snap_session.get("project").and_then(Value::as_str) {
        if SYNTHETIC_BENCH_PROJECTS.contains(&proj) {
            let _ = race_cancel(
                cancel,
                state.search.call(
                    "search.session.delete.v2",
                    json!({ "session_id": session_id }),
                ),
            )
            .await;
            return Ok(Some(true));
        }
    }
    let expected_owner = snap_session
        .get("owner_id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .ok_or_else(|| ("embedding_projection_failed", "missing owner_id".into()))?;

    // Page clean records from searchd's published snapshot.
    let mut records: Vec<Value> = Vec::new();
    let mut after: Value = Value::Null;
    let mut owner_id: Option<String> = None;
    let mut expected_events: Option<usize> = None;

    loop {
        let Some(page_res) = race_cancel(
            cancel,
            state.search.call(
                "search.embedding.source.v2",
                json!({
                    "session_id": session_id,
                    "expected_generation_id": generation_id,
                    "expected_revision": claimed_revision.to_string(),
                    "after": after,
                    "limit": EMBEDDING_SOURCE_PAGE_SIZE,
                }),
            ),
        )
        .await
        else {
            return Ok(None);
        };
        let page = page_res.map_err(|e| ("embedding_projection_failed", e.to_string()))?;
        if page.get("found").and_then(Value::as_bool) != Some(true) {
            return Err((
                "search_publication_pending",
                "searchd has not published this render generation".into(),
            ));
        }
        let p_owner = page
            .get("owner_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    "embedding_projection_failed",
                    "missing source owner_id".into(),
                )
            })?;
        let p_events = page
            .get("event_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| ("embedding_projection_failed", "invalid event_count".into()))?
            as usize;
        if p_owner != expected_owner {
            return Err((
                "embedding_projection_failed",
                "source owner_id mismatch".into(),
            ));
        }
        if owner_id.is_none() {
            owner_id = Some(p_owner.to_string());
            expected_events = Some(p_events);
        }
        if let Some(arr) = page.get("records").and_then(Value::as_array) {
            records.extend(arr.iter().cloned());
        }
        if page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
        let next_cursor = page.get("next_cursor").cloned().unwrap_or(Value::Null);
        if !next_cursor.is_array() || next_cursor == after {
            return Err((
                "embedding_projection_failed",
                "invalid embedding source cursor".into(),
            ));
        }
        after = next_cursor;
    }

    if Some(records.len()) != expected_events {
        return Err((
            "embedding_projection_failed",
            "embedding source event count mismatch".into(),
        ));
    }
    let owner = owner_id.unwrap_or(expected_owner);

    // Build turn-bounded episode chunks inside spawn_blocking (CPU-heavy text cleaning).
    let chunk_handle = tokio::task::spawn_blocking(move || build_episode_chunks(&records));
    let Some(chunks_res) = race_cancel(cancel, chunk_handle).await else {
        return Ok(None);
    };
    let mut chunks = chunks_res.map_err(|e| {
        (
            "embedding_projection_failed",
            format!("chunk task join: {e}"),
        )
    })?;

    // Budget every chunk with the embedder's own tokenizer so content_hash matches model input.
    if !chunks.is_empty() {
        let raw_texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let Some(trunc_res) = race_cancel(cancel, embedder.truncate_documents(&raw_texts)).await
        else {
            return Ok(None);
        };
        let budgeted = trunc_res.map_err(|e| {
            let code = if e.is_retryable() {
                "embedding_projection_failed"
            } else {
                "embedding_config_permanent"
            };
            (code, format!("truncate_documents: {e}"))
        })?;
        if budgeted.len() != chunks.len() {
            return Err((
                "embedding_projection_failed",
                "truncate_documents length mismatch".into(),
            ));
        }
        for (chunk, item) in chunks.iter_mut().zip(budgeted.into_iter()) {
            let (text, _truncated) = item.into_text_and_flag();
            chunk.content_hash = sha256_hex(text.as_bytes());
            chunk.text = text;
        }
    }

    // Check existing hashes in searchd so unchanged episodes are reused without re-embedding.
    let Some(hashes_res) = race_cancel(
        cancel,
        state.search.call(
            "search.embedding.hashes.v2",
            json!({
                "session_id": session_id,
                "model": model,
                "dims": dims,
            }),
        ),
    )
    .await
    else {
        return Ok(None);
    };
    let hashes_payload = hashes_res.map_err(|e| ("embedding_projection_failed", e.to_string()))?;
    if hashes_payload
        .get("published_generation_id")
        .and_then(Value::as_str)
        != Some(generation_id.as_str())
        || hashes_payload
            .get("published_revision")
            .and_then(Value::as_str)
            != Some(&claimed_revision.to_string())
    {
        return Err((
            "search_publication_pending",
            "searchd generation drifted before embedding write".into(),
        ));
    }
    let existing_hashes: HashMap<i64, String> = hashes_payload
        .get("hashes")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| Some((k.parse::<i64>().ok()?, v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();

    let mut all_missing: Vec<&EpisodeChunk> = Vec::new();
    let mut reused: Vec<Value> = Vec::new();
    for chunk in &chunks {
        if existing_hashes.get(&chunk.chunk_index).map(String::as_str)
            == Some(chunk.content_hash.as_str())
        {
            reused.push(json!({
                "episode_ordinal": chunk.chunk_index,
                "event_index_start": chunk.event_index_start,
                "event_index_end": chunk.event_index_end,
                "start_order_time_us": chunk.start_order_time_us,
                "content_hash": chunk.content_hash,
            }));
        } else {
            all_missing.push(chunk);
        }
    }

    let max_per_pass = cfg.embedding_max_chunks_per_pass.max(1);
    let complete = all_missing.len() <= max_per_pass;
    let missing_slice = &all_missing[..all_missing.len().min(max_per_pass)];
    let desired_ordinals: Vec<i64> = chunks.iter().map(|c| c.chunk_index).collect();

    // Split missing episodes into bounded count/char batches.
    let mut batches: Vec<Vec<&EpisodeChunk>> = Vec::new();
    let mut current: Vec<&EpisodeChunk> = Vec::new();
    let mut chars: usize = 0;
    for &chunk in missing_slice {
        let len = chunk.text.len();
        if !current.is_empty()
            && (current.len() >= cfg.embedding_batch_size
                || chars + len > cfg.embedding_batch_chars)
        {
            batches.push(std::mem::take(&mut current));
            chars = 0;
        }
        current.push(chunk);
        chars += len;
    }
    if !current.is_empty() {
        batches.push(current);
    }

    let total_batches = batches.len();
    for (idx, batch) in batches.into_iter().enumerate() {
        let is_last = complete && idx + 1 == total_batches;
        let texts: Vec<String> = batch.iter().map(|c| c.text.clone()).collect();
        let Some(vec_res) = race_cancel(cancel, embedder.embed_documents(&texts)).await else {
            return Ok(None);
        };
        let vectors = vec_res.map_err(|e| {
            let code = if e.is_retryable() {
                "embedding_projection_failed"
            } else {
                "embedding_config_permanent"
            };
            (code, format!("embed_documents: {e}"))
        })?;
        if vectors.len() != batch.len() {
            return Err((
                "embedding_projection_failed",
                "embed_documents returned wrong vector count".into(),
            ));
        }

        let mut episodes = Vec::with_capacity(batch.len());
        for (chunk, vec) in batch.iter().zip(vectors.iter()) {
            let b64 = encode_unit_f32_le_b64(vec, dims)
                .map_err(|e| ("embedding_projection_failed", e.to_string()))?;
            episodes.push(json!({
                "episode_ordinal": chunk.chunk_index,
                "event_index_start": chunk.event_index_start,
                "event_index_end": chunk.event_index_end,
                "start_order_time_us": chunk.start_order_time_us,
                "content_hash": chunk.content_hash,
                "embedding": b64,
            }));
        }

        let Some(write_res) = race_cancel(
            cancel,
            state.search.call(
                "search.embedding.write.v2",
                json!({
                    "session_id": session_id,
                    "owner_id": owner,
                    "generation_id": generation_id,
                    "revision": claimed_revision.to_string(),
                    "model": model,
                    "dims": dims,
                    "complete": is_last,
                    "desired_episode_ordinals": if is_last { Value::from(desired_ordinals.clone()) } else { Value::Null },
                    "reused_episodes": if is_last { Value::from(reused.clone()) } else { Value::Array(Vec::new()) },
                    "episodes": episodes,
                }),
            ),
        )
        .await
        else {
            return Ok(None);
        };
        write_res.map_err(|e| ("embedding_projection_failed", e.to_string()))?;
    }

    if complete && missing_slice.is_empty() {
        let Some(write_res) = race_cancel(
            cancel,
            state.search.call(
                "search.embedding.write.v2",
                json!({
                    "session_id": session_id,
                    "owner_id": owner,
                    "generation_id": generation_id,
                    "revision": claimed_revision.to_string(),
                    "model": model,
                    "dims": dims,
                    "complete": true,
                    "desired_episode_ordinals": desired_ordinals,
                    "reused_episodes": reused,
                    "episodes": [],
                }),
            ),
        )
        .await
        else {
            return Ok(None);
        };
        write_res.map_err(|e| ("embedding_projection_failed", e.to_string()))?;
    }

    Ok(Some(complete))
}

/// Group clean transcript records into user-turn-bounded episode chunks matching
/// `server/zerg/services/session_processing/embeddings.py::iter_turn_chunks`.
fn build_episode_chunks(records: &[Value]) -> Vec<EpisodeChunk> {
    struct CleanEvent {
        clean_idx: i64,
        order_time_us: i64,
        role: String,
        content: String,
    }
    let mut clean_events: Vec<CleanEvent> = Vec::new();
    let mut clean_idx: i64 = 0;

    for rec in records {
        let role = rec.get("role").and_then(Value::as_str).unwrap_or("");
        let kind = rec.get("interaction_kind").and_then(Value::as_str);
        if !semantic_event_included(role, kind, false) {
            continue;
        }
        // Skip pure tool-result rows (matching clean_events.py::extract_content with include_tool_calls=False)
        if role == "tool"
            || (rec
                .get("tool_output_text")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                && rec
                    .get("content_text")
                    .and_then(Value::as_str)
                    .map_or(true, |s| s.trim().is_empty()))
        {
            continue;
        }
        let raw_text = rec
            .get("content_text")
            .and_then(Value::as_str)
            .unwrap_or("");
        if raw_text.trim().is_empty() {
            continue;
        }
        let cleaned = redact_secrets(&strip_noise(raw_text));
        if cleaned.trim().is_empty() {
            continue;
        }
        let ts = rec.get("timestamp").and_then(Value::as_i64).unwrap_or(0);
        clean_events.push(CleanEvent {
            clean_idx,
            order_time_us: ts,
            role: role.to_string(),
            content: cleaned,
        });
        clean_idx += 1;
    }

    // Merge consecutive same-role events into turns, then bundle each user turn
    // through everything up to the next user turn into one episode chunk.
    let mut chunks: Vec<EpisodeChunk> = Vec::new();
    let mut pending_texts: Vec<String> = Vec::new();
    let mut pending_start: Option<i64> = None;
    let mut pending_end: i64 = 0;
    let mut pending_time_us: i64 = 0;
    let mut prev_role: Option<&str> = None;

    let flush = |chunks: &mut Vec<EpisodeChunk>,
                 texts: &mut Vec<String>,
                 start: &mut Option<i64>,
                 end: i64,
                 time_us: i64| {
        if let Some(ev_start) = start.take() {
            if !texts.is_empty() {
                let combined = texts.join("\n");
                if !combined.trim().is_empty() {
                    let ordinal = chunks.len() as i64;
                    let hash = sha256_hex(combined.as_bytes());
                    chunks.push(EpisodeChunk {
                        chunk_index: ordinal,
                        text: combined,
                        content_hash: hash,
                        event_index_start: ev_start,
                        event_index_end: end,
                        start_order_time_us: time_us,
                    });
                }
                texts.clear();
            }
        }
    };

    for ev in &clean_events {
        let role_changed = prev_role.is_some_and(|r| r != ev.role.as_str());
        if ev.role == "user" && role_changed && pending_start.is_some() {
            flush(
                &mut chunks,
                &mut pending_texts,
                &mut pending_start,
                pending_end,
                pending_time_us,
            );
        }
        if pending_start.is_none() {
            pending_start = Some(ev.clean_idx);
            pending_time_us = ev.order_time_us;
        }
        pending_texts.push(ev.content.clone());
        pending_end = ev.clean_idx;
        prev_role = Some(ev.role.as_str());
    }
    flush(
        &mut chunks,
        &mut pending_texts,
        &mut pending_start,
        pending_end,
        pending_time_us,
    );

    chunks
}

fn encode_unit_f32_le_b64(vec: &[f32], expected_dims: usize) -> Result<String> {
    if vec.len() < expected_dims {
        anyhow::bail!("embedding dims {} < expected {}", vec.len(), expected_dims);
    }
    let slice = &vec[..expected_dims];
    let mut sum_sq = 0.0f64;
    for &x in slice {
        if !x.is_finite() {
            anyhow::bail!("embedding contains non-finite float");
        }
        sum_sq += (x as f64) * (x as f64);
    }
    let norm = sum_sq.sqrt();
    if norm <= 1e-6 {
        anyhow::bail!("embedding vector has zero norm");
    }
    let inv = (1.0 / norm) as f32;
    let mut bytes = Vec::with_capacity(expected_dims * 4);
    for &x in slice {
        bytes.extend_from_slice(&(x * inv).to_le_bytes());
    }
    Ok(BASE64_STD.encode(bytes))
}
