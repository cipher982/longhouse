//! Semantic inclusion, row dedup/branching, pagination (`agents_storage_v2.py`),
//! workspace event projection (`storage_v2_workspace.py`), lite transcript mode
//! (`transcript_lite.py`), export formatting, and provider fact HUD projections.

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::turn_index::{
    format_timestamp_us, infers_branches_from_parent_links, primary_source, served_row_id,
    superseded_user_event_ids, OrderKey,
};

use super::content::{redact_secrets, split_engine_suffixes, strip_noise};
use super::cursor::{render_detail_cursor_token, render_event_tag, RenderDetailCursor};
use super::executed::{codex_script_evidence, ScriptRow};
use super::tools::{
    is_description_intent_tool, is_final_answer_tool, project_recorded_tool_presentation,
    resolve_call_text, CallText,
};
use super::{sha256_hex_bytes, DecodedRenderObject, RenderObjectSpec, RenderRecord, DETAIL_LITE};

// Lite output is exactly what the collapsed row shows (wrapper header, first 2
// and last 8 lines, 4,096 characters). Measured 2026-10-06 over nine real
// workspaces: lite is 2.5x smaller raw and 1.9x gzipped, not the 5x first
// hoped, because collapsed rows show up to 10 output lines and edits need
// whole inputs. It is deliberately not a client display setting: trimming on
// the client would still ship the long version.
const PREVIEW_HEAD_LINES: usize = 2;
const PREVIEW_TAIL_LINES: usize = 8;
const PREVIEW_MAX_CHARS: usize = 4_096;
const INPUT_STRING_MAX_CHARS: usize = 300;
const INPUT_LIST_MAX_ITEMS: usize = 50;

// ---------------------------------------------------------------------------
// Semantic inclusion, row dedup/branching, pagination (`agents_storage_v2.py`)
// ---------------------------------------------------------------------------

pub fn semantic_event_included(
    role: &str,
    interaction_kind: Option<&str>,
    include_reasoning: bool,
) -> bool {
    match interaction_kind {
        Some("provider_notification" | "compaction_boundary") => return false,
        Some("provider_reasoning") => return include_reasoning,
        Some("provider_system") if matches!(role, "user" | "system") => return false,
        Some("local_control" | "local_control_output" | "conversation_boundary") => return false,
        _ => {}
    }
    true
}

pub fn is_tool_start(item: Option<&Value>) -> bool {
    item.and_then(|v| v.get("kind")).and_then(Value::as_str) == Some("tool_start")
}

fn running_tool_start_call_ids(events: &[Value]) -> HashSet<String> {
    let mut active = HashSet::new();
    for ev in events {
        let role = ev.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                active.remove(tcid);
            }
        } else if is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                active.insert(tcid.to_string());
            }
        } else if role == "user" || (role == "assistant" && ev.get("tool_name").is_none()) {
            active.clear();
        }
    }
    active
}

pub fn served_event_id(event: &Value) -> String {
    event
        .get("served_id")
        .or_else(|| event.get("event_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn render_record_order_key(spec: &RenderObjectSpec, rec: &RenderRecord) -> OrderKey {
    (
        rec.order_time_us,
        spec.machine_id.clone(),
        spec.provider.clone(),
        spec.opaque_source_id.clone(),
        spec.source_epoch.to_string(),
        rec.source_position as i64,
        rec.event_subordinal as i64,
    )
}

/// Which rows a page read asks for, and what was loaded to answer it.
#[derive(Debug, Clone, Copy, Default)]
pub struct PageCut<'a> {
    pub anchor: &'a str,
    pub cursor: Option<&'a RenderDetailCursor>,
    pub limit: usize,
    /// Rows older than the loaded objects exist (or may exist).
    pub older_unloaded: bool,
    /// Rows newer than the loaded objects exist (or may exist).
    pub newer_unloaded: bool,
    /// Keep the turns around the page, for `project_page_items`.
    pub context: bool,
    /// A window: the rows from this place to the newest, and `limit` before it.
    pub from: Option<&'a OrderKey>,
    /// With `from`: open later if more rows than this stand after it.
    pub at_most: Option<usize>,
    /// A window that opens far enough back to hold this row, if it exists.
    pub reach: Option<&'a str>,
    /// Objects not loaded may hold rows up to this place, so rows at or before
    /// it are not served from here.
    pub incomplete_to: Option<&'a OrderKey>,
    /// Answer with no rows when more objects must be loaded first.
    pub probe: bool,
}

/// Rows kept before the row a window was asked to reach.
const REACH_LEAD: usize = 20;

/// One page of transcript rows and the rows around it.
///
/// What a row shows (a finished tool call, a turn's end, its usage, a notice)
/// comes from other rows near it, so `project_page_items` reads `loaded` and
/// only then cuts the page out. A row is the same on every page that holds it:
/// `every_way_of_paging_reads_the_same_transcript`.
#[derive(Debug, Clone, Default)]
pub struct RenderPageResult {
    pub session_id: String,
    pub generation_id: String,
    pub branch_mode: String,
    /// The page's rows and the turns around them, oldest first.
    pub loaded: Vec<Value>,
    /// The page's own rows within `loaded`.
    pub window: std::ops::Range<usize>,
    /// No row exists before (after) `loaded`.
    pub reaches_oldest: bool,
    pub reaches_newest: bool,
    /// The page continues after a cursor row, so it opens with whatever
    /// stands between that row and its own first row.
    pub reads_forward: bool,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total: usize,
    pub abandoned_events: usize,
    /// More objects must be loaded: the rows asked for, or the turns before
    /// them, are not all here.
    pub wants_older: bool,
}

impl RenderPageResult {
    /// A page that is the whole session.
    pub fn whole(events: Vec<Value>) -> Self {
        RenderPageResult {
            total: events.len(),
            window: 0..events.len(),
            loaded: events,
            reaches_oldest: true,
            reaches_newest: true,
            ..Default::default()
        }
    }

    /// The page's own rows.
    pub fn events(&self) -> &[Value] {
        &self.loaded[self.window.clone()]
    }

    pub fn into_events(mut self) -> Vec<Value> {
        self.loaded.truncate(self.window.end);
        self.loaded.split_off(self.window.start)
    }
}

/// Turns kept on each side of a page: a turn's end, usage and notices are read
/// from the turn's own rows, the turn before it and the row after it.
pub const CONTEXT_PROMPTS: usize = 2;

/// A row someone sent, which starts a turn; not a notice written as one.
pub fn opens_turn(rec: &RenderRecord) -> bool {
    rec.role == "user"
        && !matches!(
            rec.interaction_kind.as_deref(),
            Some("provider_notification" | "provider_system" | "compaction_boundary")
        )
}

/// Pure pagination + branch filtering + deduplication over decoded render objects.
pub fn project_render_events_page<T: std::borrow::Borrow<DecodedRenderObject>>(
    session_id: Uuid,
    generation_id: Uuid,
    decoded_objects: &[T],
    branch_mode: &str,
    cut: PageCut<'_>,
    catalog_total: usize,
    catalog_abandoned: usize,
    first_order_key: Option<&Value>,
) -> RenderPageResult {
    let PageCut {
        anchor,
        cursor,
        limit,
        older_unloaded,
        newer_unloaded,
        context,
        from,
        at_most,
        reach: reach_row,
        incomplete_to,
        probe,
    } = cut;
    let primary = first_order_key.and_then(primary_source);
    let cursor_key = cursor.map(RenderDetailCursor::order_key);
    let mut claude_gen = false;
    let mut claude_branch_records: Vec<(OrderKey, String, Option<String>, Option<String>)> =
        Vec::new();
    let mut claude_semantic_ids: HashSet<String> = HashSet::new();
    let mut primary_seen: HashSet<(String, i64)> = HashSet::new();
    // Keep the ordering pass lightweight. Only rows on the requested page
    // need an encoded cursor, a cloned tool body and a JSON wire object.
    struct Candidate<'a> {
        key: OrderKey,
        spec: &'a RenderObjectSpec,
        rec: &'a RenderRecord,
        served_id: String,
        abandoned: bool,
    }
    let mut ordered = Vec::new();

    for decoded in decoded_objects {
        let spec = &decoded.borrow().spec;
        claude_gen = claude_gen || infers_branches_from_parent_links(Some(&spec.provider));
        for rec in &spec.records {
            let key = render_record_order_key(spec, rec);
            let served_id = served_row_id(
                &rec.event_id,
                &spec.machine_id,
                &spec.opaque_source_id,
                primary.as_ref(),
            );
            if served_id == rec.event_id {
                primary_seen.insert((rec.event_id.clone(), rec.order_time_us));
            }
            if claude_gen && rec.role == "user" {
                claude_branch_records.push((
                    key.clone(),
                    rec.event_id.clone(),
                    rec.parent_uuid.clone(),
                    rec.branch_kind.clone(),
                ));
            }
            let ik = rec.interaction_kind.as_deref();
            let is_surface_sys =
                matches!(ik, Some("provider_notification" | "compaction_boundary"));
            if !is_surface_sys && !semantic_event_included(&rec.role, ik, true) {
                continue;
            }
            if claude_gen {
                claude_semantic_ids.insert(rec.event_id.clone());
            }
            if branch_mode == "head" && rec.branch_kind.as_deref() == Some("abandoned") {
                continue;
            }
            ordered.push(Candidate {
                key,
                spec,
                rec,
                served_id,
                abandoned: false,
            });
        }
    }
    if let Some(edge) = incomplete_to {
        ordered.retain(|row| &row.key > edge);
    }
    ordered.sort_by(|a, b| a.key.cmp(&b.key));

    // Infer abandoned sibling branches for Claude
    let mut abandoned_events = catalog_abandoned;
    if claude_gen {
        let superseded = superseded_user_event_ids(
            claude_branch_records
                .iter()
                .map(|(k, eid, parent, _)| (k, eid.as_str(), parent.as_deref())),
        );
        let explicit: HashSet<&str> = claude_branch_records
            .iter()
            .filter(|(_, _, _, bk)| bk.as_deref() == Some("abandoned"))
            .map(|(_, eid, _, _)| eid.as_str())
            .collect();
        let newly_abandoned = superseded
            .iter()
            .filter(|eid| claude_semantic_ids.contains(*eid) && !explicit.contains(eid.as_str()))
            .count();
        abandoned_events += newly_abandoned;
        for row in &mut ordered {
            row.abandoned = superseded.contains(&row.rec.event_id);
        }
        if branch_mode == "head" {
            ordered.retain(|row| !row.abandoned);
        }
    }
    ordered.retain(|row| {
        row.served_id == row.rec.event_id
            || !primary_seen.contains(&(row.rec.event_id.clone(), row.key.0))
    });

    // Only the complete call replaces its start. A result does not: OMP over a
    // Cursor model writes the call when the whole reply ends, so a background
    // job that finished first would otherwise leave its output with no call.
    let completed: HashSet<_> = ordered
        .iter()
        .filter(|row| row.rec.role == "assistant" && !is_tool_start(row.rec.item.as_ref()))
        .filter_map(|row| row.rec.tool_call_id.as_deref())
        .collect();
    let superseded: HashSet<_> = ordered
        .iter()
        .filter(|row| {
            is_tool_start(row.rec.item.as_ref())
                && row
                    .rec
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| completed.contains(id))
        })
        .map(|row| row.rec.event_id.as_str())
        .collect();
    ordered.retain(|row| !superseded.contains(row.rec.event_id.as_str()));

    // Count duplicates before slicing, including siblings outside this page.
    let mut seen_ids: HashMap<String, usize> = HashMap::new();
    for row in &mut ordered {
        let count = seen_ids.entry(row.served_id.clone()).or_insert(0);
        if *count > 0 {
            row.served_id = format!("{}~{count}", row.served_id);
        }
        *count += 1;
    }

    // The rows on the asked side of the cursor, then the page within them.
    let forward = anchor == "start";
    let mut wants_older = false;
    let (side_start, side_end) = match (forward, &cursor_key) {
        (true, Some(ck)) => (ordered.partition_point(|row| &row.key <= ck), ordered.len()),
        (false, Some(ck)) => (0, ordered.partition_point(|row| &row.key < ck)),
        (_, None) => (0, ordered.len()),
    };
    let (start, end) = if forward {
        (side_start, side_end.min(side_start.saturating_add(limit)))
    } else {
        let mut first = match from {
            Some(from) => ordered.partition_point(|row| &row.key < from),
            None => side_end,
        };
        wants_older |= first < limit;
        first = first.saturating_sub(limit);
        if let Some(most) = at_most {
            first = first.max(side_end.saturating_sub(most));
        }
        if let Some(id) = reach_row {
            match ordered.iter().position(|row| row.served_id == id || row.rec.event_id == id) {
                Some(at) => first = first.min(at.saturating_sub(REACH_LEAD)),
                None => wants_older = true,
            }
        }
        (first, side_end)
    };
    let has_more = if forward {
        end < ordered.len() || newer_unloaded
    } else {
        start > 0 || older_unloaded
    };
    let is_prompt = |row: &Candidate<'_>| opens_turn(row.rec);
    let (context_start, context_end) = if context {
        let mut from = start.min(ordered.len());
        let mut prompts = usize::from(ordered.get(from).is_some_and(is_prompt));
        // Back to a prompt the agent worked on: a stop notice reads how the
        // last turn that did anything ended, past prompts with no reply.
        let mut worked = false;
        loop {
            if from == 0 {
                wants_older = true;
                break;
            }
            from -= 1;
            worked |= matches!(ordered[from].rec.role.as_str(), "assistant" | "tool");
            if is_prompt(&ordered[from]) {
                prompts += 1;
                if worked && prompts >= CONTEXT_PROMPTS {
                    break;
                }
            }
        }
        let mut to = end;
        let mut prompts = 0;
        while to < ordered.len() && prompts < CONTEXT_PROMPTS {
            prompts += usize::from(is_prompt(&ordered[to]));
            to += 1;
        }
        // A call and its results reach each other however far apart they are.
        let mut reach: HashMap<&str, (usize, usize)> = HashMap::new();
        for (at, row) in ordered.iter().enumerate() {
            if let Some(id) = row.rec.tool_call_id.as_deref().filter(|id| !id.is_empty()) {
                reach.entry(id).or_insert((at, at)).1 = at;
            }
        }
        let reach_of = |row: &Candidate<'_>| {
            let id = row.rec.tool_call_id.as_deref()?;
            reach.get(id).copied()
        };
        for (_, last) in ordered[start..end].iter().filter_map(reach_of) {
            to = to.max(last + 1);
        }
        // An error stands after the last result of the call it broke, so a
        // result just before the page needs its call too.
        let mut at = end;
        while at > from {
            at -= 1;
            if let Some((first, _)) = reach_of(&ordered[at]) {
                from = from.min(first);
            }
        }
        (from, to)
    } else {
        (start, end)
    };
    let wants_older = wants_older && older_unloaded;
    if probe && wants_older {
        return RenderPageResult { wants_older, ..Default::default() };
    }
    let reaches_oldest = context_start == 0 && !older_unloaded;
    let reaches_newest = context_end == ordered.len() && !newer_unloaded;
    let loaded: Vec<Value> = ordered
        .into_iter()
        .skip(context_start)
        .take(context_end - context_start)
        .map(|Candidate { spec, rec, served_id, abandoned, .. }| {
            let ik = rec.interaction_kind.as_deref();
            let cur_obj = RenderDetailCursor {
                session_id,
                render_generation: generation_id,
                order_time_us: rec.order_time_us,
                machine_id: spec.machine_id.clone(),
                provider: spec.provider.clone(),
                opaque_source_id: spec.opaque_source_id.clone(),
                source_epoch: spec.source_epoch,
                source_position: rec.source_position,
                event_subordinal: rec.event_subordinal,
                event_tag: Some(render_event_tag(&rec.event_id)),
            };
            let cursor_tok = render_detail_cursor_token(&cur_obj).unwrap_or_default();
            let role = if ik == Some("provider_notification") {
                "system"
            } else {
                rec.role.as_str()
            };
            json!({
                "event_id": rec.event_id,
                "served_id": served_id,
                "cursor": cursor_tok,
                "timestamp": format_timestamp_us(rec.order_time_us),
                "role": role,
                "content_text": rec.content_text,
                "interaction_kind": rec.interaction_kind,
                "item": rec.item,
                "tool_name": rec.tool_name,
                "tool_input_json": rec.tool_input_json,
                "tool_output_text": rec.tool_output_text,
                "tool_call_id": rec.tool_call_id,
                "thread_id": rec.thread_id,
                "branch_kind": if abandoned { Some("abandoned") } else { rec.branch_kind.as_deref() },
                "raw_locator": {
                    "source_envelope_id": spec.source_envelope_id,
                    "raw_record_ordinal": rec.raw_record_ordinal,
                    "source_position": rec.source_position,
                    "event_subordinal": rec.event_subordinal,
                },
            })
        }).collect();

    let window = start - context_start..end - context_start;
    let slice = &loaded[window.clone()];
    let next_cursor = if has_more {
        if anchor == "start" {
            slice
                .last()
                .and_then(|e| e.get("cursor"))
                .and_then(Value::as_str)
                .map(String::from)
        } else {
            slice
                .first()
                .and_then(|e| e.get("cursor"))
                .and_then(Value::as_str)
                .map(String::from)
        }
    } else {
        None
    };

    let total = if branch_mode == "head" {
        catalog_total.saturating_sub(abandoned_events)
    } else {
        catalog_total
    };

    RenderPageResult {
        session_id: session_id.to_string(),
        generation_id: generation_id.to_string(),
        branch_mode: branch_mode.to_string(),
        loaded,
        window,
        reaches_oldest,
        reaches_newest,
        reads_forward: forward,
        next_cursor,
        has_more,
        total,
        abandoned_events,
        wants_older,
    }
}

// ---------------------------------------------------------------------------
// Workspace event projection (`storage_v2_workspace.py`)
// ---------------------------------------------------------------------------

fn parse_iso_utc(val: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = val?.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn index_facts_by_pos(facts: &[Value]) -> HashMap<i64, HashMap<String, Value>> {
    let mut best: HashMap<(i64, String), (Option<DateTime<Utc>>, i64, Value)> = HashMap::new();
    for fact in facts {
        let Some(pos) = fact.get("source_position").and_then(Value::as_i64) else {
            continue;
        };
        let Some(kind) = fact.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_payload) = fact.get("payload") else {
            continue;
        };
        let parsed_payload = if raw_payload.is_object() {
            Some(raw_payload.clone())
        } else if let Some(s) = raw_payload.as_str() {
            serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_object)
        } else {
            None
        };
        if let Some(payload) = parsed_payload {
            let at = parse_iso_utc(fact.get("at"));
            let seq = fact
                .get("commit_seq")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })
                .unwrap_or(0);
            let key = (pos, kind.to_string());
            let replace = best
                .get(&key)
                .is_none_or(|(prev_at, prev_seq, _)| (at, seq) >= (*prev_at, *prev_seq));
            if replace {
                best.insert(key, (at, seq, payload));
            }
        }
    }
    let mut out: HashMap<i64, HashMap<String, Value>> = HashMap::new();
    for ((pos, kind), (_, _, payload)) in best {
        out.entry(pos).or_default().insert(kind, payload);
    }
    out
}

fn api_error_is_terminal(payload: &Map<String, Value>) -> bool {
    if let Some(t) = payload.get("terminal").and_then(Value::as_bool) {
        return t;
    }
    if payload.get("stop_reason").and_then(Value::as_str) == Some("error") {
        return true;
    }
    payload.get("retry_attempt").is_none()
}

fn sleep_covering(
    at: DateTime<Utc>,
    sleeps: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let err_after_wake = ChronoDuration::seconds(crate::heads::SLEEP_ERROR_AFTER_WAKE_SECS);
    sleeps
        .iter()
        .copied()
        .find(|(slept_at, woke_at)| *slept_at <= at && at <= *woke_at + err_after_wake)
}

fn served_api_error(
    payload: &Map<String, Value>,
    provider: Option<&str>,
    machine: Option<&str>,
    slept: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Map<String, Value> {
    let mut served = payload.clone();
    let terminal = api_error_is_terminal(&served);
    if terminal && !served.contains_key("terminal") {
        served.insert("terminal".into(), json!(true));
    }
    if terminal {
        let words: String = ["error", "details", "error_type", "code"]
            .iter()
            .filter_map(|k| served.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let status_code = served
            .get("status_code")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64);
        let code = served
            .get("code")
            .or_else(|| served.get("error_type"))
            .and_then(Value::as_str);
        let explicit_class = served.get("failure_class").and_then(Value::as_str);
        let desc = crate::provider_failure::describe_failure(
            Some(&words),
            status_code,
            code,
            explicit_class,
            slept.is_some(),
            provider,
            machine,
        );
        served.insert("failure_class".into(), json!(desc.failure_class));
        served.insert("code".into(), json!(desc.code));
        served.insert("headline".into(), json!(desc.headline));
        served.insert("sentence".into(), json!(desc.sentence));
        if desc.failure_class == "machine_slept" {
            if let Some((slept_at, _)) = slept {
                served.insert("cut_off_at".into(), json!(slept_at.to_rfc3339()));
            }
        }
    }
    served
}

/// Whether an assistant row is the provider CLI's own synthetic error line
/// written in place of a reply (e.g., Claude `isApiErrorMessage`). The model
/// never said it, so it is promoted to a single `provider_notification` row
/// instead of rendering as both an assistant reply and a duplicate error box.
fn is_provider_written_error(
    event: &Value,
    role: &str,
    tool_name: Option<&str>,
    ik: Option<&str>,
    raw_content: Option<&str>,
    api_error: &Map<String, Value>,
) -> bool {
    if role != "assistant"
        || tool_name.is_some()
        || matches!(ik, Some("provider_reasoning" | "compaction_boundary"))
        || !api_error_is_terminal(api_error)
    {
        return false;
    }
    if event
        .get("raw_json")
        .and_then(|r| r.get("isApiErrorMessage"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let text: String = raw_content
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let error: String = api_error
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() || error.is_empty() {
        return false;
    }
    text == error
        || text
            .strip_prefix("API Error:")
            .map(str::trim)
            .is_some_and(|stripped| stripped == error)
}

fn runtime_api_error_id(fact_at: DateTime<Utc>, payload: &Map<String, Value>) -> String {
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("runtime");
    let err_type = payload
        .get("error_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error = payload.get("error").and_then(Value::as_str).unwrap_or("");
    let key = format!("{}|{source}|{err_type}|{error}", fact_at.to_rfc3339());
    let hex = sha256_hex_bytes(key.as_bytes());
    format!("api_error:runtime:{}", &hex[..12])
}

fn fact_payload_obj(fact: &Value) -> Option<Map<String, Value>> {
    let raw = fact.get("payload")?;
    if let Some(obj) = raw.as_object() {
        Some(obj.clone())
    } else if let Some(s) = raw.as_str() {
        serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
    } else {
        None
    }
}

fn task_notification_entries(payload: &Map<String, Value>) -> Vec<Map<String, Value>> {
    let mut entries = vec![payload.clone()];
    if let Some(extra) = payload.get("additional_items").and_then(Value::as_array) {
        let source = payload.get("source").cloned();
        for item in extra {
            if let Some(obj) = item.as_object() {
                let mut entry = obj.clone();
                if let Some(ref src) = source {
                    entry
                        .entry("source".to_string())
                        .or_insert_with(|| src.clone());
                }
                entries.push(entry);
            }
        }
    }
    entries
}

fn is_terminal_task_status(status: &str) -> bool {
    matches!(
        status,
        "completed"
            | "fired"
            | "failed"
            | "timed_out"
            | "cancelled"
            | "canceled"
            | "killed"
            | "stopped"
            | "aborted"
    )
}

fn counted_delegation_kinds(kinds: &BTreeMap<String, i64>) -> Vec<String> {
    let mut parts = Vec::new();
    for (kind, noun) in [
        ("subagent", "agent"),
        ("shell", "command"),
        ("timer", "timer"),
        ("other", "task"),
    ] {
        let count: i64 = match kind {
            "subagent" => {
                kinds.get("subagent").copied().unwrap_or(0)
                    + kinds.get("agent").copied().unwrap_or(0)
            }
            "other" => kinds
                .iter()
                .filter(|(name, _)| {
                    !matches!(name.as_str(), "subagent" | "agent" | "shell" | "timer")
                })
                .map(|(_, &c)| c)
                .sum(),
            _ => kinds.get(kind).copied().unwrap_or(0),
        };
        if count > 0 {
            let suffix = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {noun}{suffix}"));
        }
    }
    parts
}

fn build_pending_background_value(
    sealed: Option<&(BTreeMap<String, i64>, Vec<String>)>,
    provider_agents: Option<i64>,
) -> Option<Value> {
    let (original, details) = match sealed {
        Some((k, d)) => (k.clone(), d.clone()),
        None => (BTreeMap::new(), Vec::new()),
    };
    let mut kinds = original.clone();
    if let Some(agents) = provider_agents {
        kinds.remove("subagent");
        if agents > 0 {
            kinds.insert("subagent".to_string(), agents);
        }
    }
    let count: i64 = kinds.values().copied().sum();
    if count <= 0 {
        return None;
    }
    let summary = counted_delegation_kinds(&kinds).join(" and ");
    let mut obj = Map::new();
    obj.insert("count".to_string(), json!(count));
    obj.insert("kinds".to_string(), json!(kinds));
    obj.insert("summary".to_string(), json!(summary));
    if !details.is_empty() && kinds == original {
        obj.insert("details".to_string(), json!(details));
    }
    Some(Value::Object(obj))
}

pub(super) fn sealed_pending_by_position(
    facts: &[Value],
) -> HashMap<(Option<String>, Option<i64>), (BTreeMap<String, i64>, Vec<String>)> {
    // The provider owns the task handle. Antigravity echoes it without the
    // initiating tool call id. Work within one source epoch, and never guess
    // between two different calls reusing a handle.
    type Notice = (i64, Map<String, Value>, String);
    let mut notices: HashMap<(Option<String>, String), Vec<Notice>> = HashMap::new();
    for fact in facts {
        if fact.get("kind").and_then(Value::as_str) != Some("delegation.task_notification") {
            continue;
        }
        let Some(pos) = fact.get("source_position").and_then(Value::as_i64) else {
            continue;
        };
        let epoch = fact
            .get("source_epoch")
            .and_then(Value::as_str)
            .map(String::from);
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        for notice in task_notification_entries(&payload) {
            let status = notice
                .get("status")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !is_terminal_task_status(&status) {
                continue;
            }
            let tid = notice
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !tid.is_empty() {
                notices
                    .entry((epoch.clone(), tid))
                    .or_default()
                    .push((pos, notice, status));
            }
        }
    }

    let mut timeline: Vec<&Value> = facts
        .iter()
        .filter(|f| {
            matches!(
                f.get("kind").and_then(Value::as_str),
                Some("turn.pending_background" | "delegation.background")
            )
        })
        .collect();
    timeline.sort_by_key(|f| {
        f.get("source_position")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });

    let mut sealed: HashMap<(Option<String>, Option<i64>), (BTreeMap<String, i64>, Vec<String>)> =
        HashMap::new();
    let mut starts: HashMap<(Option<String>, String), Map<String, Value>> = HashMap::new();

    let mut positions: HashMap<(Option<String>, String), Vec<i64>> = HashMap::new();
    for fact in &timeline {
        if fact["kind"] == "delegation.background" {
            if let (Some(payload), Some(at)) =
                (fact_payload_obj(fact), fact["source_position"].as_i64())
            {
                if let Some(id) = payload.get("task_id").and_then(Value::as_str) {
                    let epoch = fact["source_epoch"].as_str().map(String::from);
                    positions
                        .entry((epoch, id.to_owned()))
                        .or_default()
                        .push(at);
                }
            }
        }
    }
    for fact in timeline {
        let epoch = fact
            .get("source_epoch")
            .and_then(Value::as_str)
            .map(String::from);
        let pos = fact.get("source_position").and_then(Value::as_i64);
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        if fact.get("kind").and_then(Value::as_str) == Some("delegation.background") {
            let tid = payload
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            starts.insert((epoch, tid), payload);
            continue;
        }
        if let (Some(tasks), Some(p)) = (payload.get("open").and_then(Value::as_object), pos) {
            let mut counts: BTreeMap<String, i64> = BTreeMap::new();
            let mut details = Vec::new();
            for (tid, kind_val) in tasks {
                let kind_str = kind_val.as_str().unwrap_or("other");
                let start = starts.get(&(epoch.clone(), tid.clone()));
                let call = start
                    .and_then(|s| s.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = start
                    .and_then(|s| s.get("summary"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(tid.as_str());
                let key = (epoch.clone(), tid.clone());
                // The seal may outlive its start in a bounded read. The
                // next reuse of this handle belongs to a different task.
                let uses = positions.get(&key).map(Vec::as_slice).unwrap_or_default();
                let split = uses.partition_point(|at| *at <= p);
                let start_at = uses[..split].last().copied().unwrap_or(i64::MIN);
                let next_at = uses.get(split).copied().unwrap_or(i64::MAX);
                let matching = notices
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .filter(|(at, notice, _)| {
                        let id = notice
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !id.is_empty() && !call.is_empty() {
                            return id == call && *at < next_at && (*at >= start_at || split == 1);
                        }
                        *at >= start_at && *at < next_at
                    });
                let stopped = notices
                    .get(&(epoch.clone(), "*".into()))
                    .into_iter()
                    .flatten()
                    .filter(|(at, _, _)| *at >= p && *at < next_at);
                let terminal = matching.chain(stopped).min_by_key(|(pos, _, _)| *pos);
                if let Some((tpos, _, _)) = terminal {
                    if *tpos < p {
                        continue;
                    }
                }
                *counts.entry(kind_str.to_string()).or_insert(0) += 1;
                if let Some((_, notice, status)) = terminal {
                    let label = notice
                        .get("stream_label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    let mut st_pretty = status.replace('_', " ");
                    if let Some(first) = st_pretty.get_mut(0..1) {
                        first.make_ascii_uppercase();
                    }
                    details.push(format!("{st_pretty} · {label}"));
                } else {
                    details.push(format!("{name} · No outcome recorded"));
                }
            }
            sealed.insert((epoch, pos), (counts, details));
        } else if let Some(kinds_obj) = payload.get("kinds").and_then(Value::as_object) {
            let mut counts: BTreeMap<String, i64> = BTreeMap::new();
            for (k, v) in kinds_obj {
                if let Some(c) = v.as_i64().filter(|&n| n > 0) {
                    counts.insert(k.clone(), c);
                }
            }
            sealed.insert((epoch, pos), (counts, Vec::new()));
        }
    }
    sealed
}

const COMPACTION_COUNT_FIELDS: &[&str] = &[
    "pre_tokens",
    "post_tokens",
    "summary_tokens",
    "tokens_saved",
    "duration_ms",
];

fn served_compaction(
    event: &Value,
    event_id: &str,
    fact: Option<&Value>,
    provider: &str,
) -> Option<Value> {
    if let Some(native) = event.pointer("/item/compaction").and_then(Value::as_object) {
        let key = native.get("key")?.as_str()?;
        let part = native.get("part")?;
        let mut served = Map::new();
        served.insert("key".into(), json!(key));
        served.insert("part".into(), part.clone());
        served.insert(
            "kind".into(),
            native.get("kind").cloned().unwrap_or_else(|| json!("full")),
        );
        served.insert(
            "derived".into(),
            native
                .get("derived")
                .and_then(Value::as_array)
                .map(|a| Value::Array(a.clone()))
                .unwrap_or_else(|| json!([])),
        );
        for field in COMPACTION_COUNT_FIELDS {
            if let Some(n) = native
                .get(*field)
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n >= 0)
            {
                served.insert((*field).into(), json!(n));
            }
        }
        for field in ["trigger", "summary"] {
            if let Some(s) = native.get(field).and_then(Value::as_str) {
                served.insert(field.into(), json!(s));
            }
        }
        if let Some(covers) = native
            .get("covers")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            served.insert("covers".into(), Value::Array(covers.clone()));
        }
        return Some(Value::Object(served));
    }

    if event.get("interaction_kind").and_then(Value::as_str) != Some("compaction_boundary") {
        return None;
    }

    let text = event
        .get("content_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let lower = text.to_ascii_lowercase();
    let mut served = Map::new();
    served.insert("key".into(), json!(format!("legacy:{event_id}")));
    served.insert("kind".into(), json!("full"));
    served.insert("derived".into(), json!([]));
    served.insert("legacy".into(), json!(true));

    let is_legacy_marker = lower.starts_with("conversation compacted")
        || lower.starts_with("context compacted")
        || lower.starts_with("context microcompacted")
        || lower.starts_with("microcompacted");

    if is_legacy_marker {
        served.insert("part".into(), json!("marker"));
        if lower.contains("micro") {
            served.insert("kind".into(), json!("micro"));
        }
        if let (Some(lb), Some(rb)) = (text.find('['), text.rfind(']')) {
            if rb > lb {
                for pair in text[lb + 1..rb].split_whitespace() {
                    if let Some((name, val)) = pair.split_once('=') {
                        if name == "trigger" && !val.is_empty() {
                            served.insert("trigger".into(), json!(val.to_ascii_lowercase()));
                        } else if let Ok(n) = val.parse::<i64>() {
                            let target = match name {
                                "pre_tokens" => Some("pre_tokens"),
                                "tokens_saved" | "tokensSaved" => Some("tokens_saved"),
                                "duration_ms" => Some("duration_ms"),
                                _ => None,
                            };
                            if let Some(f) = target {
                                served.insert(f.into(), json!(n));
                            }
                        }
                    }
                }
            }
        }
    } else if !text.is_empty()
        && (provider != "claude" || text.contains('\n') || text.chars().count() >= 200)
    {
        served.insert("part".into(), json!("whole"));
        served.insert("summary".into(), json!("text"));
    } else if fact.is_some() || provider != "claude" {
        served.insert("part".into(), json!("marker"));
    } else {
        return None;
    }

    if let Some(fobj) = fact.and_then(Value::as_object) {
        for field in COMPACTION_COUNT_FIELDS {
            if let Some(n) = fobj
                .get(*field)
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n >= 0)
            {
                served.insert((*field).into(), json!(n));
            }
        }
        if matches!(provider, "antigravity" | "opencode") {
            if let Some(post) = served.remove("post_tokens") {
                served.insert("summary_tokens".into(), post);
            }
            if served.contains_key("pre_tokens") {
                served.insert("derived".into(), json!(["pre_tokens"]));
            }
        }
        if let Some(t) = fobj
            .get("trigger")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            served.insert("trigger".into(), json!(t.to_ascii_lowercase()));
        }
        if fobj.get("boundary_kind").and_then(Value::as_str) == Some("microcompact") {
            served.insert("kind".into(), json!("micro"));
        }
    }
    Some(Value::Object(served))
}

/// Renders from before the engine wrote `item.compaction` (no capture witness,
/// before 2026-11-15) pair a marker with the summary next to it. New renders
/// carry the provider's own key, so this path only serves old history.
fn assign_legacy_compaction_keys(items: &mut [Value]) {
    let mut prev_marker_key: Option<String> = None;
    for item in items.iter_mut() {
        let Some(ev) = item.get_mut("event").and_then(Value::as_object_mut) else {
            continue;
        };
        let is_provider_sys =
            ev.get("interaction_kind").and_then(Value::as_str) == Some("provider_system");
        let Some(comp) = ev.get_mut("compaction").and_then(Value::as_object_mut) else {
            if !is_provider_sys {
                prev_marker_key = None;
            }
            continue;
        };
        let legacy = comp.get("legacy").and_then(Value::as_bool) == Some(true);
        let part = comp.get("part").and_then(Value::as_str).unwrap_or("");
        let kind = comp.get("kind").and_then(Value::as_str).unwrap_or("");
        if legacy && part == "whole" {
            if let Some(ref pkey) = prev_marker_key {
                comp.insert("key".into(), json!(pkey));
                comp.insert("part".into(), json!("summary"));
            }
            prev_marker_key = None;
        } else if legacy && part == "marker" && kind == "full" {
            prev_marker_key = comp.get("key").and_then(Value::as_str).map(String::from);
        } else {
            prev_marker_key = None;
        }
    }
}

fn format_api_error_text(payload: &Map<String, Value>) -> String {
    if let Some(headline) = payload.get("headline").and_then(Value::as_str) {
        let err = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return format!("{headline}: {err}");
    }
    let attempt = payload
        .get("retry_attempt")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let max_retries = payload
        .get("max_retries")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let err_text = payload
        .get("error")
        .or_else(|| payload.get("details"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Provider API error");
    if let (Some(a), Some(m)) = (attempt, max_retries) {
        format!("API error (retry {a}/{m}): {err_text}")
    } else {
        format!("API error: {err_text}")
    }
}

fn parse_waiting_bg_from_text(text: Option<&str>) -> Option<i64> {
    let s = text?.trim();
    let rest = s.strip_prefix("Waiting for ")?;
    let num_end = rest.find(' ')?;
    let count = rest[..num_end].parse::<i64>().ok()?;
    let tail = rest[num_end + 1..].trim();
    if tail == "background agent to finish" || tail == "background agents to finish" {
        Some(count)
    } else {
        None
    }
}

fn fact_tool_intent(
    pos_facts: &HashMap<String, Value>,
    tool_call_id: Option<&str>,
) -> Option<String> {
    let fact = pos_facts.get("tool.intent")?.as_object()?;
    if let Some(items) = fact.get("items").and_then(Value::as_array) {
        if let Some(tcid) = tool_call_id {
            for item in items {
                if item.get("tool_call_id").and_then(Value::as_str) == Some(tcid) {
                    if let Some(intent) = item
                        .get("intent")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(intent.to_string());
                    }
                }
            }
        } else if items.len() == 1 {
            if let Some(intent) = items[0]
                .get("intent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(intent.to_string());
            }
        }
    }
    if let Some(tcid) = tool_call_id {
        if let Some(ftcid) = fact.get("tool_call_id").and_then(Value::as_str) {
            if !ftcid.is_empty() && ftcid != tcid {
                return None;
            }
        }
    }
    fact.get("intent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub fn project_turn_ends_by_event(
    facts: &[Value],
    events: &[Value],
    page_is_tail: bool,
    provider: Option<&str>,
) -> HashMap<String, Value> {
    // Header-only views have no event to attach a turn end to.
    if events.is_empty() {
        return HashMap::new();
    }
    let sealed = sealed_pending_by_position(facts);
    struct OrderedEv<'a> {
        ts: DateTime<Utc>,
        eid: String,
        role: String,
        ik: Option<&'a str>,
        tool_name: Option<&'a str>,
        has_prose: bool,
        is_real_user_prompt: bool,
        is_interrupt_marker: bool,
    }
    let mut ordered_events: Vec<OrderedEv<'_>> = events
        .iter()
        .filter_map(|ev| {
            let ts = parse_iso_utc(ev.get("timestamp"))?;
            let eid = served_event_id(ev);
            if eid.is_empty() {
                return None;
            }
            let role = ev
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ik = ev.get("interaction_kind").and_then(Value::as_str);
            let tool_name = ev.get("tool_name").and_then(Value::as_str);
            let text = ev
                .get("content_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let has_media = ev
                .get("media_refs")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_prose = role == "assistant"
                && tool_name.is_none()
                && !matches!(ik, Some("provider_reasoning" | "compaction_boundary"))
                && (!text.is_empty() || has_media);
            let is_real_user_prompt = role == "user"
                && !matches!(
                    ik,
                    Some(
                        "local_control"
                            | "local_control_output"
                            | "provider_notification"
                            | "provider_system"
                            | "compaction_boundary"
                    )
                )
                && !text.is_empty()
                && !text.starts_with('/')
                && !text.starts_with("[Request interrupted by user");
            let is_interrupt_marker = role == "user"
                && matches!(
                    text,
                    "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
                );
            Some(OrderedEv {
                ts,
                eid,
                role,
                ik,
                tool_name,
                has_prose,
                is_real_user_prompt,
                is_interrupt_marker,
            })
        })
        .collect();
    ordered_events.sort_by_key(|e| e.ts);

    let api_error_times: Vec<DateTime<Utc>> = facts
        .iter()
        .filter(|f| f.get("kind").and_then(Value::as_str) == Some("step.api_error"))
        .filter_map(|f| parse_iso_utc(f.get("at")))
        .collect();

    let mut relevant: Vec<(DateTime<Utc>, u8, i64, &Value)> = facts
        .iter()
        .filter_map(|f| {
            let kind = f.get("kind").and_then(Value::as_str)?;
            let order = match kind {
                "turn.duration" => 0,
                "turn.end" => 1,
                _ => return None,
            };
            let at = parse_iso_utc(f.get("at"))?;
            let pos = f
                .get("source_position")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some((at, order, pos, f))
        })
        .collect();
    relevant.sort_by_key(|r| (r.0, r.1, r.2));

    let mut out: HashMap<String, Value> = HashMap::new();
    let mut ended_on: HashMap<TurnEndAt<'_>, String> = HashMap::new();
    let ends: Vec<TurnEndAt<'_>> = relevant.iter().map(|r| (r.0, r.2, source_epoch(r.3))).collect();
    for (fact_at, order, fact_pos, fact) in relevant {
        let before = &ordered_events[..ordered_events.partition_point(|e| e.ts <= fact_at)];
        if before.is_empty() || (before.len() == ordered_events.len() && !page_is_tail) {
            continue;
        }
        let mut anchor_id: Option<&str> = None;
        let mut turn_start_user: Option<&OrderedEv<'_>> = None;
        let mut turn_has_reply_or_exempt = false;
        for ev in before.iter().rev() {
            // Claude writes its interrupt marker as a user row at the end of
            // the turn it stopped; it starts no turn.
            if ev.is_interrupt_marker {
                continue;
            }
            if ev.role == "user" {
                turn_start_user = Some(ev);
                break;
            }
            if ev.has_prose
                || ev.ik == Some("compaction_boundary")
                || ev.tool_name.is_some_and(is_final_answer_tool)
            {
                turn_has_reply_or_exempt = true;
            }
            if anchor_id.is_none() && ev.role != "system" && ev.ik != Some("provider_reasoning") {
                anchor_id = Some(ev.eid.as_str());
            }
        }
        let Some(anchor) = anchor_id else {
            continue;
        };
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        let fact_pos_key = (
            fact.get("source_epoch")
                .and_then(Value::as_str)
                .map(String::from),
            fact.get("source_position").and_then(Value::as_i64),
        );
        let mut outcome = match payload
            .get("outcome")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some(o @ ("aborted" | "interrupted" | "error" | "no_reply")) => o.to_string(),
            _ => "completed".to_string(),
        };
        // Deterministic silent-stop detection: a positive turn-end after a real
        // user prompt that produced neither assistant prose/media/final-answer
        // tool, nor compaction, nor pending background work, nor an API error.
        if outcome == "completed"
            && !turn_has_reply_or_exempt
            && turn_start_user.is_some_and(|u| u.is_real_user_prompt)
            && payload
                .get("pending_background_agents")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                == 0
            && !sealed.contains_key(&fact_pos_key)
        {
            let user_ts = turn_start_user.unwrap().ts;
            let has_turn_api_error = api_error_times.iter().any(|err_ts| {
                *err_ts >= user_ts && *err_ts <= fact_at + ChronoDuration::seconds(2)
            });
            if !has_turn_api_error {
                outcome = "no_reply".to_string();
            }
        }
        let existing = out
            .get(anchor)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if order == 0 {
            let Some(duration_ms) = payload.get("duration_ms").and_then(Value::as_i64) else {
                continue;
            };
            let msg_count = payload
                .get("message_count")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("message_count").and_then(Value::as_i64));
            let eff_outcome = match existing.get("outcome").and_then(Value::as_str) {
                Some(o @ ("aborted" | "interrupted" | "error")) => o.to_string(),
                _ => outcome,
            };
            let pending_bg_agents = payload
                .get("pending_background_agents")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .or_else(|| {
                    existing
                        .get("pending_background_agents")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                });
            let mut obj = Map::new();
            obj.insert("duration_ms".into(), json!(duration_ms));
            obj.insert("ended_at".into(), json!(fact_at.to_rfc3339()));
            obj.insert("message_count".into(), json!(msg_count));
            obj.insert("outcome".into(), json!(eff_outcome));
            if let Some(n) = pending_bg_agents {
                obj.insert("pending_background_agents".into(), json!(n));
            }
            for carry in ["stop_hook_continued", "stop_hook_summary", "source"] {
                if let Some(v) = existing.get(carry) {
                    obj.insert(carry.into(), v.clone());
                }
            }
            let sealed_entry = sealed.get(&fact_pos_key);
            if sealed_entry.is_none() && existing.contains_key("pending_background") {
                if let Some(prev_pb) = existing.get("pending_background") {
                    obj.insert("pending_background".into(), prev_pb.clone());
                }
            } else if let Some(pb) = build_pending_background_value(sealed_entry, pending_bg_agents)
            {
                obj.insert("pending_background".into(), pb);
            }
            ended_on.insert((fact_at, fact_pos, source_epoch(fact)), anchor.to_string());
            out.insert(anchor.to_string(), Value::Object(obj));
        } else {
            let duration_ms = payload
                .get("duration_ms")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("duration_ms").and_then(Value::as_i64))
                .unwrap_or(0);
            let msg_count = payload
                .get("message_count")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("message_count").and_then(Value::as_i64));
            let ended_at = existing
                .get("ended_at")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| fact_at.to_rfc3339());
            let mut obj = Map::new();
            obj.insert("duration_ms".into(), json!(duration_ms));
            obj.insert("ended_at".into(), json!(ended_at));
            obj.insert("message_count".into(), json!(msg_count));
            obj.insert("outcome".into(), json!(outcome));
            if let Some(v) = payload.get("stop_hook_continued").and_then(Value::as_bool) {
                obj.insert("stop_hook_continued".into(), json!(v));
            } else if let Some(v) = existing.get("stop_hook_continued") {
                obj.insert("stop_hook_continued".into(), v.clone());
            }
            let existing_pending_agents = existing
                .get("pending_background_agents")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n > 0);
            if let Some(n) = existing_pending_agents {
                obj.insert("pending_background_agents".into(), json!(n));
            }
            if let Some(s) = payload
                .get("stop_hook_summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("stop_hook_summary".into(), json!(s));
            } else if let Some(v) = existing.get("stop_hook_summary") {
                obj.insert("stop_hook_summary".into(), v.clone());
            }
            if let Some(s) = payload
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("source".into(), json!(s));
            } else if let Some(v) = existing.get("source") {
                obj.insert("source".into(), v.clone());
            }
            let sealed_entry = sealed.get(&fact_pos_key);
            if sealed_entry.is_none() && existing.contains_key("pending_background") {
                if let Some(prev_pb) = existing.get("pending_background") {
                    obj.insert("pending_background".into(), prev_pb.clone());
                }
            } else if let Some(pb) =
                build_pending_background_value(sealed_entry, existing_pending_agents)
            {
                obj.insert("pending_background".into(), pb);
            }
            ended_on.insert((fact_at, fact_pos, source_epoch(fact)), anchor.to_string());
            out.insert(anchor.to_string(), Value::Object(obj));
        }
    }
    attach_turn_usage(&mut out, facts, &ends, &ended_on, provider);
    out
}

fn aggregate_turn_usage(facts: &[&Value], provider: Option<&str>) -> Option<Value> {
    let mut calls = 0_i64;
    let mut input_tokens = 0_i64;
    let mut output_tokens = 0_i64;
    let mut cache_read = 0_i64;
    let mut cache_creation = 0_i64;
    let mut thinking_tokens = 0_i64;
    let mut context_tokens: Option<i64> = None;
    let mut context_window: Option<i64> = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut cost_usd: Option<f64> = None;
    for fact in facts {
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        calls += 1;
        input_tokens += payload
            .get("input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        output_tokens += payload
            .get("output_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        cache_read += payload
            .get("cache_read_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        cache_creation += payload
            .get("cache_creation_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        thinking_tokens += payload
            .get("thinking_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // The explicit `context_tokens` key wins. Codex sets it from its own
        // `last_token_usage.total_tokens`, not a sum of input classes, because
        // OpenAI's input classes overlap.
        if let Some(v) = payload.get("context_tokens").and_then(Value::as_i64) {
            context_tokens = Some(v);
        }
        if let Some(v) = payload.get("context_window").and_then(Value::as_i64) {
            context_window = Some(v);
        }
        if let Some(m) = payload.get("model").and_then(Value::as_str) {
            model = Some(m.to_string());
        }
        if let Some(e) = payload.get("effort").and_then(Value::as_str) {
            effort = Some(e.to_string());
        }
        for key in ["cost_usd", "total_cost_usd"] {
            if let Some(c) = payload.get(key).and_then(Value::as_f64) {
                cost_usd = Some(cost_usd.unwrap_or(0.0) + c);
            }
        }
    }
    if calls == 0 {
        return None;
    }
    // OpenAI's input_tokens includes cached input; the other providers report
    // fresh input separately. Normalize before serving so "new in" and
    // "cached" never overlap in the UI.
    let normalized_input = if provider
        .map(|p| p.trim().eq_ignore_ascii_case("codex"))
        .unwrap_or(false)
    {
        input_tokens.saturating_sub(cache_read + cache_creation)
    } else {
        input_tokens
    };
    let mut obj = Map::new();
    obj.insert("input_tokens".into(), json!(normalized_input));
    obj.insert("output_tokens".into(), json!(output_tokens));
    obj.insert("cache_read_input_tokens".into(), json!(cache_read));
    obj.insert("cache_creation_input_tokens".into(), json!(cache_creation));
    obj.insert("thinking_tokens".into(), json!(thinking_tokens));
    obj.insert("calls".into(), json!(calls));
    if let Some(v) = context_tokens {
        obj.insert("context_tokens".into(), json!(v));
    }
    if let Some(v) = context_window {
        obj.insert("context_window".into(), json!(v));
    }
    if let Some(v) = model {
        obj.insert("model".into(), json!(v));
    }
    if let Some(v) = effort {
        obj.insert("effort".into(), json!(v));
    }
    if let Some(v) = cost_usd {
        obj.insert("cost_usd".into(), json!(v));
    }
    Some(Value::Object(obj))
}

/// When a turn end was recorded, and where in which source file.
type TurnEndAt<'a> = (DateTime<Utc>, i64, Option<&'a str>);

fn source_epoch(fact: &Value) -> Option<&str> {
    fact.get("source_epoch").and_then(Value::as_str)
}

/// Usage belongs to the first turn end recorded after it, and is shown on the
/// row that end stands on. An end with no row here (its turn wrote nothing, or
/// stands outside these rows) keeps its usage: it is never the next turn's.
fn attach_turn_usage(
    out: &mut HashMap<String, Value>,
    facts: &[Value],
    ends: &[TurnEndAt<'_>],
    ended_on: &HashMap<TurnEndAt<'_>, String>,
    provider: Option<&str>,
) {
    if out.is_empty() {
        return;
    }
    let mut usages: Vec<(DateTime<Utc>, i64, &Value)> = facts
        .iter()
        .filter_map(|fact| {
            if fact.get("kind").and_then(Value::as_str) != Some("step.usage") {
                return None;
            }
            let at = parse_iso_utc(fact.get("at"))?;
            let pos = fact
                .get("source_position")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some((at, pos, fact))
        })
        .collect();
    usages.sort_by_key(|(at, pos, _)| (*at, *pos));
    let mut buckets: HashMap<String, Vec<&Value>> = HashMap::new();
    for (at, pos, fact) in usages {
        let after = &ends[ends.partition_point(|(end_at, ..)| *end_at < at)..];
        // Positions order records written in the same instant, within one file.
        let epoch = source_epoch(fact);
        let Some(end) = after
            .iter()
            .find(|(_, end_pos, end_epoch)| *end_epoch != epoch || *end_pos >= pos)
            .or_else(|| after.first())
        else {
            continue;
        };
        if let Some(anchor) = ended_on.get(end) {
            buckets.entry(anchor.clone()).or_default().push(fact);
        }
    }
    for (anchor, facts) in buckets {
        let Some(usage) = aggregate_turn_usage(&facts, provider) else {
            continue;
        };
        if let Some(obj) = out.get_mut(&anchor).and_then(Value::as_object_mut) {
            obj.insert("usage".to_string(), usage);
        }
    }
}

/// `input_origin` payloads keyed by the transcript event each Longhouse send
/// became, from the session's input receipt summaries (`durable_event_id`).
/// The first receipt linked to an event wins.
pub fn input_origins_by_event(receipts: &[Value]) -> HashMap<String, Value> {
    let mut origins: HashMap<String, Value> = HashMap::new();
    for receipt in receipts {
        let Some(event_id) = receipt
            .get("durable_event_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if origins.contains_key(event_id) {
            continue;
        }
        let attachments: Vec<Value> = receipt
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let urls: Vec<Value> = attachments
            .iter()
            .filter_map(|a| a.get("url").filter(|u| u.is_string()).cloned())
            .collect();
        origins.insert(
            event_id.to_string(),
            json!({
                "authored_via": "longhouse",
                "origin": receipt.get("origin").and_then(Value::as_str).unwrap_or("user"),
                "session_input_id": Value::Null,
                "client_request_id": receipt.get("client_request_id").cloned().unwrap_or(Value::Null),
                "attachment_count": attachments.len(),
                "attachments": attachments,
                "attachment_urls": urls,
                "command": receipt.get("command").filter(|v| v.is_object()).cloned().unwrap_or(Value::Null),
            }),
        );
    }
    origins
}

/// What the Machine Agent said was open when it last looked, for the rows of a
/// turn still running. The transcript of a provider that writes it only when a
/// reply ends cannot say that a call finished until then.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveRows {
    /// None: the engine does not know them all, so the rows decide.
    pub open_calls: Option<HashSet<String>>,
    /// The provider is retrying a failed request now.
    pub retrying: bool,
    pub observed_at: DateTime<Utc>,
}

impl LiveRows {
    /// The engine reads the provider's events up to a poll behind the
    /// provider's own clock on them, so a call this fresh may not have been
    /// counted yet and keeps what its row says.
    const UNREAD_WINDOW_SECS: i64 = 2;

    fn says_finished(&self, call_id: &str, started_at: DateTime<Utc>) -> bool {
        started_at + ChronoDuration::seconds(Self::UNREAD_WINDOW_SECS) <= self.observed_at
            && self
                .open_calls
                .as_ref()
                .is_some_and(|open| !open.contains(call_id))
    }

    fn says_open(&self, call_id: &str) -> bool {
        self.open_calls
            .as_ref()
            .is_some_and(|open| open.contains(call_id))
    }
}

/// `facts` with every provider error the provider itself got past marked
/// `terminal: false`, and without the turn end that error wrote.
///
/// Pi and OMP write a failed attempt as an assistant message with
/// `stop_reason: "error"`, which reads as the end of the turn, and then retry
/// it. Two things say the attempt was not the end: the agent went on working
/// after it with no input in between, or the engine reports a retry now. The
/// parser reads one line at a time and marks every such attempt
/// `terminal: true`, so that mark is not evidence that the turn ended.
/// Until 2026-12-28 a dropped connection OMP recovered from in two seconds
/// stood as "Provider unreachable" for the rest of a two-hour turn.
fn with_recovered_errors<'a>(
    facts: &'a [Value],
    events: &[Value],
    live: Option<&LiveRows>,
) -> std::borrow::Cow<'a, [Value]> {
    let is_attempt = |fact: &Value| {
        fact.get("kind").and_then(Value::as_str) == Some("step.api_error")
            && fact_payload_obj(fact).is_some_and(|payload| {
                payload.get("stop_reason").and_then(Value::as_str) == Some("error")
                    && payload.get("terminal").and_then(Value::as_bool) != Some(false)
            })
    };
    if !facts.iter().any(is_attempt) {
        return facts.into();
    }
    let position = |row: &Value| {
        row.pointer("/raw_locator/source_position")
            .and_then(Value::as_i64)
    };
    // The first input, or work the agent did on its own, after `at`. The failed
    // message's own rows and its tools' late results are neither.
    let went_on = |at: DateTime<Utc>, failed: Option<i64>| {
        events
            .iter()
            .filter(|row| parse_iso_utc(row.get("timestamp")).is_some_and(|ts| ts > at))
            .filter(|row| failed.is_none_or(|failed| position(row).is_none_or(|p| p > failed)))
            .filter_map(|row| Some((parse_iso_utc(row.get("timestamp"))?, row)))
            .filter(|(_, row)| matches!(row["role"].as_str(), Some("user" | "assistant")))
            .min_by_key(|(ts, _)| *ts)
            .is_some_and(|(_, row)| row["role"] == "assistant")
    };
    let newest_attempt = facts
        .iter()
        .filter(|fact| is_attempt(fact))
        .filter_map(|fact| parse_iso_utc(fact.get("at")))
        .max();
    let mut recovered: HashMap<(Option<&str>, Option<i64>), &str> = HashMap::new();
    for fact in facts.iter().filter(|fact| is_attempt(fact)) {
        let Some(at) = parse_iso_utc(fact.get("at")) else {
            continue;
        };
        let pos = fact.get("source_position").and_then(Value::as_i64);
        if went_on(at, pos) {
            recovered.insert((source_epoch(fact), pos), "Reconnected");
        } else if live.is_some_and(|live| live.retrying && at <= live.observed_at)
            && Some(at) == newest_attempt
        {
            recovered.insert((source_epoch(fact), pos), "Reconnecting");
        }
    }
    if recovered.is_empty() {
        return facts.into();
    }
    facts
        .iter()
        .filter_map(|fact| {
            let line = (
                source_epoch(fact),
                fact.get("source_position").and_then(Value::as_i64),
            );
            let Some(headline) = recovered.get(&line) else {
                return Some(fact.clone());
            };
            let mut payload = fact_payload_obj(fact).unwrap_or_default();
            match fact.get("kind").and_then(Value::as_str) {
                Some("step.api_error") => {
                    payload.insert("terminal".into(), json!(false));
                    payload.insert("headline".into(), json!(headline));
                }
                Some("turn.end")
                    if payload.get("outcome").and_then(Value::as_str) == Some("error") =>
                {
                    return None;
                }
                _ => return Some(fact.clone()),
            }
            let mut fact = fact.clone();
            fact["payload"] = Value::Object(payload);
            Some(fact)
        })
        .collect::<Vec<_>>()
        .into()
}

#[allow(clippy::too_many_arguments)]
pub fn project_page_items(
    session_id: Uuid,
    provider: Option<&str>,
    closed: bool,
    cursor_run_ended: bool,
    page: Option<&RenderPageResult>,
    facts: &[Value],
    media_refs: &[Value],
    machine_sleeps: &[(DateTime<Utc>, DateTime<Utc>)],
    machine_name: Option<&str>,
    input_origins: &HashMap<String, Value>,
    live: Option<&LiveRows>,
) -> (Vec<Value>, HashMap<String, Value>) {
    let empty_vec = Vec::new();
    let events = page.map(|p| p.loaded.as_slice()).unwrap_or(&empty_vec);
    let facts = &*with_recovered_errors(facts, events, live);
    let mut completed_tool_call_ids: HashSet<String> = events
        .iter()
        .filter(|e| e.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|e| {
            e.get("tool_call_id")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();
    let running_starts = running_tool_start_call_ids(events);
    for ev in events {
        if is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                let started_at = parse_iso_utc(ev.get("timestamp"));
                let finished = match live {
                    Some(live) if live.says_open(tcid) => false,
                    Some(live) if started_at.is_some_and(|at| live.says_finished(tcid, at)) => true,
                    _ => !running_starts.contains(tcid),
                };
                if finished {
                    completed_tool_call_ids.insert(tcid.to_string());
                }
            }
        }
    }
    let tool_outcomes: HashMap<String, String> = events
        .iter()
        .filter(|e| e.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|e| {
            let tcid = e.get("tool_call_id").and_then(Value::as_str)?;
            let outcome = e.pointer("/item/outcome").and_then(Value::as_str)?;
            Some((tcid.to_string(), outcome.to_string()))
        })
        .collect();

    // A call that returned because its command moved to the background, by its
    // id: a client reads whether the task still runs from the delegation facts.
    let background_tasks: HashMap<String, Value> = facts
        .iter()
        .filter(|f| f.get("kind").and_then(Value::as_str) == Some("delegation.background"))
        .filter_map(fact_payload_obj)
        .filter_map(|payload| {
            let call = payload.get("tool_use_id").and_then(Value::as_str)?;
            Some((call.to_string(), payload.get("task_id")?.clone()))
        })
        .collect();

    let page_is_tail = page.is_none_or(|p| p.reaches_newest);
    let page_is_first = page.is_none_or(|p| p.reaches_oldest);

    let turn_ends = project_turn_ends_by_event(facts, events, page_is_tail, provider);
    let facts_by_pos = index_facts_by_pos(facts);
    let scripts = if provider.is_some_and(|name| name.eq_ignore_ascii_case("codex")) {
        codex_script_evidence(
            events.iter().map(|event| ScriptRow {
                role: event.get("role").and_then(Value::as_str).unwrap_or(""),
                tool_name: event.get("tool_name").and_then(Value::as_str),
                tool_call_id: event.get("tool_call_id").and_then(Value::as_str),
                at_ms: parse_iso_utc(event.get("timestamp")).map(|at| at.timestamp_millis()),
            }),
            facts,
            page_is_tail,
        )
    } else {
        HashMap::new()
    };

    // Media refs grouped by (envelope_id, source_position)
    let mut media_by_owner: HashMap<(String, i64), Vec<Value>> = HashMap::new();
    for mref in media_refs {
        let Some(env_id) = mref.get("envelope_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(ref_key) = mref.get("ref_key").and_then(Value::as_str) else {
            continue;
        };
        let Some(rest) = ref_key.strip_prefix("inline_data_url:") else {
            continue;
        };
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let Ok(pos) = parts[0].parse::<i64>() else {
            continue;
        };
        let hash = mref.get("media_hash").and_then(Value::as_str).unwrap_or("");
        let thumb = mref
            .get("thumb_hash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let state = if mref.get("media_state").and_then(Value::as_str) == Some("present") {
            "present"
        } else {
            "missing"
        };
        media_by_owner
            .entry((env_id.to_string(), pos))
            .or_default()
            .push(json!({
                "sha256": hash,
                "media_state": state,
                "mime_type": mref.get("mime_type"),
                "byte_size": mref.get("byte_size"),
                "blob_url": format!("/api/media/{hash}/blob"),
                "thumb_url": thumb.map(|h| format!("/api/media/{h}/blob")),
                "width": mref.get("width"),
                "height": mref.get("height"),
                "source_path": Value::Null,
                "source_offset": pos,
                "json_pointer": Value::Null,
                "original_kind": "inline_data_url",
            }));
    }

    let mut projected_with_ts: Vec<(DateTime<Utc>, usize, Value)> =
        Vec::with_capacity(events.len());
    let mut attached_api_error_positions: HashSet<i64> = HashSet::new();
    // Track which assistant source_position spawned each tool_call_id, and the
    // latest tool-result timestamp for that assistant line, so a multi-block
    // errored assistant message (e.g. OMP Cursor `[thinking, toolCall...]` with
    // `stopReason: "error"` followed by `toolResult`s) places its spliced error
    // notice AFTER its tool results at the end of the turn. A result that comes
    // after the next prompt does not move it: a page need not have read it.
    let mut tool_call_pos_by_id: HashMap<String, i64> = HashMap::new();
    let mut latest_tool_result_ts_by_pos: HashMap<i64, DateTime<Utc>> = HashMap::new();
    for event in events {
        let role = event.get("role").and_then(Value::as_str).unwrap_or("");
        let tcid = event
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if role == "user" {
            tool_call_pos_by_id.clear();
        } else if role == "assistant" && event.get("tool_name").and_then(Value::as_str).is_some() {
            if let (Some(id), Some(p)) = (
                tcid,
                event
                    .pointer("/raw_locator/source_position")
                    .and_then(Value::as_i64),
            ) {
                tool_call_pos_by_id.insert(id.to_string(), p);
            }
        } else if role == "tool" {
            if let (Some(id), Some(ts)) = (tcid, parse_iso_utc(event.get("timestamp"))) {
                if let Some(&src_pos) = tool_call_pos_by_id.get(id) {
                    latest_tool_result_ts_by_pos
                        .entry(src_pos)
                        .and_modify(|cur| {
                            if ts > *cur {
                                *cur = ts;
                            }
                        })
                        .or_insert(ts);
                }
            }
        }
    }
    for (idx, event) in events.iter().enumerate() {
        let ev_id = served_event_id(event);
        let role = event.get("role").and_then(Value::as_str).unwrap_or("user");
        let raw_content = event.get("content_text").and_then(Value::as_str);
        let (content_text, input_origin) = if role == "user" {
            if let Some(txt) = raw_content {
                let (clean, img_count) = split_engine_suffixes(txt);
                // The send this row is: its receipt names the request id, so
                // every client retires its own copy of the send on this row.
                let linked = event
                    .get("event_id")
                    .and_then(Value::as_str)
                    .and_then(|id| input_origins.get(id))
                    .or_else(|| input_origins.get(&ev_id))
                    .cloned();
                let origin = match (linked, img_count) {
                    (Some(mut origin), n) if n > 0 => {
                        let have = origin["attachment_count"].as_u64().unwrap_or(0);
                        origin["attachment_count"] = json!(have.max(n as u64));
                        Some(origin)
                    }
                    (Some(origin), _) => Some(origin),
                    // Text that carried an attachment block was delivered by
                    // Longhouse even when no receipt links it.
                    (None, n) if n > 0 => Some(json!({
                        "authored_via": "longhouse",
                        "origin": "user",
                        "session_input_id": Value::Null,
                        "client_request_id": Value::Null,
                        "attachments": [],
                        "attachment_urls": [],
                        "attachment_count": n,
                    })),
                    (None, _) => None,
                };
                (Some(Value::String(clean)), origin)
            } else {
                (None, None)
            }
        } else {
            (event.get("content_text").cloned(), None)
        };

        let tool_call_id = event
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let tool_name = event.get("tool_name").and_then(Value::as_str);
        let item_facts = event.get("item").and_then(Value::as_object);
        let tool_call_state: Option<&str> = tool_name.map(|_| {
            let outcome = tool_call_id
                .and_then(|id| tool_outcomes.get(id).map(String::as_str))
                .or_else(|| {
                    if role == "tool" {
                        item_facts
                            .and_then(|m| m.get("outcome"))
                            .and_then(Value::as_str)
                    } else {
                        None
                    }
                });
            match outcome {
                Some("failed") => "failed",
                Some("background") => {
                    if closed {
                        "completed"
                    } else {
                        "running"
                    }
                }
                _ => {
                    if tool_call_id.is_some_and(|id| completed_tool_call_ids.contains(id))
                        || cursor_run_ended
                    {
                        "completed"
                    } else if closed {
                        "dropped"
                    } else {
                        "running"
                    }
                }
            }
        });

        let pos = event
            .pointer("/raw_locator/source_position")
            .and_then(Value::as_i64);
        let subordinal = event
            .pointer("/raw_locator/event_subordinal")
            .and_then(Value::as_i64);
        let pos_facts = pos.and_then(|p| facts_by_pos.get(&p));

        let presentation = project_recorded_tool_presentation(
            tool_name,
            event.get("tool_input_json"),
            provider,
            tool_call_id.and_then(|id| scripts.get(id)),
        );
        let call_text = if presentation.is_some() {
            let raw_item_intent = item_facts
                .and_then(|m| m.get("intent"))
                .and_then(Value::as_str);
            let fact_intent = tool_name
                .filter(|n| is_description_intent_tool(n))
                .and_then(|_| pos_facts.and_then(|pf| fact_tool_intent(pf, tool_call_id)));
            let text = resolve_call_text(
                presentation.as_ref(),
                &[raw_item_intent, fact_intent.as_deref()],
                None,
            );
            if tool_call_state == Some("running") {
                text
            } else {
                text.finished()
            }
        } else {
            CallText::default()
        };

        let message_phase: Option<&str> = if role == "assistant" && tool_name.is_none() {
            let fact_phase = pos_facts
                .and_then(|pf| pf.get("message.phase"))
                .and_then(|v| v.get("phase"))
                .and_then(Value::as_str);
            match fact_phase {
                Some(p @ ("commentary" | "final_answer")) => Some(p),
                _ => match item_facts
                    .and_then(|m| m.get("phase"))
                    .and_then(Value::as_str)
                {
                    Some("commentary") => Some("commentary"),
                    Some("final") => Some("final_answer"),
                    _ => None,
                },
            }
        } else {
            None
        };

        let ik = event.get("interaction_kind").and_then(Value::as_str);
        let reasoning_withheld = ik == Some("provider_reasoning")
            && (item_facts
                .and_then(|m| m.get("visibility"))
                .and_then(Value::as_str)
                == Some("withheld")
                || raw_content == Some("Thinking:\n[Reasoning withheld]")
                || pos_facts
                    .and_then(|pf| pf.get("step.thinking"))
                    .is_some_and(|tf| {
                        tf.get("withheld").and_then(Value::as_bool) == Some(true)
                            && tf.get("chars").and_then(Value::as_i64).unwrap_or(0) == 0
                    }));

        let task_notification = if ik == Some("provider_notification") {
            pos_facts
                .and_then(|pf| pf.get("delegation.task_notification"))
                .cloned()
        } else {
            None
        };
        let waiting_bg = if ik == Some("provider_notification") {
            pos_facts
                .and_then(|pf| pf.get("delegation.waiting"))
                .and_then(|v| v.get("count"))
                .and_then(Value::as_i64)
                .or_else(|| parse_waiting_bg_from_text(raw_content))
        } else {
            None
        };

        let compaction = served_compaction(
            event,
            &ev_id,
            pos_facts.and_then(|pf| pf.get("context.compaction")),
            provider.unwrap_or(""),
        );
        let mut effective_ik = event
            .get("interaction_kind")
            .cloned()
            .unwrap_or(Value::Null);
        if ik == Some("compaction_boundary") && compaction.is_none() {
            effective_ik = json!("provider_system");
        }

        let ev_ts = parse_iso_utc(event.get("timestamp")).unwrap_or(DateTime::UNIX_EPOCH);
        let mut effective_role = role;
        let api_error = if let Some(err_map) = pos_facts
            .and_then(|pf| pf.get("step.api_error"))
            .and_then(Value::as_object)
        {
            if is_provider_written_error(event, role, tool_name, ik, raw_content, err_map) {
                // Claude's `isApiErrorMessage` writes the error sentence as an
                // assistant text row. Promote it to a single provider_notification
                // row so it renders once (not as both a reply and an error box).
                if let Some(p) = pos {
                    attached_api_error_positions.insert(p);
                }
                effective_role = "system";
                effective_ik = json!("provider_notification");
                let slept = sleep_covering(ev_ts, machine_sleeps);
                Some(Value::Object(served_api_error(
                    err_map,
                    provider,
                    machine_name,
                    slept,
                )))
            } else {
                // Never glue `step.api_error` onto thinking, tool calls,
                // compaction, empty assistant, or partial-prose rows: splice it
                // as a standalone `provider_notification` row below.
                None
            }
        } else {
            None
        };

        let ev_media = if subordinal == Some(0) {
            event
                .pointer("/raw_locator/source_envelope_id")
                .and_then(Value::as_str)
                .zip(pos)
                .and_then(|(eid, p)| media_by_owner.get(&(eid.to_string(), p)))
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let in_active = event.get("branch_kind").and_then(Value::as_str) != Some("abandoned");
        let ts_val = event.get("timestamp").cloned().unwrap_or(Value::Null);
        let item_clean = match event.get("item") {
            Some(Value::Object(m)) if m.contains_key("compaction") => {
                let mut c = m.clone();
                c.remove("compaction");
                Value::Object(c)
            }
            Some(v) => v.clone(),
            None => Value::Null,
        };

        let mut projected = json!({
            "kind": "event",
            "session_id": session_id.to_string(),
            "timestamp": ts_val,
            "event": {
                "id": ev_id,
                "cursor": event.get("cursor").cloned().unwrap_or(Value::Null),
                "role": effective_role,
                "content_text": content_text.unwrap_or(Value::Null),
                "interaction_kind": effective_ik,
                "item": item_clean,
                "raw_content_text": Value::Null,
                "input_origin": input_origin.unwrap_or(Value::Null),
                "turn_end": turn_ends.get(&ev_id).cloned().unwrap_or(Value::Null),
                "tool_name": event.get("tool_name").cloned().unwrap_or(Value::Null),
                "tool_input_json": event.get("tool_input_json").cloned().unwrap_or(Value::Null),
                "tool_output_text": event.get("tool_output_text").cloned().unwrap_or(Value::Null),
                "tool_output_truncated": false,
                "tool_output_original_chars": Value::Null,
                "tool_call_id": tool_call_id,
                "tool_presentation": presentation.unwrap_or(Value::Null),
                "tool_intent": call_text.tool_intent,
                "tool_intent_source": call_text.tool_intent_source,
                "tool_target": call_text.tool_target,
                "message_phase": message_phase,
                "reasoning_withheld": reasoning_withheld,
                "task_notification": task_notification.unwrap_or(Value::Null),
                "waiting_background_agents": waiting_bg,
                "api_error": api_error.unwrap_or(Value::Null),
                "compaction": compaction.unwrap_or(Value::Null),
                "machine_sleep": Value::Null,
                "timestamp": event.get("timestamp").cloned().unwrap_or(Value::Null),
                "in_active_context": in_active,
                "branch_id": Value::Null,
                "is_head_branch": in_active,
                "event_origin": "durable",
                "provisional_state": Value::Null,
                "provisional_cursor": Value::Null,
                "provisional_complete": false,
                "reconciled_event_id": Value::Null,
                "tool_call_state": tool_call_state,
                "media_refs": ev_media,
            },
            "action": Value::Null,
            "continued_from_session_id": Value::Null,
            "continuation_kind": Value::Null,
            "origin_label": Value::Null,
            "parent_origin_label": Value::Null,
            "parent_continuation_kind": Value::Null,
            "branched_from_event_id": Value::Null,
        });

        if role == "assistant" {
            if let Some(task) = tool_call_id.and_then(|id| background_tasks.get(id)) {
                projected["event"]["background_task_id"] = task.clone();
            }
        }
        projected_with_ts.push((ev_ts, idx, projected));
    }

    // Splice unattached step.api_error facts (transcript errors + runtime/hook
    // failures). Remove the non-empty guard so turn-1 failures with 0 render
    // events still surface, deduplicate hook/runtime failures semantically
    // against transcript facts within ±30s, and place multi-block errored
    // assistant notices after their own tool results.
    let min_ts = projected_with_ts.iter().map(|e| e.0).min();
    let max_ts = projected_with_ts.iter().map(|e| e.0).max();

    // Pre-collect transcript step.api_error signatures for semantic hook dedup
    // and check for cross-epoch collisions at the same source_position.
    let mut epochs_by_pos: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut transcript_error_sigs: Vec<(DateTime<Utc>, String, String)> = Vec::new();
    for fact in facts {
        if fact.get("kind").and_then(Value::as_str) != Some("step.api_error") {
            continue;
        }
        let Some(p) = fact.get("source_position").and_then(Value::as_i64) else {
            continue;
        };
        if let Some(ep) = fact
            .get("source_epoch")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            epochs_by_pos.entry(p).or_default().insert(ep.to_string());
        }
        if let (Some(at), Some(payload)) = (parse_iso_utc(fact.get("at")), fact_payload_obj(fact)) {
            let slept = sleep_covering(at, machine_sleeps);
            let enriched = served_api_error(&payload, provider, machine_name, slept);
            let cls = enriched
                .get("failure_class")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let err_norm = enriched
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            transcript_error_sigs.push((at, cls, err_norm));
        }
    }

    let hook_dedup_window = ChronoDuration::seconds(30);
    let mut seen_spliced_ids: HashSet<String> = HashSet::new();
    for (fact_idx, fact) in facts.iter().enumerate() {
        if fact.get("kind").and_then(Value::as_str) != Some("step.api_error") {
            continue;
        }
        let Some(fact_at) = parse_iso_utc(fact.get("at")) else {
            continue;
        };
        let pos = fact.get("source_position").and_then(Value::as_i64);
        if let Some(p) = pos {
            if attached_api_error_positions.contains(&p) {
                continue;
            }
        }
        let in_window = match (min_ts, max_ts) {
            (None, None) => page_is_tail || page_is_first,
            (Some(lo), Some(hi)) => {
                if page_is_first && page_is_tail {
                    true
                } else if page_is_tail {
                    fact_at >= lo
                } else if page_is_first {
                    fact_at <= hi
                } else {
                    fact_at >= lo && fact_at <= hi
                }
            }
            _ => false,
        };
        if !in_window {
            continue;
        }
        let Some(raw_payload) = fact_payload_obj(fact) else {
            continue;
        };
        let slept = sleep_covering(fact_at, machine_sleeps);
        let payload = served_api_error(&raw_payload, provider, machine_name, slept);

        // Semantic dedup: skip a hook/runtime failure (no source_position) only
        // when a transcript step.api_error exists within ±30s with the same
        // failure_class or overlapping error words.
        if pos.is_none() {
            let cls = payload
                .get("failure_class")
                .and_then(Value::as_str)
                .unwrap_or("");
            let err_norm = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            let duplicated_in_transcript =
                transcript_error_sigs.iter().any(|(t_at, t_cls, t_err)| {
                    (*t_at - fact_at).num_seconds().abs() <= hook_dedup_window.num_seconds()
                        && ((!cls.is_empty() && cls == t_cls)
                            || (!err_norm.is_empty()
                                && !t_err.is_empty()
                                && (t_err.contains(&err_norm) || err_norm.contains(t_err))))
                });
            if duplicated_in_transcript {
                continue;
            }
        }

        let event_id = match pos {
            Some(p) => {
                let multi_epoch = epochs_by_pos.get(&p).is_some_and(|eps| eps.len() > 1);
                if multi_epoch {
                    let ep = fact
                        .get("source_epoch")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    format!("api_error:{ep}:{p}")
                } else {
                    format!("api_error:{p}")
                }
            }
            None => runtime_api_error_id(fact_at, &payload),
        };
        if !seen_spliced_ids.insert(event_id.clone()) {
            continue;
        }

        // For multi-block errored assistant lines (e.g. OMP Cursor `[thinking,
        // toolCall...]` followed by `toolResult`s), place the spliced error
        // notice after those tool results at the bottom of the turn.
        let sort_ts = pos
            .and_then(|p| latest_tool_result_ts_by_pos.get(&p).copied())
            .map_or(fact_at, |tool_ts| fact_at.max(tool_ts));
        let iso_at = fact_at.to_rfc3339();
        let content = format_api_error_text(&payload);
        projected_with_ts.push((
            sort_ts,
            events.len() + fact_idx,
            json!({
                "kind": "event",
                "session_id": session_id.to_string(),
                "timestamp": iso_at,
                "event": {
                    "id": event_id,
                    "cursor": Value::Null,
                    "role": "system",
                    "content_text": content,
                    "interaction_kind": "provider_notification",
                    "item": Value::Null,
                    "raw_content_text": Value::Null,
                    "input_origin": Value::Null,
                    "turn_end": Value::Null,
                    "tool_name": Value::Null,
                    "tool_input_json": Value::Null,
                    "tool_output_text": Value::Null,
                    "tool_output_truncated": false,
                    "tool_output_original_chars": Value::Null,
                    "tool_call_id": Value::Null,
                    "tool_presentation": Value::Null,
                    "tool_intent": Value::Null,
                    "tool_intent_source": Value::Null,
                    "tool_target": Value::Null,
                    "message_phase": Value::Null,
                    "reasoning_withheld": false,
                    "task_notification": Value::Null,
                    "waiting_background_agents": Value::Null,
                    "api_error": Value::Object(payload),
                    "compaction": Value::Null,
                    "machine_sleep": Value::Null,
                    "timestamp": iso_at,
                    "in_active_context": true,
                    "branch_id": Value::Null,
                    "is_head_branch": true,
                    "event_origin": "durable",
                    "provisional_state": Value::Null,
                    "provisional_cursor": Value::Null,
                    "provisional_complete": false,
                    "reconciled_event_id": Value::Null,
                    "tool_call_state": Value::Null,
                    "media_refs": [],
                },
                "action": Value::Null,
                "continued_from_session_id": Value::Null,
                "continuation_kind": Value::Null,
                "origin_label": Value::Null,
                "parent_origin_label": Value::Null,
                "parent_continuation_kind": Value::Null,
                "branched_from_event_id": Value::Null,
            }),
        ));
    }

    // Splice machine sleep rows covering this page's window
    let spliced_times = || projected_with_ts.iter().map(|e| e.0);
    if let (Some(first_ts), Some(last_ts)) = (spliced_times().min(), spliced_times().max()) {
        // A sleep row is shown only for a sleep of a minute or more (shorter
        // ones are dark wakes) that came within 15 minutes of the session's own
        // activity. It is placed once across pages: on the page the sleep began
        // in, on the tail when it began after the newest event, or on the page
        // that opens within the post-wake error window.
        let min_sleep = ChronoDuration::seconds(60);
        let recent_work = ChronoDuration::minutes(15);
        let err_after_wake = ChronoDuration::seconds(crate::heads::SLEEP_ERROR_AFTER_WAKE_SECS);
        let name = machine_name.unwrap_or("The machine");

        for (slept_at, woke_at) in machine_sleeps {
            if *woke_at - *slept_at < min_sleep {
                continue;
            }
            let in_window = (*slept_at >= first_ts && *slept_at <= last_ts)
                || (page_is_tail && *slept_at > last_ts)
                || (*slept_at < first_ts && first_ts <= *woke_at + err_after_wake);
            if !in_window {
                continue;
            }
            let has_recent = projected_with_ts
                .iter()
                .any(|(ts, _, _)| *ts >= *slept_at - recent_work && *ts <= *woke_at);
            if !has_recent {
                continue;
            }
            let mins = (((*woke_at - *slept_at).num_seconds() as f64) / 60.0)
                .round()
                .max(1.0) as i64;
            let dur = if mins < 60 {
                format!("{mins} min")
            } else if mins % 60 == 0 {
                format!("{} h", mins / 60)
            } else {
                format!("{} h {} min", mins / 60, mins % 60)
            };
            let iso_slept = slept_at.to_rfc3339();
            projected_with_ts.push((
                *slept_at,
                events.len() + 1000,
                json!({
                    "kind": "event",
                    "session_id": session_id.to_string(),
                    "timestamp": iso_slept,
                    "event": {
                        "id": format!("sleep:{iso_slept}"),
                        "cursor": Value::Null,
                        "role": "system",
                        "content_text": format!("{name} was asleep for {dur}"),
                        "interaction_kind": "provider_notification",
                        "raw_content_text": Value::Null,
                        "input_origin": Value::Null,
                        "turn_end": Value::Null,
                        "tool_name": Value::Null,
                        "tool_input_json": Value::Null,
                        "tool_output_text": Value::Null,
                        "tool_output_truncated": false,
                        "tool_output_original_chars": Value::Null,
                        "tool_call_id": Value::Null,
                        "tool_presentation": Value::Null,
                        "tool_intent": Value::Null,
                        "tool_intent_source": Value::Null,
                        "message_phase": Value::Null,
                        "reasoning_withheld": false,
                        "task_notification": Value::Null,
                        "waiting_background_agents": Value::Null,
                        "api_error": Value::Null,
                        "machine_sleep": {
                            "machine": machine_name,
                            "slept_at": iso_slept,
                            "woke_at": woke_at.to_rfc3339(),
                        },
                        "timestamp": iso_slept,
                        "in_active_context": true,
                        "branch_id": Value::Null,
                        "is_head_branch": true,
                        "event_origin": "durable",
                        "provisional_state": Value::Null,
                        "provisional_cursor": Value::Null,
                        "provisional_complete": false,
                        "reconciled_event_id": Value::Null,
                        "tool_call_state": Value::Null,
                        "media_refs": [],
                    },
                    "action": Value::Null,
                    "continued_from_session_id": Value::Null,
                    "continuation_kind": Value::Null,
                    "origin_label": Value::Null,
                    "parent_origin_label": Value::Null,
                    "parent_continuation_kind": Value::Null,
                    "branched_from_event_id": Value::Null,
                }),
            ));
        }
    }

    if projected_with_ts.len() > events.len() {
        projected_with_ts.sort_by_key(|(ts, ord, _)| (*ts, *ord));
    }
    let mut items: Vec<Value> = projected_with_ts
        .into_iter()
        .map(|(_, _, item)| item)
        .collect();
    assign_legacy_compaction_keys(&mut items);
    mark_routine_stop_notices(&mut items);
    (items, turn_ends)
}

/// The page itself, cut from the items of `page.loaded` once everything that
/// stands between transcript rows (errors, sleeps, machine moves, inputs) is
/// in place. A spliced item belongs with the row before it, so pages that meet
/// at a cursor hold every item once.
pub fn cut_page_items(mut items: Vec<Value>, page: &RenderPageResult) -> Vec<Value> {
    let place = |row: &Value| {
        let cursor = row.get("cursor").and_then(Value::as_str);
        items
            .iter()
            .position(|item| item.pointer("/event/cursor").and_then(Value::as_str) == cursor)
    };
    let (first, last) = (page.window.start, page.window.end);
    let start = if page.reads_forward {
        first
            .checked_sub(1)
            .and_then(|before| place(&page.loaded[before]))
            .map_or(0, |at| at + 1)
    } else if first == 0 && page.reaches_oldest {
        0
    } else {
        page.loaded.get(first).and_then(place).unwrap_or(0)
    };
    let ends_session = last == page.loaded.len() && page.reaches_newest;
    let end = match page.loaded.get(last) {
        // A forward page leaves what stands after its last row to the next.
        _ if page.reads_forward && last > first && !ends_session => {
            place(&page.loaded[last - 1]).map_or(items.len(), |at| at + 1)
        }
        Some(next) => place(next).unwrap_or(items.len()),
        None => items.len(),
    };
    items.truncate(end);
    items.split_off(start.min(end))
}

/// Antigravity writes "all your subagents and background tasks have been
/// stopped" every time a Console turn's `agy acp` process is closed and every
/// time the next turn starts a fresh one, whether or not anything was running.
/// A notice is routine when the last thing before it is a turn that finished
/// normally with no background work left open: then there was nothing to stop.
/// Clients render routine notices quietly; anything else (a Stop, a crash, an
/// interrupted turn, work still pending) keeps the notice in full view.
pub(crate) fn mark_routine_stop_notices(items: &mut [Value]) {
    let mut clean_turn_end = false;
    for item in items.iter_mut() {
        if item.get("kind").and_then(Value::as_str) != Some("event") {
            continue;
        }
        let Some(event) = item.get_mut("event").and_then(Value::as_object_mut) else {
            continue;
        };
        let role = event.get("role").and_then(Value::as_str).unwrap_or("");
        let is_stop_notice = event
            .get("task_notification")
            .and_then(|notice| notice.get("source"))
            .and_then(Value::as_str)
            == Some("antigravity_all_tasks_stopped");
        if is_stop_notice {
            if clean_turn_end {
                if let Some(notice) = event
                    .get_mut("task_notification")
                    .and_then(Value::as_object_mut)
                {
                    notice.insert("routine".to_string(), json!(true));
                }
            }
            continue;
        }
        if let Some(turn_end) = event.get("turn_end").filter(|value| value.is_object()) {
            let completed = turn_end.get("outcome").and_then(Value::as_str) == Some("completed");
            let pending = turn_end
                .get("pending_background")
                .is_some_and(|value| !value.is_null())
                || turn_end
                    .get("pending_background_agents")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    > 0;
            clean_turn_end = completed && !pending;
            continue;
        }
        // The next prompt carries the notices; it says nothing about what ran.
        if role == "user" {
            continue;
        }
        // Model output, a tool, or another provider notice after the turn end
        // means work happened since then.
        if matches!(role, "assistant" | "tool")
            || event.get("interaction_kind").and_then(Value::as_str)
                == Some("provider_notification")
        {
            clean_turn_end = false;
        }
    }
}

pub fn build_projection_value(
    session_id: Uuid,
    branch_mode: &str,
    anchor: &str,
    cursor: Option<&str>,
    page: Option<&RenderPageResult>,
    items: Vec<Value>,
    root_session_id: &str,
    head_session_id: &str,
    transcript_revision: Option<i64>,
) -> Value {
    let total = page.map(|p| p.total).unwrap_or(0);
    let event_item_count = items
        .iter()
        .filter(|i| i.get("kind").and_then(Value::as_str) == Some("event"))
        .count();
    let page_offset = if anchor == "tail" && cursor.is_none() {
        total.saturating_sub(event_item_count)
    } else {
        0
    };
    json!({
        "root_session_id": root_session_id,
        "focus_session_id": session_id.to_string(),
        "head_session_id": head_session_id,
        "path_session_ids": [session_id.to_string()],
        "items": items,
        "total": total,
        "page_offset": page_offset,
        "branch_mode": branch_mode,
        "abandoned_events": page.map(|p| p.abandoned_events).unwrap_or(0),
        "generation_id": page.map(|p| p.generation_id.clone()),
        "next_cursor": page.and_then(|p| p.next_cursor.clone()),
        "has_more": page.is_some_and(|p| p.has_more),
        "transcript_revision": transcript_revision,
    })
}

// ---------------------------------------------------------------------------
// Lite transcript mode (`transcript_lite.py`)
// ---------------------------------------------------------------------------

fn split_output_wrapper(text: &str) -> Option<(Vec<&str>, String)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;
    let mut saw_meta = false;
    if idx < lines.len() && lines[idx].starts_with("Chunk ID: ") {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len()
        && lines[idx].starts_with("Wall time: ")
        && lines[idx].ends_with(" seconds")
    {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len() && lines[idx].starts_with("Process exited with code ") {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len() && lines[idx].starts_with("Original token count: ") {
        saw_meta = true;
        idx += 1;
    }
    if !saw_meta || idx >= lines.len() || lines[idx] != "Output:" {
        return None;
    }
    Some((lines[..=idx].to_vec(), lines[idx + 1..].join("\n")))
}

fn bound_preview_text(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let joined = if lines.len() > PREVIEW_HEAD_LINES + PREVIEW_TAIL_LINES + 1 {
        let elided = lines.len() - PREVIEW_HEAD_LINES - PREVIEW_TAIL_LINES;
        let mut kept: Vec<String> = lines[..PREVIEW_HEAD_LINES]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        kept.push(format!("… {elided} more lines …"));
        kept.extend(
            lines[lines.len() - PREVIEW_TAIL_LINES..]
                .iter()
                .map(|s| (*s).to_string()),
        );
        kept.join("\n")
    } else {
        text.to_string()
    };
    joined.chars().take(PREVIEW_MAX_CHARS + 1).collect()
}

pub fn tool_output_preview(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    if let Some((header, output)) = split_output_wrapper(&normalized) {
        let body = output.trim();
        let preview = bound_preview_text(body);
        if preview == body {
            return text.to_string();
        }
        let mut out = header.join("\n");
        out.push('\n');
        out.push_str(&preview);
        return out;
    }
    let body = normalized.trim();
    let preview = bound_preview_text(body);
    if preview == body {
        text.to_string()
    } else {
        preview
    }
}

pub fn has_structured_failure(text: Option<&str>) -> bool {
    let value = text.unwrap_or("").trim();
    if value.is_empty() {
        return false;
    }
    if value
        .as_bytes()
        .get(..12)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"[tool error]"))
    {
        return true;
    }
    if !value.starts_with('{') {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(value) else {
        return false;
    };
    if map.get("ok") == Some(&Value::Bool(false))
        || map.get("success") == Some(&Value::Bool(false))
        || map.get("is_error") == Some(&Value::Bool(true))
    {
        return true;
    }
    let exit_code = map
        .get("exit_code")
        .filter(|v| !v.is_null())
        .or_else(|| map.get("exitCode"));
    matches!(exit_code, Some(Value::Number(n)) if n.as_i64() != Some(0) && n.as_f64() != Some(0.0))
}

pub fn truncate_tool_input(value: &Value) -> (Value, bool) {
    match value {
        Value::String(s) => {
            if s.chars().count() > INPUT_STRING_MAX_CHARS {
                let cut: String = s.chars().take(INPUT_STRING_MAX_CHARS).collect();
                (Value::String(cut), true)
            } else {
                (value.clone(), false)
            }
        }
        Value::Object(map) => {
            let mut out = Map::new();
            let mut cut = false;
            for (k, v) in map {
                let (tv, c) = truncate_tool_input(v);
                out.insert(k.clone(), tv);
                cut = cut || c;
            }
            (Value::Object(out), cut)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len().min(INPUT_LIST_MAX_ITEMS));
            let mut cut = arr.len() > INPUT_LIST_MAX_ITEMS;
            for item in arr.iter().take(INPUT_LIST_MAX_ITEMS) {
                let (tv, c) = truncate_tool_input(item);
                out.push(tv);
                cut = cut || c;
            }
            (Value::Array(out), cut)
        }
        _ => (value.clone(), false),
    }
}

// Edit inputs are never cut because the collapsed +/- counts need the whole
// input; a final-answer tool's input IS the answer. A cut shell command never
// demotes to noise (the web checks `tool_input_truncated`), and a cut edit shows
// its file without a count.
fn is_edit_or_final_answer(event: &Map<String, Value>) -> bool {
    let pres = event.get("tool_presentation").and_then(Value::as_object);
    for candidate in [
        event.get("tool_name").and_then(Value::as_str),
        pres.and_then(|p| p.get("tool_name"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if is_final_answer_tool(candidate) {
            return true;
        }
    }
    let identity = [
        event.get("tool_name").and_then(Value::as_str),
        pres.and_then(|p| p.get("tool_name"))
            .and_then(Value::as_str),
        pres.and_then(|p| p.get("label")).and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();
    let words: String = identity
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    words.split_whitespace().any(|w| {
        matches!(
            w,
            "edit" | "edited" | "write" | "patch" | "replace" | "notebook" | "create"
        )
    })
}

fn presentation_ref(base: &Map<String, Value>) -> String {
    let canonical: BTreeMap<&String, &Value> = base.iter().collect();
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex_bytes(&bytes)[..12].to_string()
}

pub fn lite_projection(projection: &Value) -> Value {
    let Some(proj) = projection.as_object() else {
        return projection.clone();
    };
    let mut presentations: Map<String, Value> = Map::new();
    let focus_sid = proj.get("focus_session_id").and_then(Value::as_str);
    let mut items_out = Vec::new();
    if let Some(items) = proj.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            // A Longhouse input row is already small; lite keeps it whole.
            if item_obj.get("kind").and_then(Value::as_str) == Some("input") {
                items_out.push(item.clone());
                continue;
            }
            let mut out = Map::new();
            out.insert(
                "kind".into(),
                item_obj.get("kind").cloned().unwrap_or(Value::Null),
            );
            out.insert(
                "timestamp".into(),
                item_obj.get("timestamp").cloned().unwrap_or(Value::Null),
            );
            if item_obj.get("session_id").and_then(Value::as_str) != focus_sid {
                if let Some(sid) = item_obj.get("session_id") {
                    out.insert("session_id".into(), sid.clone());
                }
            }
            for k in [
                "action",
                "continued_from_session_id",
                "continuation_kind",
                "origin_label",
                "parent_origin_label",
                "parent_continuation_kind",
                "branched_from_event_id",
            ] {
                if let Some(v) = item_obj.get(k).filter(|v| !v.is_null()) {
                    out.insert(k.into(), v.clone());
                }
            }
            if let Some(ev) = item_obj.get("event").and_then(Value::as_object) {
                let full_input = ev.get("tool_input_json").filter(|v| !v.is_null());
                let keep_full = is_edit_or_final_answer(ev);
                let mut ev_out = Map::new();
                ev_out.insert("id".into(), ev.get("id").cloned().unwrap_or(Value::Null));
                ev_out.insert(
                    "cursor".into(),
                    ev.get("cursor").cloned().unwrap_or(Value::Null),
                );
                ev_out.insert(
                    "role".into(),
                    ev.get("role").cloned().unwrap_or(Value::Null),
                );

                let non_default = |k: &str, default: Value| -> Option<Value> {
                    let v = ev.get(k)?;
                    if *v != default {
                        Some(v.clone())
                    } else {
                        None
                    }
                };
                for (k, def) in [
                    ("content_text", Value::Null),
                    ("interaction_kind", Value::Null),
                    ("raw_content_text", Value::Null),
                    ("input_origin", Value::Null),
                    ("turn_end", Value::Null),
                    ("tool_name", Value::Null),
                    ("tool_call_id", Value::Null),
                    ("in_active_context", json!(true)),
                    ("branch_id", Value::Null),
                    ("is_head_branch", json!(true)),
                    ("event_origin", json!("durable")),
                    ("provisional_state", Value::Null),
                    ("provisional_cursor", Value::Null),
                    ("provisional_complete", json!(false)),
                    ("reconciled_event_id", Value::Null),
                    ("tool_call_state", Value::Null),
                    ("tool_intent", Value::Null),
                    ("tool_intent_source", Value::Null),
                    ("tool_target", Value::Null),
                    ("message_phase", Value::Null),
                    ("reasoning_withheld", json!(false)),
                    ("task_notification", Value::Null),
                    ("waiting_background_agents", Value::Null),
                    ("api_error", Value::Null),
                    ("compaction", Value::Null),
                    ("machine_sleep", Value::Null),
                    ("media_refs", json!([])),
                    ("item", Value::Null),
                ] {
                    if let Some(v) = non_default(k, def) {
                        ev_out.insert(k.into(), v);
                    }
                }
                if ev.get("timestamp") != item_obj.get("timestamp") {
                    if let Some(ts) = ev.get("timestamp") {
                        ev_out.insert("timestamp".into(), ts.clone());
                    }
                }
                if let Some(Value::String(target)) = ev_out.get("tool_target").cloned() {
                    if target.chars().count() > INPUT_STRING_MAX_CHARS {
                        let cut: String = target.chars().take(INPUT_STRING_MAX_CHARS - 1).collect();
                        ev_out.insert("tool_target".into(), json!(format!("{cut}…")));
                    }
                }
                if let Some(inp) = full_input {
                    if keep_full {
                        ev_out.insert("tool_input_json".into(), inp.clone());
                    } else {
                        let (trunc, cut) = truncate_tool_input(inp);
                        ev_out.insert("tool_input_json".into(), trunc);
                        if cut {
                            ev_out.insert("tool_input_truncated".into(), json!(true));
                        }
                    }
                }
                if let Some(output) = ev
                    .get("tool_output_text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let preview = tool_output_preview(output);
                    if preview != output {
                        ev_out.insert("tool_output_truncated".into(), json!(true));
                        ev_out.insert(
                            "tool_output_original_chars".into(),
                            json!(output.chars().count()),
                        );
                        if has_structured_failure(Some(output)) {
                            ev_out.insert("tool_output_failed".into(), json!(true));
                        }
                    }
                    ev_out.insert("tool_output_text".into(), json!(preview));
                }
                if let Some(pres) = ev.get("tool_presentation").and_then(Value::as_object) {
                    let mut base = Map::new();
                    for (k, v) in pres {
                        if !matches!(k.as_str(), "tool_input_json" | "shell_summary" | "children") {
                            base.insert(k.clone(), v.clone());
                        }
                    }
                    let pref = presentation_ref(&base);
                    presentations
                        .entry(pref.clone())
                        .or_insert_with(|| Value::Object(base));
                    ev_out.insert("tool_presentation_ref".into(), json!(pref));
                    if let Some(pinp) = pres.get("tool_input_json").filter(|v| !v.is_null()) {
                        if full_input == Some(pinp) {
                            ev_out.insert("tool_presentation_input".into(), json!("same"));
                        } else if keep_full {
                            ev_out.insert("tool_presentation_input".into(), json!({"value": pinp}));
                        } else {
                            let (kept, cut) = truncate_tool_input(pinp);
                            ev_out.insert("tool_presentation_input".into(), json!({"value": kept}));
                            if cut {
                                ev_out.insert("tool_input_truncated".into(), json!(true));
                            }
                        }
                    }
                    if let Some(ss) = pres.get("shell_summary").filter(|v| !v.is_null()) {
                        ev_out.insert("tool_presentation_shell_summary".into(), ss.clone());
                    }
                    if let Some(ch) = pres
                        .get("children")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        let mut ch_out = Vec::with_capacity(ch.len());
                        for c in ch {
                            if let Some(cm) = c.as_object() {
                                let mut c_clone = cm.clone();
                                if let Some(ci) = cm.get("tool_input_json") {
                                    let (ti, cut) = truncate_tool_input(ci);
                                    c_clone.insert("tool_input_json".into(), ti);
                                    if cut {
                                        ev_out.insert("tool_input_truncated".into(), json!(true));
                                    }
                                }
                                ch_out.push(Value::Object(c_clone));
                            } else {
                                ch_out.push(c.clone());
                            }
                        }
                        ev_out.insert("tool_presentation_children".into(), Value::Array(ch_out));
                    }
                }
                out.insert("event".into(), Value::Object(ev_out));
            }
            items_out.push(Value::Object(out));
        }
    }
    let mut lite = proj.clone();
    lite.insert("items".into(), Value::Array(items_out));
    lite.insert("detail".into(), json!(DETAIL_LITE));
    lite.insert("tool_presentations".into(), Value::Object(presentations));
    Value::Object(lite)
}

pub fn lite_workspace(workspace: &Value) -> Value {
    let Some(ws) = workspace.as_object() else {
        return workspace.clone();
    };
    let mut out = ws.clone();
    if let Some(proj) = ws.get("projection") {
        out.insert("projection".into(), lite_projection(proj));
    }
    if let Some(Value::Object(thread)) = ws.get("thread") {
        let mut t = thread.clone();
        t.remove("sessions");
        out.insert("thread".into(), Value::Object(t));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Export formatting (Markdown, JSON, and RFC 1952 Gzip for archive-bundle)
// ---------------------------------------------------------------------------

pub fn format_transcript_markdown(session_meta: &Value, events: &[Value]) -> String {
    let mut out = String::new();
    let title = session_meta
        .get("summary_title")
        .or_else(|| session_meta.get("anchor_title"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Longhouse Session");
    out.push_str(&format!("# {title}\n\n"));
    if let Some(sid) = session_meta.get("id").and_then(Value::as_str) {
        out.push_str(&format!("- **Session:** `{sid}`\n"));
    }
    if let Some(prov) = session_meta.get("provider").and_then(Value::as_str) {
        out.push_str(&format!("- **Provider:** {prov}\n"));
    }
    if let Some(proj) = session_meta.get("project").and_then(Value::as_str) {
        out.push_str(&format!("- **Project:** {proj}\n"));
    }
    out.push('\n');

    for ev in events {
        let role = ev.get("role").and_then(Value::as_str).unwrap_or("unknown");
        let ts = ev.get("timestamp").and_then(Value::as_str).unwrap_or("");
        let heading = match role {
            "user" => "User",
            "assistant" => "Assistant",
            "tool" => "Tool",
            "system" => "System",
            other => other,
        };
        if ts.is_empty() {
            out.push_str(&format!("## {heading}\n\n"));
        } else {
            out.push_str(&format!("## {heading} ({ts})\n\n"));
        }
        if let Some(tn) = ev.get("tool_name").and_then(Value::as_str) {
            out.push_str(&format!("**Tool:** `{tn}`\n\n"));
        }
        if let Some(txt) = ev.get("content_text").and_then(Value::as_str) {
            let cleaned = redact_secrets(&strip_noise(txt));
            if !cleaned.is_empty() {
                out.push_str(&cleaned);
                out.push_str("\n\n");
            }
        }
        if let Some(tout) = ev.get("tool_output_text").and_then(Value::as_str) {
            let cleaned = redact_secrets(tout);
            if !cleaned.is_empty() {
                out.push_str("```\n");
                out.push_str(&cleaned);
                if !cleaned.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n\n");
            }
        }
    }
    out
}

pub fn format_transcript_json_export(session_meta: &Value, events: &[Value]) -> Value {
    json!({
        "format": "longhouse-transcript-v1",
        "session": session_meta,
        "events": events,
        "event_count": events.len(),
    })
}

pub fn encode_jsonl_b64_gzip(jsonl_bytes: &[u8]) -> (String, String) {
    use std::io::Write;

    let sha = sha256_hex_bytes(jsonl_bytes);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(jsonl_bytes).expect("gzip into memory");
    let gz = encoder.finish().expect("finish gzip into memory");
    (sha, BASE64_STD.encode(gz))
}

// ---------------------------------------------------------------------------
// Provider fact HUD projections (`session_provider_facts.py`)
// ---------------------------------------------------------------------------

pub fn project_last_turn(facts: &[Value], turn_ends: &HashMap<String, Value>) -> Option<Value> {
    let mut latest_dur: Option<(DateTime<Utc>, &Value)> = None;
    let mut latest_end: Option<(DateTime<Utc>, i64, &Value)> = None;
    for f in facts {
        let Some(kind) = f.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if kind == "turn.duration"
            && f.pointer("/payload/duration_ms")
                .and_then(Value::as_i64)
                .is_some()
            && latest_dur.is_none_or(|(prev, _)| at > prev)
        {
            latest_dur = Some((at, f));
        } else if kind == "turn.end" {
            let pos = f
                .get("source_position")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if latest_end.is_none_or(|(pa, pp, _)| (at, pos) > (pa, pp)) {
                latest_end = Some((at, pos, f));
            }
        }
    }
    if let Some((at, f)) = latest_dur {
        if latest_end.is_none_or(|(ea, _, _)| at >= ea) {
            let ended_at = at.to_rfc3339();
            let event_id = turn_ends.iter().find_map(|(eid, v)| {
                if v.get("ended_at").and_then(Value::as_str) == Some(ended_at.as_str()) {
                    Some(eid.clone())
                } else {
                    None
                }
            });
            let duration_ms = f
                .pointer("/payload/duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let outcome = f
                .pointer("/payload/outcome")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "aborted" | "interrupted" | "error"))
                .unwrap_or("completed");
            return Some(json!({
                "duration_ms": duration_ms,
                "ended_at": ended_at,
                "event_id": event_id,
                "outcome": outcome,
            }));
        }
    }
    let (at, _, f) = latest_end?;
    let ended_at = at.to_rfc3339();
    let event_id = turn_ends.iter().find_map(|(eid, v)| {
        if v.get("ended_at").and_then(Value::as_str) == Some(ended_at.as_str()) {
            Some(eid.clone())
        } else {
            None
        }
    });
    let duration_ms = f
        .pointer("/payload/duration_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outcome = f
        .pointer("/payload/outcome")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "aborted" | "interrupted" | "error"))
        .unwrap_or("completed");
    Some(json!({
        "duration_ms": duration_ms,
        "ended_at": ended_at,
        "event_id": event_id,
        "outcome": outcome,
    }))
}

pub fn project_recap(facts: &[Value]) -> Option<Value> {
    let mut latest: Option<(DateTime<Utc>, &str)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("session.recap") {
            continue;
        }
        let Some(text) = f
            .pointer("/payload/text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, text));
        }
    }
    latest.map(|(at, text)| json!({"text": text, "at": at.to_rfc3339()}))
}

pub fn project_goal(facts: &[Value]) -> Option<Value> {
    let mut latest: Option<(DateTime<Utc>, &Map<String, Value>)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("session.goal") {
            continue;
        }
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        let Some(payload) = f.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, payload));
        }
    }
    let (at, payload) = latest?;
    let objective = payload
        .get("objective")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| *s == "active")?;
    let mut out = Map::new();
    out.insert("objective".into(), json!(objective));
    out.insert("status".into(), json!(status));
    out.insert("at".into(), json!(at.to_rfc3339()));
    for k in ["tokens_used", "token_budget", "time_used_seconds"] {
        if let Some(v) = payload.get(k).and_then(Value::as_i64) {
            out.insert(k.into(), json!(v));
        }
    }
    Some(Value::Object(out))
}

pub fn project_usage_latest(facts: &[Value], provider: Option<&str>) -> Option<Value> {
    let expected = provider.map(|p| p.trim().to_ascii_lowercase());
    let mut latest: Option<(DateTime<Utc>, &Map<String, Value>)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("step.usage") {
            continue;
        }
        let Some(payload) = f.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload
            .get("output_tokens")
            .and_then(Value::as_i64)
            .is_none()
        {
            continue;
        }
        if payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with('<'))
        {
            continue;
        }
        if let (Some(exp), Some(fp)) = (
            expected.as_deref(),
            payload
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase()),
        ) {
            if !fp.is_empty() && fp != exp {
                continue;
            }
        }
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, payload));
        }
    }
    let (at, payload) = latest?;
    let context_tokens = payload
        .get("context_tokens")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            [
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .filter_map(|k| payload.get(*k).and_then(Value::as_i64))
            .sum()
        });
    let model = payload.get("model").and_then(Value::as_str);
    let effort = payload.get("effort").and_then(Value::as_str);
    let context_window = payload.get("context_window").and_then(Value::as_i64);
    let output_tokens = payload
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let thinking_tokens = payload.get("thinking_tokens").and_then(Value::as_i64);
    let compact_tok = |n: i64| -> String {
        let k = ((n as f64) / 1000.0 + 0.5) as i64;
        if k >= 1000 {
            format!("{:.1}M", (n as f64) / 1_000_000.0)
        } else if n >= 1000 {
            format!("{k}k")
        } else {
            n.to_string()
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        parts.push(m.to_string());
    }
    if let Some(e) = effort.filter(|s| !s.is_empty()) {
        parts.push(e.to_string());
    }
    let ctx_str = match context_window {
        Some(w) if w > 0 => format!("{}/{} ctx", compact_tok(context_tokens), compact_tok(w)),
        _ => format!("{} ctx", compact_tok(context_tokens)),
    };
    parts.push(ctx_str);
    Some(json!({
        "model": model,
        "effort": effort,
        "context_tokens": context_tokens,
        "context_window": context_window,
        "context_window_source": context_window.map(|_| "native"),
        "output_tokens": output_tokens,
        "thinking_tokens": thinking_tokens,
        "at": at.to_rfc3339(),
        "label": parts.join(" · "),
    }))
}
