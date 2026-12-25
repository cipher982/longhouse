//! Render shadow projector (`step_render_shadow_once`), epoch spool building,
//! and host render manifest sealing.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::object_store::{encode_render_object_payload, ImmutableObjectStore, MAX_MEDIA_BYTES};
use crate::transcript_render::{
    is_tool_start, read_raw_object, semantic_event_included, RenderObjectSpec,
};
use crate::AppState;

use super::titles::title_source_excerpt;
use super::{race_cancel, render_order_key_json_array, render_preview};

const RENDER_SHADOW_SWEEP_BATCH: usize = 4;
const RENDER_SHADOW_RECORD_CHUNK: usize = 1_000;
const RENDER_SHADOW_REBUILD_PAGE_ROWS: i64 = 1_000;
const RENDER_SHADOW_WRITER_HEADROOM_MAX_PRIMARY: i64 = 8;
const RENDER_SHADOW_MAX_BACKOFF_ENTRIES: usize = 1_024;
const RENDER_SHADOW_BACKOFF_SECS: u64 = 30 * 60;
/// The candidate list rescans every raw object at boot and hourly: about 5 s
/// on a 14 GB catalog, the default catalog deadline, so the scan was aborted
/// and retried a minute later until the page cache warmed. Nobody waits on it.
const RENDER_SHADOW_CANDIDATES_TIMEOUT: Duration = Duration::from_secs(60);
const RENDER_SHADOW_SPOOL_DIR: &str = "normalizer-spool";
const CAPTURE_WITNESS_KIND: &str = "capture.witness";

// ---------------------------------------------------------------------------
// 4. Render Shadow Projector (`step_render_shadow_once`)
// ---------------------------------------------------------------------------

struct SpoolFileGuard {
    path: PathBuf,
}

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        if path.as_os_str().is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _ = fs::remove_file(&path);
            });
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Execute one deterministic render-shadow sweep batch using `state.host.normalizer`.
/// Returns the number of candidate sessions processed.
pub async fn step_render_shadow_once(
    state: &AppState,
    backoff: &mut HashMap<String, Instant>,
) -> Result<usize> {
    let cfg = state.projectors.config();
    if !cfg.render_shadow_enabled || !state.host.normalizer.is_available() {
        return Ok(0);
    }
    let cancel = &state.lifecycle.cancel;

    // Check catalog writer headroom before taking on derived work.
    let Some(ping_res) = race_cancel(cancel, state.catalog.call("ping.v2", json!({}))).await else {
        return Ok(0);
    };
    if let Ok(ping) = ping_res {
        let admission = ping.get("writer_admission");
        let depth = admission
            .and_then(|a| a.get("depth"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let derived = admission
            .and_then(|a| a.get("derived_depth"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if depth.saturating_sub(derived) > RENDER_SHADOW_WRITER_HEADROOM_MAX_PRIMARY {
            return Ok(0);
        }
    }

    // Probe normalizer revision once if unknown.
    if state.host.normalizer.cached_revision().is_none() {
        let _ = race_cancel(cancel, state.host.normalizer.request(&json!({}))).await;
    }
    let revision = state.host.normalizer.cached_revision();

    // Evict expired backoff entries and enforce hard cap.
    let now = Instant::now();
    backoff.retain(|_, until| *until > now);
    if backoff.len() > RENDER_SHADOW_MAX_BACKOFF_ENTRIES {
        let excess = backoff.len() - RENDER_SHADOW_MAX_BACKOFF_ENTRIES;
        let keys: Vec<String> = backoff.keys().take(excess).cloned().collect();
        for k in keys {
            backoff.remove(&k);
        }
    }

    let query_limit = (RENDER_SHADOW_SWEEP_BATCH + backoff.len()).min(100) as i64;
    let Some(cand_res) = race_cancel(
        cancel,
        state.catalog.call_with_timeout(
            "render.shadow.candidates.v2",
            json!({
                "limit": query_limit,
                "revision": revision,
            }),
            Some(RENDER_SHADOW_CANDIDATES_TIMEOUT),
        ),
    )
    .await
    else {
        return Ok(0);
    };
    let listed = cand_res
        .map_err(|e| anyhow!("render.shadow.candidates.v2 failed: {e}"))?
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Sessions ingest asked for go first, ahead of the sweep and its cooldown.
    let mut candidates = state
        .projectors
        .take_urgent_shadow_sessions(RENDER_SHADOW_SWEEP_BATCH);
    candidates.retain(|sid| !backoff.contains_key(sid));
    let swept: Vec<String> = listed
        .iter()
        .filter_map(|c| c.get("session_id").and_then(Value::as_str))
        .filter(|sid| !backoff.contains_key(*sid) && !candidates.iter().any(|c| c == sid))
        .take(RENDER_SHADOW_SWEEP_BATCH - candidates.len())
        .map(str::to_string)
        .collect();
    candidates.extend(swept);

    let mut processed = 0usize;
    for session_id in candidates {
        if cancel.is_cancelled() {
            break;
        }
        match shadow_one_session(state, &session_id).await {
            Ok(Some(results)) => {
                for chunk in results.chunks(RENDER_SHADOW_RECORD_CHUNK) {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let _ = race_cancel(
                        cancel,
                        state
                            .catalog
                            .call("render.shadow.record.v2", json!({ "results": chunk })),
                    )
                    .await;
                }
                processed += 1;
            }
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(
                    tenant = %state.lifecycle.tenant_id,
                    session_id = %session_id,
                    error = %err,
                    "render shadow session failed; backing off"
                );
                if backoff.len() < RENDER_SHADOW_MAX_BACKOFF_ENTRIES {
                    backoff.insert(
                        session_id,
                        Instant::now() + Duration::from_secs(RENDER_SHADOW_BACKOFF_SECS),
                    );
                }
            }
        }
    }

    Ok(processed)
}

async fn shadow_one_session(state: &AppState, session_id: &str) -> Result<Option<Vec<Value>>> {
    let cancel = &state.lifecycle.cancel;
    let Some(head_res) = race_cancel(
        cancel,
        state.catalog.call(
            "storage.session.rebuild_inputs.v2",
            json!({ "session_id": session_id }),
        ),
    )
    .await
    else {
        return Ok(None);
    };
    let head = head_res.map_err(|e| anyhow!("rebuild_inputs.v2 failed: {e}"))?;
    if head.get("found").and_then(Value::as_bool) != Some(true) {
        return Ok(Some(Vec::new()));
    }

    let sections: Vec<String> = head
        .get("sections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut lists: HashMap<String, Vec<Value>> = HashMap::new();
    for section in sections {
        let mut rows: Vec<Value> = Vec::new();
        let mut after: Value = Value::Null;
        loop {
            let Some(page_res) = race_cancel(
                cancel,
                state.catalog.call(
                    "storage.session.rebuild_inputs.page.v2",
                    json!({
                        "session_id": session_id,
                        "section": section,
                        "after": after,
                        "limit": RENDER_SHADOW_REBUILD_PAGE_ROWS,
                    }),
                ),
            )
            .await
            else {
                return Ok(None);
            };
            let page = page_res.map_err(|e| anyhow!("rebuild_inputs.page.v2 failed: {e}"))?;
            if let Some(arr) = page.get("rows").and_then(Value::as_array) {
                rows.extend(arr.iter().cloned());
            }
            let next = page.get("next").cloned().unwrap_or(Value::Null);
            if next.is_null() {
                break;
            }
            after = next;
        }
        lists.insert(section, rows);
    }

    let raw_objects = lists.remove("raw_objects").unwrap_or_default();
    let facts = lists.remove("facts").unwrap_or_default();
    let render_objects = lists.remove("render_objects").unwrap_or_default();
    let media_rows = lists.remove("media").unwrap_or_default();
    let checked_rows = lists.remove("checked").unwrap_or_default();

    let checked_map: HashMap<String, (String, String)> = checked_rows
        .iter()
        .filter_map(|r| {
            Some((
                r.get("envelope_id")?.as_str()?.to_string(),
                (
                    r.get("outcome")?.as_str()?.to_string(),
                    r.get("revision")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
            ))
        })
        .collect();

    let mut capture_by_epoch_pos: HashMap<(String, i64), Value> = HashMap::new();
    for fact in &facts {
        if fact.get("kind").and_then(Value::as_str) == Some(CAPTURE_WITNESS_KIND) {
            if let (Some(ep), Some(pos)) = (
                fact.get("source_epoch").and_then(Value::as_str),
                fact.get("source_position").and_then(Value::as_i64),
            ) {
                capture_by_epoch_pos.insert((ep.to_string(), pos), fact.clone());
            }
        }
    }

    let render_by_envelope: HashMap<String, Value> = render_objects
        .into_iter()
        .filter_map(|r| {
            let env_id = r.get("source_envelope_id")?.as_str()?.to_string();
            Some((env_id, r))
        })
        .collect();

    let mut media_by_envelope: HashMap<String, Vec<Value>> = HashMap::new();
    for m in media_rows {
        if let Some(env_id) = m.get("envelope_id").and_then(Value::as_str) {
            media_by_envelope
                .entry(env_id.to_string())
                .or_default()
                .push(m);
        }
    }

    let mut epochs: BTreeMap<(String, String, String, String), Vec<Value>> = BTreeMap::new();
    for row in raw_objects {
        let key = (
            row.get("machine_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            row.get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            row.get("opaque_source_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            row.get("source_epoch")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        epochs.entry(key).or_default().push(row);
    }

    let epoch_opened_map = head.get("epoch_opened_at").and_then(Value::as_object);
    let current_rev = state
        .host
        .normalizer
        .cached_revision()
        .unwrap_or_else(|| "unknown".to_string());
    let mut results: Vec<Value> = Vec::new();
    let mut host_commit_objects: Vec<Value> = Vec::new();
    let mut rebuilt_facts_by_epoch: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    // The generation the normalizer names for this session: the one ingest seals
    // inline host renders into, so an envelope rendered here joins the timeline's
    // generation instead of starting one that can never cover it.
    let mut host_generation: Option<Value> = None;

    for ((_machine, provider, _source, epoch), mut rows) in epochs {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        rows.sort_by_key(|r| r.get("range_start").and_then(Value::as_i64).unwrap_or(0));
        let pending: Vec<&Value> = rows
            .iter()
            .filter(|r| {
                let Some(eid) = r.get("envelope_id").and_then(Value::as_str) else {
                    return false;
                };
                match checked_map.get(eid) {
                    None => true,
                    Some((outcome, rev)) => {
                        outcome == "error"
                            || (outcome == "revision_skew"
                                && state.projectors.config().host_render_enabled)
                            || (rev != &current_rev && current_rev != "unknown")
                    }
                }
            })
            .collect();
        // An envelope shipped before the capture witness existed can never be
        // rebuilt, so it gets a settled answer here and not an error to retry.
        let (pending, unwitnessed): (Vec<&Value>, Vec<&Value>) =
            pending.into_iter().partition(|r| {
                let start = r.get("range_start").and_then(Value::as_i64).unwrap_or(-1);
                capture_by_epoch_pos.contains_key(&(epoch.clone(), start))
            });
        for r in unwitnessed {
            let eid = r.get("envelope_id").and_then(Value::as_str).unwrap_or("");
            let outcome = if render_by_envelope.contains_key(eid) {
                "no_witness"
            } else {
                "raw_only"
            };
            results.push(shadow_result_row(
                session_id,
                r,
                outcome,
                None,
                &current_rev,
                None,
            ));
        }
        if pending.is_empty() {
            continue;
        }

        // Write spool file and build EpochRequest inside spawn_blocking.
        let spool_dir = state.data_dir.join(RENDER_SHADOW_SPOOL_DIR);
        let objects_root = state.objects_root.clone();
        let rows_owned = rows.clone();
        let capture_clone = capture_by_epoch_pos.clone();
        let media_clone = media_by_envelope.clone();
        let epoch_opened = epoch_opened_map
            .and_then(|m| m.get(&epoch))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sid_owned = session_id.to_string();
        let prov_owned = provider.clone();
        let ep_owned = epoch.clone();

        let spool_build = tokio::task::spawn_blocking(move || {
            build_normalizer_epoch_spool(
                &spool_dir,
                &objects_root,
                &sid_owned,
                &prov_owned,
                &ep_owned,
                &epoch_opened,
                &rows_owned,
                &capture_clone,
                &media_clone,
            )
        });
        let Some(spool_join) = race_cancel(cancel, spool_build).await else {
            return Ok(None);
        };
        let (spool_guard, norm_req) = match spool_join {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                for r in pending {
                    results.push(shadow_result_row(
                        session_id,
                        r,
                        "error",
                        Some(format!("spool: {err}")),
                        &current_rev,
                        None,
                    ));
                }
                continue;
            }
            Err(err) => return Err(anyhow!("spool join error: {err}")),
        };

        let started = Instant::now();
        let Some(norm_res) = race_cancel(
            cancel,
            state.host.normalizer.normalize_in_background(&norm_req),
        )
        .await
        else {
            drop(spool_guard);
            return Ok(None);
        };
        drop(spool_guard);

        let response = match norm_res {
            Ok(v) => v,
            Err(err) => {
                for r in pending {
                    results.push(shadow_result_row(
                        session_id,
                        r,
                        "error",
                        Some(format!("normalizer: {err}")),
                        &current_rev,
                        None,
                    ));
                }
                continue;
            }
        };

        let norm_rev = response
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or(&current_rev)
            .to_string();
        let generation = response.get("generation").filter(|g| g.is_object());
        let per_env_us = (started.elapsed().as_micros() / (rows.len().max(1) as u128)) as i64;
        let answers_by_start: HashMap<i64, &Value> = response
            .get("envelopes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| Some((e.get("range_start")?.as_i64()?, e)))
                    .collect()
            })
            .unwrap_or_default();

        for r in pending {
            let start = r.get("range_start").and_then(Value::as_i64).unwrap_or(-1);
            let eid = r.get("envelope_id").and_then(Value::as_str).unwrap_or("");
            let Some(answer) = answers_by_start.get(&start) else {
                results.push(shadow_result_row(
                    session_id,
                    r,
                    "error",
                    Some("normalizer omitted envelope answer".to_string()),
                    &norm_rev,
                    Some(per_env_us),
                ));
                continue;
            };
            if let Some(err_str) = answer.get("error").and_then(Value::as_str) {
                results.push(shadow_result_row(
                    session_id,
                    r,
                    "error",
                    Some(err_str.to_string()),
                    &norm_rev,
                    Some(per_env_us),
                ));
                continue;
            }

            // An intentionally withheld render has no object. A successful
            // empty render DOES have an object: it accounts for this source
            // range when the catalog checks the new generation's coverage.
            let laptop_obj = render_by_envelope.get(eid);
            let render = &answer["render"];
            if render["withheld"] == true {
                results.push(shadow_result_row(
                    session_id,
                    r,
                    if laptop_obj.is_some() {
                        "error"
                    } else {
                        "raw_only"
                    },
                    Some("withheld".into()),
                    &norm_rev,
                    Some(per_env_us),
                ));
                continue;
            }
            let Some(rebuilt_records) = render["records"].as_array() else {
                results.push(shadow_result_row(
                    session_id,
                    r,
                    "error",
                    Some("missing render records".into()),
                    &norm_rev,
                    Some(per_env_us),
                ));
                continue;
            };
            let outcome = if let Some(lobj) = laptop_obj {
                let laptop_rev = lobj
                    .get("parser_revision")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !laptop_rev.is_empty() && !norm_rev.split('+').any(|p| p == laptop_rev) {
                    "revision_skew"
                } else {
                    "match"
                }
            } else {
                "raw_only"
            };

            let needs_render = matches!(outcome, "revision_skew" | "mismatch" | "raw_only");
            if needs_render && state.projectors.config().host_render_enabled {
                let Some(generation) = generation else {
                    results.push(shadow_result_row(
                        session_id,
                        r,
                        "error",
                        Some("missing render generation".into()),
                        &norm_rev,
                        Some(per_env_us),
                    ));
                    continue;
                };
                if rebuilt_records.is_empty()
                    && laptop_obj
                        .and_then(|obj| obj["event_count"].as_i64())
                        .is_some_and(|n| n > 0)
                {
                    results.push(shadow_result_row(
                        session_id,
                        r,
                        "error",
                        Some("empty rebuild of populated source".into()),
                        &norm_rev,
                        Some(per_env_us),
                    ));
                    continue;
                }
                let generation_id = generation["generation_id"].as_str().unwrap_or("");
                let parser_revision = generation["parser_revision"].as_str().unwrap_or("");
                let seal_root = state.objects_root.clone();
                let seal_spec = json!({
                    "format_version": 3,
                    "session_id": session_id,
                    "render_generation": generation_id,
                    "parser_revision": parser_revision,
                    "ordering_revision": generation["ordering_revision"],
                    "machine_id": r.get("machine_id").and_then(Value::as_str).unwrap_or("host"),
                    "provider": provider,
                    "opaque_source_id": r.get("opaque_source_id").and_then(Value::as_str).unwrap_or(""),
                    "source_epoch": epoch,
                    "source_envelope_id": eid,
                    "records": rebuilt_records,
                });
                let tenant_for_seal = r
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&state.lifecycle.tenant_id)
                    .to_string();
                let eid_owned = eid.to_string();
                let rev_owned = parser_revision.to_string();
                let seal_task = tokio::task::spawn_blocking(move || {
                    seal_host_render_manifest(
                        &seal_root,
                        &tenant_for_seal,
                        &eid_owned,
                        &rev_owned,
                        &seal_spec,
                    )
                });
                let Some(sealed) = race_cancel(cancel, seal_task).await else {
                    return Ok(None);
                };
                if let Ok(manifest) = sealed.map_err(anyhow::Error::from).and_then(|r| r) {
                    host_commit_objects.push(manifest);
                    host_generation = Some(generation.clone());
                    if let Some(facts) = render["facts"].as_array() {
                        let non_capture: Vec<Value> = facts
                            .iter()
                            .filter(|f| {
                                f.is_object()
                                    && !f
                                        .get("kind")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .starts_with("capture.")
                            })
                            .cloned()
                            .collect();
                        if !non_capture.is_empty() {
                            rebuilt_facts_by_epoch
                                .entry(epoch.to_string())
                                .or_default()
                                .extend(non_capture);
                        }
                    }
                    results.push(shadow_result_row(
                        session_id,
                        r,
                        "host_rendered",
                        Some(format!("generation {generation_id}")),
                        &norm_rev,
                        Some(per_env_us),
                    ));
                    continue;
                }
                results.push(shadow_result_row(
                    session_id,
                    r,
                    "error",
                    Some("host render seal failed".into()),
                    &norm_rev,
                    Some(per_env_us),
                ));
                continue;
            }

            results.push(shadow_result_row(
                session_id,
                r,
                outcome,
                needs_render.then(|| "host rendering disabled".to_string()),
                &norm_rev,
                Some(per_env_us),
            ));
        }
    }

    if let Some(generation) = host_generation {
        for chunk in host_commit_objects.chunks(1_000) {
            let Some(answer) = race_cancel(
                cancel,
                state.catalog.call(
                    "storage.render.host_commit.v2",
                    json!({
                        "session_id": session_id,
                        "generation_id": generation["generation_id"],
                        "parser_revision": generation["parser_revision"],
                        "ordering_revision": generation["ordering_revision"],
                        "objects": chunk,
                        "promote": true,
                    }),
                ),
            )
            .await
            else {
                return Ok(None);
            };
            let refused = match answer {
                Ok(answer) if answer.get("written").is_some() => continue,
                Ok(answer) => answer.to_string(),
                Err(err) => err.to_string(),
            };
            // A render the catalog did not take is not served: record it as an
            // error so the next sweep renders the envelope again.
            for row in results
                .iter_mut()
                .filter(|r| r["outcome"] == "host_rendered")
            {
                row["outcome"] = json!("error");
                row["detail"] = json!(format!("host commit refused: {refused}"));
            }
            return Ok(Some(results));
        }
        for (source_epoch, facts) in rebuilt_facts_by_epoch {
            for chunk in facts.chunks(1_000) {
                let saved = race_cancel(
                    cancel,
                    state.catalog.call(
                        "session.provider_facts.insert.v2",
                        json!({
                            "session_id": session_id,
                            "source_epoch": source_epoch,
                            "provider_facts": chunk,
                        }),
                    ),
                )
                .await;
                // The render is served either way; the next parser revision
                // tries the facts again.
                if let Some(Err(err)) = saved {
                    tracing::warn!(
                        "render shadow could not save {} fact(s) of session {session_id}: {err}",
                        chunk.len()
                    );
                }
            }
        }
    }

    Ok(Some(results))
}

#[allow(clippy::too_many_arguments)]
fn build_normalizer_epoch_spool(
    spool_dir: &Path,
    objects_root: &Path,
    session_id: &str,
    provider: &str,
    epoch: &str,
    epoch_opened_at: &str,
    rows: &[Value],
    capture: &HashMap<(String, i64), Value>,
    media_by_envelope: &HashMap<String, Vec<Value>>,
) -> Result<(SpoolFileGuard, Value)> {
    fs::create_dir_all(spool_dir)?;
    let spool_path = spool_dir.join(format!("epoch-{}.bin", Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&spool_path)?;
    let guard = SpoolFileGuard {
        path: spool_path.clone(),
    };

    let mut offset: u64 = 0;
    let mut envelopes: Vec<Value> = Vec::with_capacity(rows.len());
    let mut wanted_media: BTreeMap<String, Value> = BTreeMap::new();

    for row in rows {
        let obj_path = row
            .get("object_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("raw row missing object_path"))?;
        let obj_hash = row
            .get("object_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("raw row missing object_hash"))?;
        let tenant_id = row.get("tenant_id").and_then(Value::as_str);
        let decoded = read_raw_object(objects_root, obj_path, obj_hash, tenant_id)
            .map_err(|e| anyhow!("read raw object failed: {e}"))?;

        let mut wire_records = Vec::with_capacity(decoded.spec.records.len());
        for rec in &decoded.spec.records {
            file.write_all(&rec.data)?;
            wire_records.push(json!({
                "source_position": rec.source_position,
                "length": rec.data.len(),
            }));
            offset += rec.data.len() as u64;
        }

        let range_start = row.get("range_start").and_then(Value::as_i64).unwrap_or(0);
        let range_end = row.get("range_end").and_then(Value::as_i64).unwrap_or(0);
        let mut facts = Vec::new();
        if let Some(w) = capture.get(&(epoch.to_string(), range_start)) {
            facts.push(json!({
                "kind": w.get("kind"),
                "at": w.get("at"),
                "source_position": w.get("source_position"),
                "payload": w.get("payload"),
            }));
        }

        let env_id = row.get("envelope_id").and_then(Value::as_str).unwrap_or("");
        let mut refs = Vec::new();
        if let Some(m_list) = media_by_envelope.get(env_id) {
            for m in m_list {
                if let Some(mhash) = m.get("media_hash").and_then(Value::as_str) {
                    refs.push(json!({
                        "sha256": mhash,
                        "source_position": range_start,
                        "ref_key": m.get("ref_key").and_then(Value::as_str).unwrap_or(""),
                        "availability": "available",
                    }));
                    wanted_media
                        .entry(mhash.to_string())
                        .or_insert_with(|| m.clone());
                }
            }
        }

        envelopes.push(json!({
            "range_start": range_start,
            "range_end": range_end,
            "records": wire_records,
            "facts": facts,
            "media": refs,
        }));
    }

    let store = ImmutableObjectStore::new(objects_root.to_path_buf());
    let mut media_map = Map::new();
    for (mhash, _m) in wanted_media {
        let blob = store
            .read_media_blob(&mhash, MAX_MEDIA_BYTES)
            .map_err(|e| anyhow!("read media blob {mhash} failed: {e}"))?;
        file.write_all(&blob)?;
        media_map.insert(mhash, json!({ "offset": offset, "length": blob.len() }));
        offset += blob.len() as u64;
    }
    file.flush()?;

    let range_kind = rows
        .first()
        .and_then(|r| r.get("range_kind"))
        .and_then(Value::as_str)
        .unwrap_or("byte_offset");

    let req = json!({
        "id": epoch,
        "provider": provider,
        "session_id": session_id,
        "source_epoch": epoch,
        "epoch_opened_at": epoch_opened_at,
        "range_kind": range_kind,
        "spool": spool_path.to_string_lossy(),
        "envelopes": envelopes,
        "media": Value::Object(media_map),
    });
    Ok((guard, req))
}

fn seal_host_render_manifest(
    objects_root: &Path,
    tenant_id: &str,
    source_envelope_id: &str,
    parser_revision: &str,
    render_spec_val: &Value,
) -> Result<Value> {
    let payload = encode_render_object_payload(render_spec_val)
        .map_err(|e| anyhow!("encode host render payload: {e}"))?;
    let spec: RenderObjectSpec = serde_json::from_slice(&payload)?;
    let store = ImmutableObjectStore::new(objects_root.to_path_buf());
    let sealed = store
        .seal_render_object(tenant_id, source_envelope_id, &payload)
        .map_err(|e| anyhow!("seal host render object: {e}"))?;

    let first_ok = spec
        .records
        .first()
        .and_then(|r| serde_json::to_string(&render_order_key_json_array(&spec, r)).ok());
    let last_ok = spec
        .records
        .last()
        .and_then(|r| serde_json::to_string(&render_order_key_json_array(&spec, r)).ok());

    let mut user_messages: i64 = 0;
    let mut assistant_messages: i64 = 0;
    let mut tool_calls: i64 = 0;
    let mut first_user: Option<&str> = None;
    let mut last_visible: Option<&str> = None;
    for rec in &spec.records {
        let included = semantic_event_included(&rec.role, rec.interaction_kind.as_deref(), false);
        if rec.role == "user" && included {
            user_messages += 1;
            if first_user.is_none() {
                first_user = rec.content_text.as_deref().filter(|s| !s.is_empty());
            }
        }
        if rec.role == "assistant"
            && rec.tool_name.is_none()
            && !matches!(rec.branch_kind.as_deref(), Some("abandoned" | "reasoning"))
        {
            assistant_messages += 1;
        }
        if rec.tool_name.is_some() && !is_tool_start(rec.item.as_ref()) {
            tool_calls += 1;
        }
        if included {
            if let Some(txt) = rec
                .content_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| rec.tool_output_text.as_deref().filter(|s| !s.is_empty()))
            {
                last_visible = Some(txt);
            }
        }
    }

    Ok(json!({
        "source_envelope_id": source_envelope_id,
        "object_id": sealed.object_hash,
        "object_hash": sealed.object_hash,
        "payload_hash": sealed.payload_hash,
        "object_path": sealed.object_path,
        "uncompressed_size": sealed.uncompressed_bytes,
        "compressed_size": sealed.compressed_bytes,
        "event_count": spec.records.len(),
        "first_order_key": first_ok,
        "last_order_key": last_ok,
        "user_messages": user_messages,
        "assistant_messages": assistant_messages,
        "tool_calls": tool_calls,
        "first_user_message_preview": first_user.map(render_preview),
        "first_user_message_title_source": first_user.and_then(title_source_excerpt),
        "last_visible_text_preview": last_visible.map(render_preview),
        "render_source": "host",
        "object_parser_revision": parser_revision,
        "host_generation": true,
    }))
}

fn shadow_result_row(
    session_id: &str,
    row: &Value,
    outcome: &str,
    detail: Option<String>,
    revision: &str,
    elapsed_us: Option<i64>,
) -> Value {
    json!({
        "envelope_id": row.get("envelope_id").and_then(Value::as_str).unwrap_or(""),
        "session_id": session_id,
        "provider": row.get("provider").and_then(Value::as_str).unwrap_or(""),
        "source_epoch": row.get("source_epoch").and_then(Value::as_str).unwrap_or(""),
        "range_start": row.get("range_start").and_then(Value::as_i64).unwrap_or(0),
        "outcome": outcome,
        "detail": detail.map(|d| d.chars().take(2_000).collect::<String>()),
        "normalizer_revision": revision,
        "elapsed_us": elapsed_us,
    })
}
