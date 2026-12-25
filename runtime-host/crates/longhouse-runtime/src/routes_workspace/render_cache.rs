//! Per-tenant bounded LRU cache of decoded render objects, object root resolution,
//! and storage-v2 render manifest/event readers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::http_util::{i64_field, json_err, str_field};
use longhouse_catalog_core::turn_index::OrderKey;
use crate::transcript_render::{
    codex_script_evidence, decode_render_detail_cursor_token, opens_turn,
    project_recorded_tool_presentation, project_render_events_page, read_render_object,
    render_event_tag, DecodedRenderObject, ObjectReadError, PageCut, RenderDetailCursor,
    RenderPageResult, ScriptRow, CONTEXT_PROMPTS,
};
use crate::AppState;

use super::{MAX_EVENT_BODY_CURSORS, RENDER_MANIFEST_PAGE_LIMIT};

/// Resolve the immutable v2 objects root directory.
///
/// Coordinator note: once `pub objects_root: Option<PathBuf>` is added to `AppState`,
/// check `state.objects_root.clone()` first here before falling back to env vars.
pub fn resolve_objects_root(state: &AppState) -> PathBuf {
    state.objects_root.clone()
}

// ---------------------------------------------------------------------------
// Storage-v2 Render Manifest & Object Reader
// ---------------------------------------------------------------------------

pub(super) struct LoadedRenderPage {
    pub(super) page: RenderPageResult,
    pub(super) generation_id: Option<String>,
    pub(super) abandoned_events: i64,
    /// Anchors for `input_anchor_requests`, in order (see `splice_input_rows`).
    pub(super) input_anchors: Vec<Value>,
}

/// A page of plain rows, with nothing read from the turns around it.
pub(super) async fn read_storage_v2_events_page(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    cursor_token: Option<&str>,
    anchor: &str,
    limit: usize,
    branch_mode: &str,
) -> Result<LoadedRenderPage, Response> {
    read_page(
        state,
        session_id,
        owner_id,
        cursor_token,
        anchor,
        limit,
        branch_mode,
        &[],
        false,
    )
    .await
}

/// A page read that also resolves where Longhouse inputs accepted at these
/// server times stand (one catalogd snapshot for both).
#[allow(clippy::too_many_arguments)]
pub(super) async fn read_storage_v2_events_page_with_inputs(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    cursor_token: Option<&str>,
    anchor: &str,
    limit: usize,
    branch_mode: &str,
    input_anchor_requests: &[Value],
) -> Result<LoadedRenderPage, Response> {
    read_page(
        state,
        session_id,
        owner_id,
        cursor_token,
        anchor,
        limit,
        branch_mode,
        input_anchor_requests,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn read_page(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    cursor_token: Option<&str>,
    anchor: &str,
    limit: usize,
    branch_mode: &str,
    input_anchor_requests: &[Value],
    context: bool,
) -> Result<LoadedRenderPage, Response> {
    let mut generation_id_param: Option<String> = None;
    let mut after_order_key: Option<String> = None;
    let mut before_order_key: Option<String> = None;
    let mut decoded_cursor: Option<RenderDetailCursor> = None;

    if let Some(tok) = cursor_token.filter(|s| !s.trim().is_empty()) {
        let cur = decode_render_detail_cursor_token(tok)
            .map_err(|e| json_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
        if cur.session_id != session_id {
            return Err(json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Cursor belongs to a different session",
            ));
        }
        generation_id_param = Some(cur.render_generation.to_string());
        let ok = cur.order_key();
        let ok_json = serde_json::to_string(&json!([ok.0, ok.1, ok.2, ok.3, ok.4, ok.5, ok.6]))
            .unwrap_or_default();
        if anchor == "tail" {
            before_order_key = Some(ok_json);
        } else {
            after_order_key = Some(ok_json);
        }
        decoded_cursor = Some(cur);
    }

    let manifest = state
        .catalog
        .call(
            "storage.session.render_manifest.v2",
            json!({
                "session_id": session_id.to_string(),
                "owner_id": owner_id.to_string(),
                "generation_id": generation_id_param,
                "anchor": anchor,
                "after_order_key": after_order_key,
                "before_order_key": before_order_key,
                "paths_only": true,
                "limit": RENDER_MANIFEST_PAGE_LIMIT,
                "input_anchor_requests": input_anchor_requests,
            }),
        )
        .await
        .map_err(|err| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd render manifest read failed: {err}"),
            )
        })?;
    let input_anchors: Vec<Value> = manifest
        .get("input_anchors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| vec![Value::Null; input_anchor_requests.len()]);

    if manifest
        .get("stale_generation")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        // Any cursor from a generation other than the current one is refused,
        // even if its row survived the rebuild at the same order key. Row ids
        // are permanent across generations, so clients recover by finding
        // their held row by id from a fresh tail, not by renewing the cursor
        // here.
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "detail": "Transcript generation changed; reload from the latest generation",
                "code": "stale_generation",
                "current_generation_id": manifest.get("current_generation_id").cloned().unwrap_or(Value::Null),
            })),
        )
            .into_response());
    }

    if !manifest
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        // Session may be control-only (no transcript objects yet); return empty page.
        return Ok(LoadedRenderPage {
            page: RenderPageResult {
                session_id: session_id.to_string(),
                generation_id: String::new(),
                branch_mode: branch_mode.to_string(),
                reaches_oldest: true,
                reaches_newest: true,
                ..Default::default()
            },
            generation_id: None,
            abandoned_events: 0,
            input_anchors,
        });
    }

    let current_gen_str = manifest
        .get("current_generation_id")
        .and_then(Value::as_str)
        .or_else(|| {
            manifest
                .pointer("/generation/generation_id")
                .and_then(Value::as_str)
        })
        .map(String::from);

    let generation_uuid = current_gen_str
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or(Uuid::nil());

    let catalog_total = manifest
        .pointer("/generation/event_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let first_order_key = manifest
        .pointer("/generation/first_order_key")
        .or_else(|| manifest.get("first_order_key"))
        .cloned();
    let abandoned_events = i64_field(&manifest, "abandoned_events").unwrap_or(0);
    let objects_truncated = manifest
        .get("objects_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut targets = object_targets(&manifest);
    let mut decoded_objects = load_page_objects(state, &targets, &[]).await?;
    // The rows across the cursor: a call's result, a turn's end or its prompt
    // may stand there, and the page's rows are drawn from them.
    let mut across_unloaded = false;
    if let Some(cur) = decoded_cursor.as_ref().filter(|_| context) {
        for objects in [CONTEXT_OBJECTS, RENDER_MANIFEST_PAGE_LIMIT] {
            let across = across_cursor(state, session_id, owner_id, cur, anchor, objects).await?;
            across_unloaded = across["objects_truncated"].as_bool().unwrap_or(false);
            let more: Vec<_> = object_targets(&across)
                .into_iter()
                .filter(|target| !targets.contains(target))
                .collect();
            decoded_objects.extend(load_page_objects(state, &more, &decoded_objects).await?);
            targets.extend(more);
            if !across_unloaded || holds_context(&decoded_objects, cur, anchor, limit) {
                break;
            }
        }
    }

    let forward = anchor == "start";
    let page = project_render_events_page(
        session_id,
        generation_uuid,
        &decoded_objects,
        branch_mode,
        PageCut {
            anchor,
            cursor: decoded_cursor.as_ref(),
            limit,
            older_unloaded: if forward {
                across_unloaded
            } else {
                objects_truncated
            },
            newer_unloaded: if forward {
                objects_truncated
            } else {
                across_unloaded
            },
            context,
            ..Default::default()
        },
        catalog_total,
        abandoned_events.max(0) as usize,
        first_order_key.as_ref(),
    );

    Ok(LoadedRenderPage {
        abandoned_events: abandoned_events.max(page.abandoned_events as i64),
        page,
        generation_id: current_gen_str,
        input_anchors,
    })
}

/// A window of the newest rows: from a place, or the newest `rows`, to the end.
#[derive(Debug, Clone, Default)]
pub(super) struct TranscriptWindow {
    pub(super) from: Option<OrderKey>,
    /// Rows before `from`, or all the rows when there is no `from`.
    pub(super) rows: usize,
    pub(super) at_most: Option<usize>,
    pub(super) reach: Option<String>,
}

/// Objects listed first for a window. Every step farther back lists as many
/// as are loaded, so at most half of what is read was not needed.
const WINDOW_OBJECTS: usize = 200;
const WINDOW_MOST_OBJECTS: usize = 1000;

/// Reads back from the newest row until the window and the turns before it are
/// loaded. A window too big for the memory budget comes back shorter, with
/// `has_more` set.
pub(super) async fn read_transcript_window(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    window: &TranscriptWindow,
    branch_mode: &str,
    input_anchor_requests: &[Value],
) -> Result<LoadedRenderPage, Response> {
    let mut objects: Vec<Arc<DecodedRenderObject>> = Vec::new();
    let mut first: Option<Value> = None;
    let mut object_cursor: Option<String> = None;
    loop {
        let step = state
            .catalog
            .call(
                "storage.session.render_manifest.v2",
                json!({
                    "session_id": session_id.to_string(),
                    "owner_id": owner_id.to_string(),
                    "generation_id": first.as_ref().map(|m| m["current_generation_id"].clone()),
                    "anchor": "tail",
                    "after_order_key": Value::Null,
                    "before_order_key": Value::Null,
                    "object_cursor": object_cursor,
                    "paths_only": true,
                    "limit": objects.len().clamp(WINDOW_OBJECTS, WINDOW_MOST_OBJECTS),
                    "input_anchor_requests": if first.is_none() { input_anchor_requests } else { &[] },
                }),
            )
            .await
            .map_err(|err| {
                json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("catalogd render manifest read failed: {err}"),
                )
            })?;
        if step["stale_generation"] == true {
            return Err(json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "transcript was rebuilt during the read; read again",
            ));
        }
        let targets = object_targets(&step);
        let places: Vec<Option<String>> = step["objects"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|object| object["object_cursor"].as_str().map(str::to_owned))
            .collect();
        let mut truncated = step["objects_truncated"] == true;
        let found = first.get_or_insert(step);
        // What a step has past the memory budget is left out, down to the last
        // object that fits, so the window reaches as far back as it can.
        let mut full = false;
        let mut taken = 0;
        let mut take = targets.len();
        while found["found"] == true && taken < targets.len() {
            take = take.min(targets.len() - taken);
            match load_page_objects_within_budget(state, &targets[taken..taken + take], &objects).await {
                Ok(more) => {
                    objects.extend(more);
                    taken += take;
                }
                Err(ObjectReadError::SizeExceeded(_)) if take > 1 || !objects.is_empty() => {
                    (full, truncated) = (true, true);
                    if take == 1 {
                        break;
                    }
                    take /= 2;
                }
                Err(e) => return Err(object_unreadable(e)),
            }
        }
        // Everything newer than the last object loaded is loaded.
        let next = if taken == 0 {
            object_cursor.clone()
        } else {
            places[taken - 1].clone()
        }
        .filter(|_| truncated);
        let edge = next.as_deref().and_then(object_cursor_key);
        let generation = found["current_generation_id"].as_str().map(str::to_owned);
        let abandoned = i64_field(found, "abandoned_events").unwrap_or(0).max(0);
        let page = project_render_events_page(
            session_id,
            generation.as_deref().and_then(|id| Uuid::parse_str(id).ok()).unwrap_or(Uuid::nil()),
            &objects,
            branch_mode,
            PageCut {
                anchor: "tail",
                limit: window.rows,
                older_unloaded: edge.is_some(),
                context: true,
                from: window.from.as_ref(),
                at_most: window.at_most,
                reach: window.reach.as_deref(),
                incomplete_to: edge.as_ref(),
                probe: !full,
                ..Default::default()
            },
            found["generation"]["event_count"].as_u64().unwrap_or(0) as usize,
            abandoned as usize,
            found["generation"].get("first_order_key"),
        );
        if page.wants_older && !full {
            object_cursor = next;
            continue;
        }
        return Ok(LoadedRenderPage {
            abandoned_events: page.abandoned_events as i64,
            page,
            generation_id: generation,
            input_anchors: found["input_anchors"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![Value::Null; input_anchor_requests.len()]),
        });
    }
}

/// The order key at the front of a manifest's `object_cursor`.
fn object_cursor_key(cursor: &str) -> Option<OrderKey> {
    let (us, machine, provider, source, epoch, position, subordinal, _): (
        i64,
        String,
        String,
        String,
        String,
        i64,
        i64,
        String,
    ) = serde_json::from_str(cursor).ok()?;
    Some((us, machine, provider, source, epoch, position, subordinal))
}

/// Objects read across a cursor first, before a full manifest page: about 500
/// rows, more than the two turns a page is drawn from on nearly every session.
const CONTEXT_OBJECTS: usize = 64;

fn object_targets(manifest: &Value) -> Vec<(String, String)> {
    manifest["objects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|desc| {
            let obj_path = str_field(desc, "object_path")?;
            let obj_hash = str_field(desc, "object_hash")?;
            Some((obj_path.to_string(), obj_hash.to_string()))
        })
        .collect()
}

async fn load_page_objects(
    state: &AppState,
    targets: &[(String, String)],
    held: &[Arc<DecodedRenderObject>],
) -> Result<Vec<Arc<DecodedRenderObject>>, Response> {
    load_page_objects_within_budget(state, targets, held)
        .await
        .map_err(object_unreadable)
}

fn object_unreadable(e: ObjectReadError) -> Response {
    json_err(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("immutable render object unreadable: {e}"),
    )
}

/// One budget covers everything a request holds, `held` included.
async fn load_page_objects_within_budget(
    state: &AppState,
    targets: &[(String, String)],
    held: &[Arc<DecodedRenderObject>],
) -> Result<Vec<Arc<DecodedRenderObject>>, ObjectReadError> {
    const MAX_AGGREGATE_RENDER_EVENTS: usize = 250_000;
    let events: usize = held.iter().map(|object| object.spec.records.len()).sum();
    let bytes: usize = held.iter().map(|object| render_object_text_bytes(object)).sum();
    load_cached_render_objects(
        &state.render_object_cache,
        resolve_objects_root(state),
        targets.to_vec(),
        Some(MAX_AGGREGATE_RENDER_EVENTS.saturating_sub(events)),
        Some(MAX_AGGREGATE_RENDER_BYTES.saturating_sub(bytes)),
        "aggregate render payload exceeds request memory budget",
    )
    .await
}

/// The objects on the other side of a page's cursor, nearest first, with the
/// cursor row's own object among them.
async fn across_cursor(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    cursor: &RenderDetailCursor,
    anchor: &str,
    limit: usize,
) -> Result<Value, Response> {
    let edge = |us: i64| json!([us, "", "", "", "", 0, 0]).to_string();
    let (across, after, before) = if anchor == "start" {
        ("tail", None, Some(edge(cursor.order_time_us + 1)))
    } else {
        ("start", Some(edge(cursor.order_time_us)), None)
    };
    state
        .catalog
        .call(
            "storage.session.render_manifest.v2",
            json!({
                "session_id": session_id.to_string(),
                "owner_id": owner_id.to_string(),
                "generation_id": cursor.render_generation.to_string(),
                "anchor": across,
                "after_order_key": after,
                "before_order_key": before,
                "paths_only": true,
                "limit": limit,
            }),
        )
        .await
        .map_err(|err| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd render manifest read failed: {err}"),
            )
        })
}

/// The turns around the cursor are loaded: the prompts across it that
/// `project_render_events_page` reads its context up to, and the result of
/// every call among the page's own `limit` rows, however late it came.
fn holds_context(
    objects: &[Arc<DecodedRenderObject>],
    cursor: &RenderDetailCursor,
    anchor: &str,
    limit: usize,
) -> bool {
    if anchor == "tail" && awaits_result(objects, cursor, limit) {
        return false;
    }
    let older = anchor == "start";
    let mut across: Vec<_> = objects
        .iter()
        .flat_map(|object| &object.spec.records)
        .filter(|rec| {
            if older {
                rec.order_time_us < cursor.order_time_us
            } else {
                rec.order_time_us > cursor.order_time_us
            }
        })
        .collect();
    across.sort_by_key(|rec| rec.order_time_us);
    if older {
        across.reverse();
    }
    let mut worked = !older;
    let mut prompts = 0;
    across.into_iter().any(|rec| {
        worked |= matches!(rec.role.as_str(), "assistant" | "tool");
        prompts += usize::from(opens_turn(rec));
        worked && prompts >= CONTEXT_PROMPTS && opens_turn(rec)
    })
}

/// One of the `limit` rows before the cursor is a call whose result is not
/// among these objects.
fn awaits_result(
    objects: &[Arc<DecodedRenderObject>],
    cursor: &RenderDetailCursor,
    limit: usize,
) -> bool {
    let records = || objects.iter().flat_map(|object| &object.spec.records);
    let answered: HashSet<&str> = records()
        .filter(|rec| rec.role == "tool")
        .filter_map(|rec| rec.tool_call_id.as_deref())
        .collect();
    let mut page: Vec<_> = records()
        .filter(|rec| rec.order_time_us <= cursor.order_time_us)
        .collect();
    page.sort_by_key(|rec| std::cmp::Reverse(rec.order_time_us));
    // The cursor's own row is among them, and is not on the page.
    page.into_iter().take(limit + 1).any(|rec| {
        rec.role == "assistant"
            && rec
                .tool_call_id
                .as_deref()
                .is_some_and(|id| !answered.contains(id))
    })
}

pub(super) async fn read_storage_v2_event_bodies(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
    raw_cursors: &[String],
) -> Result<Value, Response> {
    if raw_cursors.is_empty() {
        return Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "At least one cursor query parameter is required",
        ));
    }
    if raw_cursors.len() > MAX_EVENT_BODY_CURSORS {
        return Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("At most {MAX_EVENT_BODY_CURSORS} cursors may be requested at once"),
        ));
    }

    let mut parsed: Vec<(String, RenderDetailCursor)> = Vec::with_capacity(raw_cursors.len());
    for tok in raw_cursors {
        let cur = decode_render_detail_cursor_token(tok)
            .map_err(|e| json_err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
        if cur.session_id != session_id {
            return Err(json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Cursor belongs to a different session",
            ));
        }
        parsed.push((tok.clone(), cur));
    }

    // Load the objects from each row on, oldest row first: rows asked for
    // together usually stand in one run of objects. A row keeps its time and
    // source place through a rebuild, so the generation it was read in does
    // not matter.
    let mut oldest_first: Vec<&RenderDetailCursor> = parsed.iter().map(|(_, cur)| cur).collect();
    oldest_first.sort_by_key(|cur| cur.order_time_us);
    let mut targets: Vec<(String, String)> = Vec::new();
    let mut decoded_objects: Vec<Arc<DecodedRenderObject>> = Vec::new();
    for cur in oldest_first {
        let is_row = |object: &Arc<DecodedRenderObject>| {
            object.spec.source_epoch == cur.source_epoch
                && object.spec.records.iter().any(|rec| {
                    (rec.source_position, rec.event_subordinal)
                        == (cur.source_position, cur.event_subordinal)
                })
        };
        // Objects ending at or after the row, in order. The first few hold it
        // unless many overlap.
        let key = cur.order_key();
        let from = json!([key.0, key.1, key.2, key.3, key.4, key.5, key.6 - 1]).to_string();
        let mut object_cursor: Option<String> = None;
        while !decoded_objects.iter().any(is_row) {
            let manifest = state
                .catalog
                .call(
                    "storage.session.render_manifest.v2",
                    json!({
                        "session_id": session_id.to_string(),
                        "owner_id": owner_id.to_string(),
                        "generation_id": Value::Null,
                        "anchor": "start",
                        "after_order_key": from,
                        "before_order_key": Value::Null,
                        "object_cursor": object_cursor,
                        "paths_only": true,
                        "limit": CONTEXT_OBJECTS,
                    }),
                )
                .await
                .map_err(|err| {
                    json_err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("catalogd render manifest read failed: {err}"),
                    )
                })?;
            let more: Vec<_> = object_targets(&manifest)
                .into_iter()
                .filter(|target| !targets.contains(target))
                .collect();
            decoded_objects.extend(load_page_objects(state, &more, &decoded_objects).await?);
            targets.extend(more);
            object_cursor = (manifest["objects_truncated"] == true)
                .then(|| manifest["objects"].as_array()?.last()?["object_cursor"].as_str())
                .flatten()
                .map(str::to_owned);
            // Objects are listed by where they start: past the row, none holds it.
            let past = object_cursor
                .as_deref()
                .and_then(object_cursor_key)
                .is_none_or(|starts| starts > key);
            if past {
                break;
            }
        }
    }

    // What Codex recorded while each script ran, so a loaded body keeps the
    // commands its row was drawn with.
    let is_codex = decoded_objects
        .iter()
        .any(|obj| obj.spec.provider.as_str() == "codex");
    let scripts = if is_codex {
        let session = state
            .catalog
            .call(
                "storage.session.read.v2",
                json!({"session_id": session_id.to_string(), "scope": "page"}),
            )
            .await
            .map_err(|err| {
                json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("catalogd session read failed: {err}"),
                )
            })?;
        let facts = session["provider_facts"].as_array();
        codex_script_evidence(
            decoded_objects
                .iter()
                .flat_map(|obj| &obj.spec.records)
                .map(|rec| ScriptRow {
                    role: &rec.role,
                    tool_name: rec.tool_name.as_deref(),
                    tool_call_id: rec.tool_call_id.as_deref(),
                    at_ms: Some(rec.order_time_us / 1_000),
                }),
            facts.map(Vec::as_slice).unwrap_or_default(),
            false,
        )
    } else {
        HashMap::new()
    };

    // Index all decoded records by (source_epoch, source_position, event_subordinal)
    let mut by_key: HashMap<(Uuid, u64, u32), Vec<(String, Value)>> = HashMap::new();
    for obj in &decoded_objects {
        let epoch = obj.spec.source_epoch;
        let provider = obj.spec.provider.as_str();
        for rec in &obj.spec.records {
            let presentation = project_recorded_tool_presentation(
                rec.tool_name.as_deref(),
                rec.tool_input_json.as_ref(),
                Some(provider),
                rec.tool_call_id.as_deref().and_then(|id| scripts.get(id)),
            );
            let entry = json!({
                "id": rec.event_id,
                "content_text": rec.content_text,
                "tool_name": rec.tool_name,
                "tool_input_json": rec.tool_input_json,
                "tool_output_text": rec.tool_output_text,
                "tool_presentation": presentation,
            });
            by_key
                .entry((epoch, rec.source_position, rec.event_subordinal))
                .or_default()
                .push((rec.event_id.clone(), entry));
        }
    }

    let mut found_events = Vec::new();
    let mut missing = Vec::new();
    for (tok, cur) in &parsed {
        let key = (cur.source_epoch, cur.source_position, cur.event_subordinal);
        let matched = by_key.get(&key).and_then(|candidates| {
            if let Some(tag) = cur.event_tag {
                candidates.iter().find(|(eid, _)| render_event_tag(eid) == tag)
            } else {
                candidates.first()
            }
        });
        if let Some((_, ev)) = matched {
            found_events.push(json!({
                "id": ev.get("id").cloned().unwrap_or(Value::Null),
                "cursor": tok,
                "content_text": ev.get("content_text").cloned().unwrap_or(Value::Null),
                "tool_name": ev.get("tool_name").cloned().unwrap_or(Value::Null),
                "tool_input_json": ev.get("tool_input_json").cloned().unwrap_or(Value::Null),
                "tool_output_text": ev.get("tool_output_text").cloned().unwrap_or(Value::Null),
                "tool_presentation": ev.get("tool_presentation").cloned().unwrap_or(Value::Null),
            }));
        } else {
            missing.push(tok.clone());
        }
    }

    Ok(json!({
        "events": found_events,
        "missing": missing,
    }))
}

/// Per-tenant bounded LRU cache of immutable decoded render objects (zero global state).
///
/// It is as big as the text one read may load (`MAX_AGGREGATE_RENDER_BYTES`):
/// an LRU smaller than a read it repeats keeps nothing for the next one. At 1,000
/// objects and 16 MB, a chat inside a 2,700-row turn read all of it from disk
/// for every answer, about 400 ms (measured on dogfood 2026-12-25). A live
/// commit is an object of a few KB, so the count is a backstop, not the limit.
pub const DEFAULT_RENDER_OBJECT_CACHE_MAX_ENTRIES: usize = 16_384;
pub const DEFAULT_RENDER_OBJECT_CACHE_MAX_BYTES: usize = MAX_AGGREGATE_RENDER_BYTES;
const MAX_AGGREGATE_RENDER_BYTES: usize = 64 * 1024 * 1024;

fn estimate_json_bytes(val: &Value) -> usize {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => 16,
        Value::String(s) => 24usize.saturating_add(s.len()),
        Value::Array(arr) => 24usize.saturating_add(arr.iter().map(estimate_json_bytes).sum()),
        Value::Object(map) => 24usize.saturating_add(
            map.iter()
                .map(|(k, v)| 24usize.saturating_add(k.len()).saturating_add(estimate_json_bytes(v)))
                .sum(),
        ),
    }
}

pub fn estimate_decoded_render_object_bytes(obj: &DecodedRenderObject) -> usize {
    let mut bytes = 512usize
        .saturating_add(obj.object_hash.len())
        .saturating_add(obj.payload_hash.len())
        .saturating_add(
            obj.spec
                .records
                .len()
                .saturating_mul(std::mem::size_of::<crate::transcript_render::RenderRecord>()),
        );
    for rec in &obj.spec.records {
        bytes = bytes
            .saturating_add(rec.event_id.len())
            .saturating_add(rec.role.len())
            .saturating_add(rec.content_text.as_deref().map_or(0, str::len))
            .saturating_add(rec.tool_name.as_deref().map_or(0, str::len))
            .saturating_add(rec.tool_output_text.as_deref().map_or(0, str::len))
            .saturating_add(rec.tool_call_id.as_deref().map_or(0, str::len))
            .saturating_add(rec.thread_id.as_deref().map_or(0, str::len))
            .saturating_add(rec.branch_kind.as_deref().map_or(0, str::len))
            .saturating_add(rec.parent_uuid.as_deref().map_or(0, str::len))
            .saturating_add(rec.interaction_kind.as_deref().map_or(0, str::len));
        if let Some(ref v) = rec.tool_input_json {
            bytes = bytes.saturating_add(estimate_json_bytes(v));
        }
        if let Some(ref v) = rec.item {
            bytes = bytes.saturating_add(estimate_json_bytes(v));
        }
    }
    bytes.max(1)
}

struct CachedRenderObjectEntry {
    object: Arc<DecodedRenderObject>,
    estimated_bytes: usize,
    last_access_tick: u64,
}

#[derive(Default)]
struct RenderObjectCacheInner {
    entries: HashMap<String, CachedRenderObjectEntry>,
    /// Hashes by `last_access_tick`, oldest first.
    by_age: BTreeMap<u64, String>,
    total_bytes: usize,
    tick: u64,
}

impl RenderObjectCacheInner {
    fn remove(&mut self, object_hash: &str) {
        if let Some(entry) = self.entries.remove(object_hash) {
            self.by_age.remove(&entry.last_access_tick);
            self.total_bytes -= entry.estimated_bytes;
        }
    }
}

/// Bounded per-tenant LRU cache for immutable decoded render objects keyed by SHA-256 `object_hash`.
///
/// Owned by `TenantContext` via `AppState` so dropping a tenant immediately releases its cache.
pub struct RenderObjectCache {
    pub(super) pages: super::prepared_page::PreparedPages,
    max_entries: usize,
    max_bytes: usize,
    inner: Mutex<RenderObjectCacheInner>,
}

impl Default for RenderObjectCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_RENDER_OBJECT_CACHE_MAX_ENTRIES,
            DEFAULT_RENDER_OBJECT_CACHE_MAX_BYTES,
        )
    }
}

impl RenderObjectCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            inner: Mutex::new(RenderObjectCacheInner::default()),
            pages: Default::default(),
        }
    }

    pub fn get(&self, object_hash: &str) -> Option<Arc<DecodedRenderObject>> {
        let inner = &mut *self.inner.lock();
        let entry = inner.entries.get_mut(object_hash)?;
        inner.tick += 1;
        if let Some(hash) = inner.by_age.remove(&entry.last_access_tick) {
            inner.by_age.insert(inner.tick, hash);
        }
        entry.last_access_tick = inner.tick;
        Some(Arc::clone(&entry.object))
    }

    pub fn insert(&self, object_hash: String, object: Arc<DecodedRenderObject>) {
        if self.max_entries == 0 || self.max_bytes == 0 {
            return;
        }
        let estimated_bytes = estimate_decoded_render_object_bytes(&object);
        if estimated_bytes > self.max_bytes {
            return;
        }
        let inner = &mut *self.inner.lock();
        inner.remove(&object_hash);
        while inner.entries.len() >= self.max_entries
            || inner.total_bytes.saturating_add(estimated_bytes) > self.max_bytes
        {
            let Some(oldest) = inner.by_age.first_key_value().map(|(_, hash)| hash.clone()) else {
                break;
            };
            inner.remove(&oldest);
        }
        inner.tick += 1;
        inner.total_bytes += estimated_bytes;
        inner.by_age.insert(inner.tick, object_hash.clone());
        inner.entries.insert(
            object_hash,
            CachedRenderObjectEntry {
                object,
                estimated_bytes,
                last_access_tick: inner.tick,
            },
        );
    }

    pub fn get_or_load(
        &self,
        objects_root: &std::path::Path,
        object_path: &str,
        object_hash: &str,
    ) -> Result<Arc<DecodedRenderObject>, ObjectReadError> {
        if let Some(hit) = self.get(object_hash) {
            return Ok(hit);
        }
        let decoded = Arc::new(read_render_object(objects_root, object_path, object_hash)?);
        self.insert(object_hash.to_string(), Arc::clone(&decoded));
        Ok(decoded)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.inner.lock().total_bytes
    }
}

fn render_object_text_bytes(decoded: &DecodedRenderObject) -> usize {
    let mut bytes = 0usize;
    for rec in &decoded.spec.records {
        bytes = bytes.saturating_add(
            rec.content_text.as_deref().map_or(0, str::len)
                + rec.tool_output_text.as_deref().map_or(0, str::len),
        );
    }
    bytes
}

pub(crate) async fn load_cached_render_objects(
    cache: &Arc<RenderObjectCache>,
    objects_root: PathBuf,
    targets: Vec<(String, String)>,
    max_aggregate_events: Option<usize>,
    max_aggregate_bytes: Option<usize>,
    budget_error_msg: &'static str,
) -> Result<Vec<Arc<DecodedRenderObject>>, ObjectReadError> {
    let mut fast_hits = Vec::with_capacity(targets.len());
    let mut all_hit = true;
    for (_, obj_hash) in &targets {
        if let Some(hit) = cache.get(obj_hash) {
            fast_hits.push(hit);
        } else {
            all_hit = false;
            break;
        }
    }
    if all_hit {
        let mut total_events = 0usize;
        let mut total_bytes = 0usize;
        for decoded in &fast_hits {
            total_events = total_events.saturating_add(decoded.spec.records.len());
            total_bytes = total_bytes.saturating_add(render_object_text_bytes(decoded));
            if max_aggregate_events.is_some_and(|cap| total_events > cap)
                || max_aggregate_bytes.is_some_and(|cap| total_bytes > cap)
            {
                return Err(ObjectReadError::SizeExceeded(budget_error_msg.to_string()));
            }
        }
        return Ok(fast_hits);
    }

    let cache_clone = Arc::clone(cache);
    tokio::task::spawn_blocking(
        move || -> Result<Vec<Arc<DecodedRenderObject>>, ObjectReadError> {
            let mut out = Vec::with_capacity(targets.len());
            let mut total_events = 0usize;
            let mut total_bytes = 0usize;
            for (obj_path, obj_hash) in targets {
                let decoded = cache_clone.get_or_load(&objects_root, &obj_path, &obj_hash)?;
                total_events = total_events.saturating_add(decoded.spec.records.len());
                total_bytes = total_bytes.saturating_add(render_object_text_bytes(&decoded));
                if max_aggregate_events.is_some_and(|cap| total_events > cap)
                    || max_aggregate_bytes.is_some_and(|cap| total_bytes > cap)
                {
                    return Err(ObjectReadError::SizeExceeded(budget_error_msg.to_string()));
                }
                out.push(decoded);
            }
            Ok(out)
        },
    )
    .await
    .map_err(|e| ObjectReadError::CorruptPayload(format!("render worker panicked: {e}")))?
}

#[cfg(test)]
mod context_tests {
    use super::*;
    use crate::transcript_render::{RenderObjectSpec, RenderRecord};

    fn object(records: &[(i64, &str, Option<&str>)]) -> Arc<DecodedRenderObject> {
        let records = records
            .iter()
            .map(|(at, role, call)| {
                serde_json::from_value::<RenderRecord>(json!({
                    "event_id": format!("e{at}"), "order_time_us": at, "source_position": at,
                    "event_subordinal": 0, "role": role, "content_text": "text", "tool_call_id": call,
                }))
                .unwrap()
            })
            .collect();
        Arc::new(DecodedRenderObject {
            spec: RenderObjectSpec {
                format_version: 2,
                session_id: Uuid::nil(),
                render_generation: Uuid::nil(),
                parser_revision: String::new(),
                ordering_revision: String::new(),
                machine_id: String::new(),
                provider: "claude".to_string(),
                opaque_source_id: String::new(),
                source_epoch: Uuid::nil(),
                source_envelope_id: String::new(),
                records,
            },
            object_hash: String::new(),
            payload_hash: String::new(),
        })
    }

    /// Two prompts after the page say its turn is loaded, but not that a call
    /// in it has its result yet: served without it, a finished call reads as
    /// running.
    #[test]
    fn a_page_waits_for_the_late_result_of_its_own_call() {
        let cursor = RenderDetailCursor {
            session_id: Uuid::nil(),
            render_generation: Uuid::nil(),
            order_time_us: 30,
            machine_id: String::new(),
            provider: "claude".to_string(),
            opaque_source_id: String::new(),
            source_epoch: Uuid::nil(),
            source_position: 30,
            event_subordinal: 0,
            event_tag: None,
        };
        let mut objects = vec![object(&[
            (10, "user", None),
            (20, "assistant", Some("call")),
            (25, "assistant", None),
            (30, "assistant", None),
            (40, "user", None),
            (50, "user", None),
        ])];
        assert!(!holds_context(&objects, &cursor, "tail", 2));
        assert!(holds_context(&objects, &cursor, "tail", 1), "the call is not on this page");
        objects.push(object(&[(900, "tool", Some("call"))]));
        assert!(holds_context(&objects, &cursor, "tail", 2));
    }
}
