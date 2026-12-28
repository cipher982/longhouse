//! `POST /sessions/{id}/transcript`: the one read of a session's transcript.
//!
//! A client holds one window of rows, from some row to the newest. It sends
//! where its window starts and a hash of every row it holds; the answer is the
//! whole window as it reads now, with the rows it already holds named instead
//! of sent. The client replaces what it held with the answer. It never joins,
//! sorts or corrects rows, so nothing it did before can leave it with a chat
//! the server would not serve.
//!
//! A read that cannot get everything a row is drawn from fails (503), and the
//! client keeps what it has: an answer is never missing something quietly.

use std::collections::HashMap;

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use longhouse_core::state_contract::SessionActivityFacts;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::json_err;
use crate::transcript_render::{
    build_projection_value, decode_render_detail_cursor_token, input_anchor_requests, input_rows,
    lite_projection, project_goal, project_last_turn, project_page_items, project_recap, LiveRows,
    served_event_id, RenderPageResult,
};
use crate::AppState;

use super::detail::{insert_machine_change, with_input_rows};
use super::projection::{
    attach_session_headers, build_session_response_json, build_workspace_revision,
    cursor_run_ended, input_origins_unavailable, input_receipts_unavailable,
    load_session_hud_extras, load_session_input_receipts_at, project_session_hud_json,
    read_machine_sleeps, resolve_live_session, workspace_transcript_revision, ResolvedSession,
};
use super::render_cache::{read_transcript_window, TranscriptWindow};
use super::{authorize_browser, parse_branch_mode, parse_uuid_or_422};

/// Rows of a window opened with no size: enough for a screen, more past a run
/// of collapsed tools (`opening_count`), and at most this many.
const OPENING_ROWS: usize = 200;
/// The opening rows always sent, whatever they weigh.
const OPENING_FLOOR: usize = 50;
const OPENING_BYTES: usize = 192 * 1024;
const MAX_ROWS_PER_READ: usize = 2000;
/// Characters of one row's hash in `have` (48 bits).
const HASH_CHARS: usize = 8;
/// Hashes of about 250,000 held rows, many times the longest session.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptRequest {
    /// The `start` of the window held, from the last answer.
    pub start: Option<String>,
    /// The most rows to answer with, newest kept. A window whose start is
    /// older opens later instead. It bounds a window the reader only follows:
    /// `extend` and `reach` open past it. With neither `start` nor `limit`, an opening.
    pub limit: Option<usize>,
    /// Open the window this many rows farther back.
    #[serde(default)]
    pub extend: usize,
    /// Open the window far enough back to hold this row.
    pub reach: Option<String>,
    /// The hashes of the rows held, in order, with nothing between them.
    #[serde(default)]
    pub have: String,
    pub branch_mode: Option<String>,
    /// Send the session too, as the workspace read does.
    #[serde(default)]
    pub session: bool,
}

/// A row as the client compares it. Equal hashes are the same row showing the
/// same thing.
fn row_hash(item: &Value) -> String {
    let digest = Sha256::digest(serde_json::to_vec(item).unwrap_or_default());
    URL_SAFE_NO_PAD.encode(&digest[..6])
}

/// The window in order: runs of held rows (`keep`: first index in `have`,
/// count) and the rows the client lacks. Drops the presentations only kept
/// rows use.
fn answer_rows(
    items: Vec<Value>,
    have: &str,
    presentations: &mut Map<String, Value>,
) -> Vec<Value> {
    let mut held: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (at, hash) in have.as_bytes().chunks_exact(HASH_CHARS).enumerate() {
        held.entry(hash).or_default().push(at);
    }
    let mut used = Map::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut run: Option<(usize, usize)> = None;
    for item in items {
        let hash = row_hash(&item);
        let at = held.get(hash.as_bytes()).map(|places| match run {
            Some((from, count)) if places.contains(&(from + count)) => from + count,
            _ => places[0],
        });
        match (at, &mut run) {
            (Some(at), Some((from, count))) if at == *from + *count => *count += 1,
            (at, _) => {
                if let Some((from, count)) = run.take() {
                    rows.push(json!({"keep": [from, count]}));
                }
                run = at.map(|at| (at, 1));
            }
        }
        if at.is_none() {
            if let Some(name) = item["event"]["tool_presentation_ref"].as_str() {
                if let Some(presentation) = presentations.get(name) {
                    used.insert(name.to_owned(), presentation.clone());
                }
            }
            rows.push(json!({"hash": hash, "item": item}));
        }
    }
    if let Some((from, count)) = run {
        rows.push(json!({"keep": [from, count]}));
    }
    *presentations = used;
    rows
}

// Keep the normal 50-event window for prose. On a run of collapsed tools
// walk farther back for roughly a screen and a half of text. WebKit still
// measures the real height and can ask for another page on a large device.
fn opening_count(events: &[Value]) -> usize {
    let mut lines = 0;
    for (i, event) in events.iter().rev().enumerate() {
        if matches!(event["role"].as_str(), Some("user" | "assistant"))
            && event["tool_name"].is_null()
            && event["interaction_kind"].as_str() != Some("provider_reasoning")
        {
            if let Some(text) = event["content_text"].as_str().filter(|t| !t.is_empty()) {
                lines += 1 + text
                    .lines()
                    .map(|line| line.chars().count().div_ceil(42).max(1))
                    .sum::<usize>();
            }
        }
        if i >= 49 && lines >= 32 {
            return i + 1;
        }
    }
    events.len()
}

fn keep_newest(page: &mut RenderPageResult, count: usize) {
    if page.window.len() <= count {
        return;
    }
    page.window.start = page.window.end - count;
    page.has_more = true;
    page.next_cursor = page.events()[0]["cursor"].as_str().map(str::to_owned);
}

/// The engine's own account of the running turn, for `project_page_items`.
pub(super) fn live_rows(activity: &SessionActivityFacts) -> Option<LiveRows> {
    let work = activity.live_work.as_ref()?;
    Some(LiveRows {
        open_calls: work
            .open_calls
            .as_ref()
            .map(|ids| ids.iter().cloned().collect()),
        retrying: work.retry.is_some(),
        observed_at: DateTime::parse_from_rfc3339(activity.observed_at.as_deref()?)
            .ok()?
            .with_timezone(&Utc),
    })
}

async fn session_transcript(
    state: AppState,
    owner_id: i64,
    session_id: String,
    ask: TranscriptRequest,
) -> Result<Response, Response> {
    let started = std::time::Instant::now();
    let branch_mode = parse_branch_mode(ask.branch_mode.as_deref())?;
    let held = ask.have.len() / HASH_CHARS;
    let resolved = resolve_live_session(&state, &session_id, owner_id, true).await?;
    let id = parse_uuid_or_422(&resolved.effective_session_id, "session_id")?;
    // A continuation or an alias can answer for another session: its places
    // are not places here, so the window opens anew.
    let start = ask
        .start
        .as_deref()
        .map(decode_render_detail_cursor_token)
        .transpose()
        .map_err(|e| json_err(StatusCode::UNPROCESSABLE_ENTITY, e))?
        .filter(|cursor| cursor.session_id == id);

    let ((storage, facts, media, sync_warning), sleeps, receipts) = tokio::join!(
        load_session_hud_extras(&state, &resolved, owner_id, ask.session),
        read_machine_sleeps(&state, &resolved, owner_id),
        load_session_input_receipts_at(&state, &resolved, owner_id),
    );
    let unavailable = |what: &str| {
        json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{what} unavailable; read again"),
        )
    };
    if storage.is_none() {
        return Err(unavailable("session facts"));
    }
    let sleeps = sleeps.ok_or_else(|| unavailable("machine sleeps"))?;
    let (receipts, _) = receipts.ok_or_else(input_receipts_unavailable)?;
    let inputs = input_rows(&receipts);
    let anchor_requests = input_anchor_requests(&inputs);

    let opening = start.is_none() && ask.limit.is_none();
    let mut window = TranscriptWindow {
        rows: match &start {
            Some(_) => ask.extend.min(MAX_ROWS_PER_READ),
            None => ask
                .limit
                .unwrap_or(OPENING_ROWS)
                .clamp(1, MAX_ROWS_PER_READ),
        },
        from: start.as_ref().map(|cursor| cursor.order_key()),
        at_most: ask.limit.filter(|_| ask.extend == 0 && ask.reach.is_none()),
        reach: ask.reach.clone(),
    };
    let mut loaded = read_transcript_window(
        &state,
        id,
        owner_id,
        &window,
        &branch_mode,
        &anchor_requests,
    )
    .await?;
    // A rebuild can renumber rows, so the place held may now be past them.
    // The reader keeps at least the length of chat they had, and gets what
    // they asked for beyond it.
    let rebuilt = start.as_ref().is_some_and(|cursor| {
        loaded.generation_id.as_deref() != Some(cursor.render_generation.to_string().as_str())
    });
    let most = window.at_most.unwrap_or(usize::MAX);
    let wanted = held.min(most) + window.rows;
    let short = loaded.page.window.len() < wanted;
    if start.is_some()
        && loaded.page.has_more
        && (loaded.page.window.is_empty() || (rebuilt && short))
    {
        (window.from, window.at_most) = (None, None);
        window.rows = wanted.max(OPENING_FLOOR.min(most));
        loaded = read_transcript_window(
            &state,
            id,
            owner_id,
            &window,
            &branch_mode,
            &anchor_requests,
        )
        .await?;
    }
    let input_anchors = loaded.input_anchors;
    let mut page = loaded.page;
    let origins = crate::routes_session_chat::input_origins_for_events(
        &state,
        &resolved.effective_session_id,
        owner_id,
        &page.loaded,
    )
    .await
    .ok_or_else(input_origins_unavailable)?;

    let catalog = &resolved.legacy_facts["catalog"];
    let provider = catalog["provider"].as_str();
    let machine = catalog["device_name"]
        .as_str()
        .or_else(|| catalog["device_id"].as_str());
    let root = catalog["thread_root_session_id"]
        .as_str()
        .unwrap_or(&resolved.effective_session_id);
    let revision = workspace_transcript_revision(&resolved.legacy_facts)
        .unwrap_or(resolved.session_state.transcript.transcript_revision);
    let project = |page: &RenderPageResult| {
        let (mut items, ends) = project_page_items(
            id,
            provider,
            resolved.session_state.disposition.state == "closed",
            cursor_run_ended(&resolved),
            Some(page),
            &facts,
            &media,
            &sleeps,
            machine,
            &origins,
            live_rows(&resolved.session_state.activity).as_ref(),
        );
        insert_machine_change(&mut items, &resolved.legacy_facts);
        let items = with_input_rows(items, Some(&inputs), &input_anchors, id, page);
        let full = build_projection_value(
            id,
            &branch_mode,
            "tail",
            None,
            Some(page),
            items,
            root,
            &resolved.effective_session_id,
            Some(revision),
        );
        (lite_projection(&full), ends)
    };
    let sized_opening = opening && ask.reach.is_none();
    if sized_opening {
        let count = opening_count(page.events());
        keep_newest(&mut page, count);
    }
    let (mut projection, mut ends) = project(&page);
    if sized_opening
        && page.window.len() > OPENING_FLOOR
        && serde_json::to_vec(&projection).is_ok_and(|bytes| bytes.len() > OPENING_BYTES)
    {
        keep_newest(&mut page, OPENING_FLOOR);
        (projection, ends) = project(&page);
    }

    let Value::Array(items) = projection["items"].take() else {
        return Err(json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "transcript has no rows",
        ));
    };
    let mut presentations = match projection["tool_presentations"].take() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let rows = answer_rows(items, &ask.have, &mut presentations);
    let mut body = json!({
        "session_id": resolved.effective_session_id,
        "root_session_id": root,
        "branch_mode": branch_mode,
        "rows": rows,
        "tool_presentations": presentations,
        "start": page.events().first().map(|event| event["cursor"].clone()),
        "has_older": page.has_more,
        "total": page.total,
        "abandoned_events": page.abandoned_events,
        "generation_id": loaded.generation_id,
        "transcript_revision": revision,
    });
    if ask.session {
        let latest = page
            .events()
            .last()
            .map(served_event_id)
            .filter(|id| !id.is_empty());
        body["workspace_revision"] = build_workspace_revision(&resolved, latest.as_deref(), 1);
        body["control_only"] = json!(page.total == 0 && resolved.session_state.control.is_some());
        body["session"] = session_header(&resolved, sync_warning, &facts, &ends, receipts);
    }
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    attach_session_headers(&mut resp, &resolved);
    let timing = format!(
        "transcript;dur={:.1}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    if let Ok(value) = HeaderValue::from_str(&timing) {
        resp.headers_mut().append("server-timing", value);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

fn session_header(
    resolved: &ResolvedSession,
    sync_warning: Option<Value>,
    facts: &[Value],
    ends: &HashMap<String, Value>,
    receipts: Vec<Value>,
) -> Value {
    let runtime_meta = resolved
        .legacy_facts
        .get("runtime_meta")
        .unwrap_or(&Value::Null);
    let provider = resolved.legacy_facts["catalog"]["provider"].as_str();
    let hud = project_session_hud_json(
        facts,
        runtime_meta,
        provider,
        &resolved.session_state.delegation,
    );
    build_session_response_json(
        resolved,
        sync_warning,
        project_last_turn(facts, ends),
        project_recap(facts),
        project_goal(facts),
        &hud,
        receipts,
        None,
    )
}

async fn answer(state: AppState, owner_id: i64, session_id: String, req: Request) -> Response {
    let bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "transcript request too large",
            )
        }
    };
    let ask = match serde_json::from_slice(&bytes) {
        Ok(ask) => ask,
        Err(e) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    };
    session_transcript(state, owner_id, session_id, ask)
        .await
        .unwrap_or_else(|refused| refused)
}

pub async fn timeline_session_transcript_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    match authorize_browser(req.headers(), &state).await {
        Ok(owner_id) => answer(state, owner_id, session_id, req).await,
        Err(resp) => resp,
    }
}

pub async fn agents_session_transcript_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    match verify_agents_caller(req.headers(), &state).await {
        Ok(principal) => answer(state, principal.owner_id, session_id, req).await,
        Err(AgentAuthError::Http(code, body)) => (code, Json(body)).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(names: &[&str]) -> Vec<Value> {
        names
            .iter()
            .map(|name| json!({"kind": "event", "event": {"id": name}}))
            .collect()
    }

    /// What every client does with an answer: one pass over the rows it held.
    fn apply(held: &[(String, Value)], answer: &[Value]) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for row in answer {
            if let Some(keep) = row["keep"].as_array() {
                let (from, count) = (
                    keep[0].as_u64().unwrap() as usize,
                    keep[1].as_u64().unwrap() as usize,
                );
                out.extend_from_slice(&held[from..from + count]);
            } else {
                out.push((
                    row["hash"].as_str().unwrap().to_owned(),
                    row["item"].clone(),
                ));
            }
        }
        out
    }

    #[test]
    fn an_answer_turns_whatever_was_held_into_the_window() {
        let before = ["a", "b", "same", "c", "same", "d", "e"];
        for after in [
            &["a", "b", "same", "c", "same", "d", "e"][..],
            &["a", "b", "same", "c", "same", "d", "e", "f"],
            &["c", "same", "d", "e"],
            &["z", "a", "b", "x", "same", "same", "same", "c", "e", "d"],
            &["e", "d", "c", "b", "a"],
            &[],
        ] {
            let held = apply(&[], &answer_rows(rows(&before), "", &mut Map::new()));
            let have: String = held.iter().map(|(hash, _)| hash.as_str()).collect();
            let answer = answer_rows(rows(after), &have, &mut Map::new());
            let now: Vec<Value> = apply(&held, &answer)
                .into_iter()
                .map(|(_, item)| item)
                .collect();
            assert_eq!(now, rows(after));
        }
        let have: String = rows(&before).iter().map(row_hash).collect();
        assert_eq!(
            answer_rows(rows(&before), &have, &mut Map::new()),
            [json!({"keep": [0, 7]})]
        );
    }

    #[test]
    fn an_answer_carries_only_the_presentations_its_new_rows_use() {
        let mut items = rows(&["old", "new"]);
        items[0]["event"]["tool_presentation_ref"] = json!("p1");
        items[1]["event"]["tool_presentation_ref"] = json!("p2");
        let mut presentations = Map::from_iter([("p1".into(), json!(1)), ("p2".into(), json!(2))]);
        let have = row_hash(&items[0]);
        answer_rows(items, &have, &mut presentations);
        assert_eq!(Value::Object(presentations), json!({"p2": 2}));
    }

    #[test]
    fn an_opening_window_grows_through_tools_but_stops_at_enough_text() {
        let mut events: Vec<_> = (0..200)
            .map(|n| json!({"cursor":n.to_string(),"role":"assistant","tool_name":"shell"}))
            .collect();
        assert_eq!(opening_count(&events), 200);
        events[195] = json!({"role":"assistant","interaction_kind":"provider_reasoning",
                            "content_text":"hidden\n".repeat(100),"cursor":"195"});
        assert_eq!(opening_count(&events), 200);
        events[118] =
            json!({"role":"user","content_text":"long conversation\n".repeat(40),"cursor":"118"});
        assert_eq!(opening_count(&events), 82);
        let mut page = RenderPageResult {
            session_id: String::new(),
            generation_id: String::new(),
            branch_mode: "head".into(),
            window: 0..events.len(),
            loaded: events,
            total: 200,
            ..Default::default()
        };
        keep_newest(&mut page, 82);
        assert_eq!(page.next_cursor.as_deref(), Some("118"));
        assert!(page.has_more);
        assert_eq!(page.events().len(), 82);
        assert_eq!(
            opening_count(&vec![json!({"role":"user","content_text":"a"}); 200]),
            50
        );
    }
}
