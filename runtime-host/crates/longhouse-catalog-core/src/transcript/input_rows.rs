//! Longhouse's own inputs (sends, steers, follow-ups, wake-ups and Longhouse
//! notices) as rows of the served transcript.
//!
//! A send is one row from the moment the server accepts it until its
//! transcript echo replaces it. While its receipt is not linked to a transcript
//! row, the projection serves it as an `input` item; once linked, the user row
//! carries its `input_origin.client_request_id` and the input item is gone.
//! Clients never merge a second list into the transcript or place rows by
//! clock: the server decides each input's place, once, for every client.
//!
//! Place is by commit order on the server's own clock. An anchored input
//! stands right after the newest transcript row the server had committed when
//! it accepted the input (or started its Console turn); see
//! `store_input_anchors` in catalogd. That anchor is one key for the whole
//! session, so every page agrees on where an input stands and exactly one
//! page holds it. A tail input waits by the composer, after every row of the
//! newest page.
//!
//! A steer stands where the agent read it, because every row above it was
//! made without it. The provider having it (`delivered`) is not the agent
//! reading it: OMP over a Cursor model holds one for the rest of the turn. So
//! it stays at the tail (`waiting_for_agent`) until its transcript row says it
//! entered the conversation, and that row is its place. One whose turn ended
//! with no such row (`unread`) stands where that turn ended. Never place a
//! steer by when it was sent or delivered.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::cursor::decode_render_detail_cursor_token;
use crate::time::{format_sqlite_naive_utc, parse_sqlite_utc};
use crate::turn_index::OrderKey;

/// Where an input stands among the transcript rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPlacement {
    /// Waits by the composer: queued follow-ups, failures, a steer the agent
    /// has not read yet, a send still in flight with no turn. Only the newest
    /// page holds it, after every transcript row.
    Tail,
    /// Stands after the newest row the server had committed at this server
    /// time (`YYYY-MM-DD HH:MM:SS.ffffff`, UTC).
    At(String),
}

impl InputPlacement {
    /// The server time an anchored input's place comes from.
    pub fn anchor_time(&self) -> Option<&str> {
        match self {
            InputPlacement::At(at) => Some(at),
            InputPlacement::Tail => None,
        }
    }
}

/// One receipt served as a row.
#[derive(Debug, Clone, PartialEq)]
pub struct InputRow {
    pub placement: InputPlacement,
    /// The receipt summary, exactly as `GET /inputs` serves it.
    pub receipt: Value,
}

const TERMINAL_TURN_STATES: [&str; 3] = ["completed", "failed", "cancelled"];

/// The anchor catalogd returns for an input newer than every commit the read
/// can see: it stands after every row so far.
pub const ANCHOR_AFTER_ALL: &str = "after";

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The failure code a client reads: `last_error_code`, else the prefix of
/// `last_error` before its first colon (web `receiptFailureCode`).
fn failure_code(receipt: &Value) -> Option<String> {
    if let Some(code) = str_at(receipt, "/last_error_code") {
        return Some(code.to_ascii_lowercase());
    }
    let error = str_at(receipt, "/last_error")?.to_ascii_lowercase();
    let code = error.split(':').next().unwrap_or("").trim().to_string();
    (!code.is_empty()).then_some(code)
}

fn parse_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| parse_sqlite_utc(raw))
}

/// The receipts that are rows, and where each stands. `receipts` is the
/// session's recent receipt list (`list_recent_input_receipts`), oldest first.
pub fn input_rows(receipts: &[Value]) -> Vec<InputRow> {
    let mut rows = Vec::new();
    for receipt in receipts {
        // Linked: the transcript row is this send, stamped with its request id.
        if str_at(receipt, "/durable_event_id").is_some() {
            continue;
        }
        let status = str_at(receipt, "/status").unwrap_or("");
        let intent = str_at(receipt, "/intent").unwrap_or("auto");
        let origin = str_at(receipt, "/origin").unwrap_or("user");
        let turn_state = str_at(receipt, "/turn/state");
        let code = failure_code(receipt);
        // A steer refused because its turn ended is the sender's decision
        // (follow up instead, or dismiss), never a failure row of its own.
        if intent == "steer" && code.as_deref() == Some("turn_ended") {
            continue;
        }
        if status == "cancelled" && str_at(receipt, "/last_error").is_none() && code.is_none() {
            continue;
        }
        let settled =
            status == "delivered" && turn_state.is_none_or(|s| TERMINAL_TURN_STATES.contains(&s));
        let tail = waits_for_agent(receipt)
            || origin == "user"
                && (matches!(status, "queued" | "failed" | "cancelled" | "created")
                    || turn_state == Some("queued")
                    || (intent == "steer" && !settled)
                    || (status == "delivering" && turn_state.is_none()));
        let placement = match (tail, anchor_time(receipt)) {
            (false, Some(at)) => InputPlacement::At(at),
            _ => InputPlacement::Tail,
        };
        rows.push(InputRow {
            placement,
            receipt: receipt.clone(),
        });
    }
    rows
}

/// A steer the provider holds and the agent has not read.
fn waits_for_agent(receipt: &Value) -> bool {
    str_at(receipt, "/delivery") == Some("waiting_for_agent")
}

/// The server time an anchored input stands at: when the server accepted it,
/// or when its Console turn started if that was later (a follow-up that waited
/// for the turn before it stands where its own turn began), or, for a steer
/// never seen read, when its turn ended (`steer_closed_at`).
fn anchor_time(receipt: &Value) -> Option<String> {
    if let Some(closed) = str_at(receipt, "/steer_closed_at").and_then(parse_time) {
        return Some(format_sqlite_naive_utc(closed));
    }
    let created = str_at(receipt, "/created_at").and_then(parse_time);
    let started = str_at(receipt, "/turn/started_at").and_then(parse_time);
    let at = match (created, started) {
        (Some(c), Some(s)) => c.max(s),
        (Some(c), None) => c,
        (None, Some(s)) => s,
        (None, None) => return None,
    };
    Some(format_sqlite_naive_utc(at))
}

/// What the page read must resolve to anchor keys, in order: each anchored
/// input's server time. The
/// `storage.session.render_manifest.v2` `input_anchors` parameter.
pub fn input_anchor_requests(rows: &[InputRow]) -> Vec<Value> {
    rows.iter()
        .filter_map(|row| match &row.placement {
            InputPlacement::At(at) => Some(json!({ "at": at })),
            InputPlacement::Tail => None,
        })
        .collect()
}

/// Anchored user inputs whose state can still change (in delivery, or their
/// turn still running) that this page of items does not hold. A pushed tail
/// delta replaces only the rows it carries, so with any of these a client
/// must read instead (`workspace_delta`).
pub fn changing_inputs_off_page(rows: &[InputRow], items: &[Value]) -> usize {
    let identity = |input: &Value| {
        str_at(input, "/client_request_id")
            .map(str::to_string)
            .or_else(|| input.get("id").map(Value::to_string))
    };
    let held: std::collections::HashSet<String> = items
        .iter()
        .filter(|item| item.get("kind").and_then(Value::as_str) == Some("input"))
        .filter_map(|item| item.get("input").and_then(identity))
        .collect();
    rows.iter()
        .filter(|row| row.placement.anchor_time().is_some())
        .filter(|row| input_may_move(&row.receipt))
        .filter(|row| identity(&row.receipt).is_none_or(|id| !held.contains(&id)))
        .count()
}

/// Whether an anchored input's row can still change: a user's input in
/// delivery, not read yet, or whose turn still runs (its state shows), or a wake or notice
/// whose turn has not started (its place moves to where the turn starts).
pub fn input_may_move(receipt: &Value) -> bool {
    let running =
        str_at(receipt, "/turn/state").is_some_and(|s| !TERMINAL_TURN_STATES.contains(&s));
    if waits_for_agent(receipt) {
        true
    } else if str_at(receipt, "/origin").unwrap_or("user") == "user" {
        str_at(receipt, "/status") != Some("delivered") || running
    } else {
        running && str_at(receipt, "/turn/started_at").is_none()
    }
}

/// Which part of the session's rows a page holds.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PageEdges {
    /// No newer transcript row exists beyond this page.
    pub newest: bool,
    /// No older transcript row exists before this page.
    pub oldest: bool,
    /// A forward read after this cursor row: an input standing after it and
    /// before the page's first row opens the page (a client replaces what it
    /// holds after that row with the page).
    pub after: Option<OrderKey>,
    /// A backward read before this cursor row: an input standing after the
    /// page's last row and before it closes the page.
    pub before: Option<OrderKey>,
}

impl PageEdges {
    /// From a page read: its anchor (`tail` or `start`), the cursor row it
    /// continued from, and whether rows remain beyond it.
    pub fn of(anchor: &str, cursor: Option<OrderKey>, has_more: bool) -> Self {
        if anchor == "tail" {
            PageEdges {
                newest: cursor.is_none(),
                oldest: !has_more,
                after: None,
                before: cursor,
            }
        } else {
            PageEdges {
                newest: !has_more,
                oldest: cursor.is_none(),
                after: cursor,
                before: None,
            }
        }
    }

    /// An input standing before every row of the page belongs to it.
    fn opens(&self, anchor: Option<&OrderKey>) -> bool {
        self.oldest || anchor.is_some_and(|a| self.after.as_ref().is_some_and(|c| a >= c))
    }

    /// An input standing after every row of the page belongs to it.
    fn closes(&self, anchor: &OrderKey) -> bool {
        self.newest || self.before.as_ref().is_some_and(|c| anchor < c)
    }

    /// A page with no rows holds the inputs between its cursor and the end it
    /// read toward: after the cursor for a forward read, before it for a
    /// backward one, every input for a session with no rows.
    fn holds_without_rows(&self, anchor: &OrderKey) -> bool {
        self.after.as_ref().is_none_or(|c| anchor >= c)
            && self.before.as_ref().is_none_or(|c| anchor < c)
    }
}

fn parse_anchor_key(value: &Value) -> Option<OrderKey> {
    let a = value.as_array()?;
    if a.len() != 7 {
        return None;
    }
    Some((
        a[0].as_i64()?,
        a[1].as_str()?.to_string(),
        a[2].as_str()?.to_string(),
        a[3].as_str()?.to_string(),
        a[4].as_str()?.to_string(),
        a[5].as_i64()?,
        a[6].as_i64()?,
    ))
}

fn item_order_key(item: &Value) -> Option<OrderKey> {
    let token = item.pointer("/event/cursor").and_then(Value::as_str)?;
    decode_render_detail_cursor_token(token)
        .ok()
        .map(|cursor| cursor.order_key())
}

fn input_item(session_id: &str, row: &InputRow) -> Value {
    json!({
        "kind": "input",
        "session_id": session_id,
        "timestamp": row.receipt.get("created_at").cloned().unwrap_or(Value::Null),
        "placement": match row.placement {
            InputPlacement::Tail => "tail",
            InputPlacement::At(_) => "anchored",
        },
        "input": row.receipt,
    })
}

/// Splice input rows into one page of projection items, in commit order.
///
/// `anchors` holds, in the order of `input_anchor_requests(rows)`, each anchored
/// input's anchor as catalogd returned it: the key of the newest row committed
/// by then, `null` (before every row of the session) or `"after"` (after every
/// row so far). An anchored input stands before the first row newer than its
/// anchor; a page holds it only if the anchor falls inside the page, or
/// beyond the page on the side where no more rows exist. Tail inputs end the
/// newest page.
pub fn splice_input_rows(
    items: Vec<Value>,
    rows: &[InputRow],
    anchors: &[Value],
    session_id: &str,
    edges: PageEdges,
) -> Vec<Value> {
    if rows.is_empty() {
        return items;
    }
    let keys: Vec<Option<OrderKey>> = items.iter().map(item_order_key).collect();
    let first_key = keys.iter().flatten().next().cloned();
    let last_key = keys.iter().flatten().last().cloned();

    // (insert before this item index, anchor time, item)
    let mut placed: Vec<(usize, String, Value)> = Vec::new();
    let mut tail: Vec<Value> = Vec::new();
    let mut anchor_iter = anchors.iter();
    // A render can become current between reading receipts and loading this page.
    // The durable row wins. Consume its anchor too, so later sends stay in place.
    let served: std::collections::HashSet<_> = items
        .iter()
        .filter_map(|item| str_at(item, "/event/input_origin/client_request_id"))
        .collect();
    for row in rows {
        if str_at(&row.receipt, "/client_request_id").is_some_and(|id| served.contains(id)) {
            if row.placement.anchor_time().is_some() {
                anchor_iter.next();
            }
            continue;
        }
        match &row.placement {
            InputPlacement::Tail => {
                if edges.newest {
                    tail.push(input_item(session_id, row));
                }
            }
            InputPlacement::At(at) => {
                let raw = anchor_iter.next();
                if raw.and_then(Value::as_str) == Some(ANCHOR_AFTER_ALL) {
                    if edges.newest {
                        placed.push((items.len(), at.clone(), input_item(session_id, row)));
                    }
                    continue;
                }
                let anchor = raw.and_then(parse_anchor_key);
                let index = match (&anchor, &first_key, &last_key) {
                    // Before every row of the session.
                    (None, _, _) => edges.opens(None).then_some(0),
                    // An empty page: no rows on this side of its cursor.
                    (Some(a), None, _) | (Some(a), _, None) => {
                        edges.holds_without_rows(a).then_some(items.len())
                    }
                    (Some(a), Some(first), Some(last)) => {
                        if a < first {
                            edges.opens(Some(a)).then_some(0)
                        } else if a > last {
                            edges.closes(a).then_some(items.len())
                        } else {
                            Some(
                                keys.iter()
                                    .position(|k| k.as_ref().is_some_and(|k| k > a))
                                    .unwrap_or(items.len()),
                            )
                        }
                    }
                };
                if let Some(index) = index {
                    placed.push((index, at.clone(), input_item(session_id, row)));
                }
            }
        }
    }
    // Inputs before the same row keep the order the server accepted them in.
    placed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    let mut out = Vec::with_capacity(items.len() + placed.len() + tail.len());
    let mut placed = placed.into_iter().peekable();
    for (index, item) in items.into_iter().enumerate() {
        while placed.peek().is_some_and(|p| p.0 == index) {
            out.push(placed.next().expect("peeked").2);
        }
        out.push(item);
    }
    out.extend(placed.map(|p| p.2));
    // The agent reads a waiting steer before any queued follow-up.
    tail.sort_by_key(|item| !waits_for_agent(&item["input"]));
    out.extend(tail);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::cursor::{render_detail_cursor_token, RenderDetailCursor};
    use uuid::Uuid;

    const SID: &str = "7d1d9a9d-a137-4ca1-9833-56a1c3f1a209";

    fn epoch() -> Uuid {
        Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap()
    }

    fn key(position: i64) -> OrderKey {
        (
            1_000 + position,
            "m".into(),
            "claude".into(),
            "src".into(),
            epoch().to_string(),
            position,
            0,
        )
    }

    fn key_json(position: i64) -> Value {
        let k = key(position);
        json!([k.0, k.1, k.2, k.3, k.4, k.5, k.6])
    }

    fn row(position: i64) -> Value {
        let cursor = RenderDetailCursor {
            session_id: Uuid::parse_str(SID).unwrap(),
            render_generation: Uuid::nil(),
            order_time_us: 1_000 + position,
            machine_id: "m".into(),
            provider: "claude".into(),
            opaque_source_id: "src".into(),
            source_epoch: epoch(),
            source_position: position as u64,
            event_subordinal: 0,
            event_tag: None,
        };
        json!({
            "kind": "event",
            "event": {"id": format!("e{position}"), "cursor": render_detail_cursor_token(&cursor).unwrap()},
        })
    }

    fn receipt(crid: &str, extra: Value) -> Value {
        let mut r = json!({
            "client_request_id": crid,
            "origin": "user",
            "intent": "auto",
            "status": "delivered",
            "text": crid,
            "created_at": "2026-12-16T21:04:00.385609Z",
            "durable_event_id": null,
            "turn": null,
        });
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        r
    }

    fn ids(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item["kind"].as_str() {
                Some("input") => format!(
                    "in:{}",
                    item["input"]["client_request_id"].as_str().unwrap()
                ),
                _ => item["event"]["id"].as_str().unwrap().to_string(),
            })
            .collect()
    }

    #[test]
    fn transcript_continuity_promotion_during_a_page_read_keeps_one_copy_and_later_anchors() {
        let rows = input_rows(&[receipt("linked", json!({})), receipt("later", json!({}))]);
        let mut event = row(1);
        event["event"]["input_origin"] = json!({"client_request_id":"linked"});
        let page = splice_input_rows(
            vec![event],
            &rows,
            &[Value::Null, json!(ANCHOR_AFTER_ALL)],
            SID,
            PageEdges::of("tail", None, false),
        );
        assert_eq!(ids(&page), ["e1", "in:later"]);
    }

    #[test]
    fn a_linked_send_is_its_transcript_row_not_an_input_row() {
        let rows = input_rows(&[
            receipt("linked", json!({"durable_event_id": "e1"})),
            receipt("lost", json!({})),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].receipt["client_request_id"], "lost");
        assert_eq!(
            rows[0].placement,
            InputPlacement::At("2026-12-16 21:04:00.385609".into())
        );
    }

    #[test]
    fn a_refused_steer_and_a_plain_cancel_are_not_rows() {
        let rows = input_rows(&[
            receipt(
                "steer",
                json!({"intent": "steer", "status": "failed", "last_error_code": "turn_ended"}),
            ),
            receipt(
                "steer-raw",
                json!({"intent": "steer", "status": "failed", "last_error": "turn_ended: the turn ended"}),
            ),
            receipt("cancelled", json!({"status": "cancelled"})),
            receipt(
                "cancelled-error",
                json!({"status": "cancelled", "last_error": "machine_unreachable: gone"}),
            ),
        ]);
        let crids: Vec<_> = rows
            .iter()
            .map(|r| r.receipt["client_request_id"].clone())
            .collect();
        assert_eq!(crids, vec![json!("cancelled-error")]);
        assert_eq!(rows[0].placement, InputPlacement::Tail);
    }

    #[test]
    fn waiting_inputs_stand_at_the_tail() {
        let rows = input_rows(&[
            receipt(
                "queued",
                json!({"status": "queued", "turn": {"state": "queued"}}),
            ),
            receipt(
                "failed",
                json!({"status": "failed", "last_error": "delivery_unknown"}),
            ),
            receipt(
                "steer",
                json!({"intent": "steer", "status": "delivering", "turn": {"state": "active"}}),
            ),
            receipt("helm", json!({"status": "delivering"})),
        ]);
        assert!(rows.iter().all(|r| r.placement == InputPlacement::Tail));
    }

    #[test]
    fn a_running_turn_stands_where_it_started_and_a_wake_where_it_came() {
        let rows = input_rows(&[
            receipt(
                "follow-up",
                json!({"status": "delivering", "created_at": "2026-12-16T21:00:00Z",
                       "turn": {"state": "active", "started_at": "2026-12-16T21:02:00Z"}}),
            ),
            receipt(
                "wake",
                json!({"origin": "wake", "created_at": "2026-12-16T21:04:00Z"}),
            ),
        ]);
        assert_eq!(
            rows[0].placement,
            InputPlacement::At("2026-12-16 21:02:00.000000".into())
        );
        assert_eq!(
            rows[1].placement,
            InputPlacement::At("2026-12-16 21:04:00.000000".into())
        );
    }

    #[test]
    fn a_steer_waits_at_the_tail_until_the_agent_reads_it() {
        let steer = |extra: Value| {
            let mut fields = json!({"intent": "steer"});
            for (k, v) in extra.as_object().unwrap() {
                fields[k] = v.clone();
            }
            receipt("steer", fields)
        };
        // Delivered is not read, whoever sent it and whatever committed since.
        for origin in ["user", "automation"] {
            let waiting = steer(json!({"delivery": "waiting_for_agent", "origin": origin}));
            let rows = input_rows(std::slice::from_ref(&waiting));
            assert_eq!(rows[0].placement, InputPlacement::Tail, "{origin}");
            assert!(input_may_move(&waiting), "{origin}");
            let page = splice_input_rows(
                vec![row(1), row(2), row(3)],
                &rows,
                &[],
                SID,
                PageEdges::of("tail", None, false),
            );
            assert_eq!(ids(&page), ["e1", "e2", "e3", "in:steer"], "{origin}");
        }
        // Read: its transcript row is its place.
        assert!(input_rows(&[steer(json!({"durable_event_id": "e4", "delivery": "delivered"}))]).is_empty());
        // Its turn ended with no such row: it stands where the turn ended.
        let unread = steer(json!({"delivery": "unread", "steer_closed_at": "2026-12-16T21:09:00Z"}));
        assert_eq!(
            input_rows(std::slice::from_ref(&unread))[0].placement,
            InputPlacement::At("2026-12-16 21:09:00.000000".into())
        );
        assert!(!input_may_move(&unread));
    }

    #[test]
    fn an_input_stands_after_the_newest_row_committed_before_it() {
        let rows = input_rows(&[
            receipt("a", json!({"created_at": "2026-12-16T21:00:00Z"})),
            receipt("b", json!({"created_at": "2026-12-16T21:00:01Z"})),
            receipt("q", json!({"status": "queued"})),
        ]);
        assert_eq!(input_anchor_requests(&rows).len(), 2);
        let items = vec![row(1), row(2), row(3)];
        let tail_page = PageEdges::of("tail", None, true);
        let out = splice_input_rows(items, &rows, &[key_json(2), key_json(2)], SID, tail_page);
        assert_eq!(ids(&out), ["e1", "e2", "in:a", "in:b", "e3", "in:q"]);
        assert_eq!(out[2]["placement"], "anchored");
        assert_eq!(out[5]["placement"], "tail");
        assert_eq!(out[2]["session_id"], SID);
    }

    #[test]
    fn only_the_page_that_holds_the_anchor_holds_the_input() {
        let rows = input_rows(&[
            receipt("old", json!({"created_at": "2026-12-16T20:00:00Z"})),
            receipt("new", json!({"created_at": "2026-12-16T21:00:00Z"})),
            receipt("q", json!({"status": "queued"})),
        ]);
        let anchors = [key_json(1), key_json(9)];
        // An older page (reached with a cursor) holds rows 4..6: neither anchor
        // is inside it, rows remain on both sides, and tail inputs stay off it.
        let older = PageEdges::of("tail", Some(key(7)), true);
        let out = splice_input_rows(vec![row(4), row(5), row(6)], &rows, &anchors, SID, older);
        assert_eq!(ids(&out), ["e4", "e5", "e6"]);
        // The newest page holds the input anchored past its last row.
        let newest = PageEdges::of("tail", None, true);
        let out = splice_input_rows(vec![row(7), row(8)], &rows, &anchors, SID, newest);
        assert_eq!(ids(&out), ["e7", "e8", "in:new", "in:q"]);
        // The oldest page holds the input anchored at its first row.
        let oldest = PageEdges::of("start", None, true);
        let out = splice_input_rows(vec![row(1), row(2)], &rows, &anchors, SID, oldest);
        assert_eq!(ids(&out), ["e1", "in:old", "e2"]);
    }

    #[test]
    fn an_input_before_any_transcript_row_opens_the_session() {
        let rows = input_rows(&[receipt("first", json!({}))]);
        let out = splice_input_rows(
            vec![row(1)],
            &rows,
            &[Value::Null],
            SID,
            PageEdges::of("tail", None, false),
        );
        assert_eq!(ids(&out), ["in:first", "e1"]);
        // A session with no transcript yet: its only page holds the input.
        let out = splice_input_rows(
            Vec::new(),
            &rows,
            &[Value::Null],
            SID,
            PageEdges::of("tail", None, false),
        );
        assert_eq!(ids(&out), ["in:first"]);
    }

    #[test]
    fn rows_without_a_cursor_never_decide_the_place() {
        let rows = input_rows(&[receipt("a", json!({}))]);
        let sleep = json!({"kind": "event", "event": {"id": "sleep:1", "cursor": null}});
        let out = splice_input_rows(
            vec![row(1), sleep, row(2)],
            &rows,
            &[key_json(1)],
            SID,
            PageEdges::of("tail", None, false),
        );
        assert_eq!(ids(&out), ["e1", "sleep:1", "in:a", "e2"]);
    }
    #[test]
    fn an_input_after_every_row_stands_only_on_the_newest_page() {
        let rows = input_rows(&[receipt("wake:1", json!({"origin": "wake"}))]);
        let after = [json!(ANCHOR_AFTER_ALL)];
        let items = || vec![row(1), row(2)];
        let newest = PageEdges {
            newest: true,
            oldest: false,
            ..Default::default()
        };
        let middle = PageEdges {
            newest: false,
            oldest: false,
            ..Default::default()
        };
        assert_eq!(
            ids(&splice_input_rows(items(), &rows, &after, SID, newest)),
            ["e1", "e2", "in:wake:1"]
        );
        assert_eq!(
            ids(&splice_input_rows(items(), &rows, &after, SID, middle)),
            ["e1", "e2"]
        );
    }

    #[test]
    fn a_page_with_no_rows_holds_only_the_inputs_on_its_side_of_the_cursor() {
        let rows = input_rows(&[
            receipt("old", json!({})),
            receipt("at-cursor", json!({})),
            receipt("before-all", json!({})),
        ]);
        let anchors = [key_json(1), key_json(9), Value::Null];
        // Read forward from the last row, position 9: nothing newer.
        let forward = PageEdges::of("start", Some(key(9)), false);
        assert_eq!(
            ids(&splice_input_rows(Vec::new(), &rows, &anchors, SID, forward)),
            ["in:at-cursor"]
        );
        // Read back from the first row, position 1: nothing older.
        let backward = PageEdges::of("tail", Some(key(1)), false);
        assert_eq!(
            ids(&splice_input_rows(Vec::new(), &rows, &anchors, SID, backward)),
            ["in:before-all"]
        );
        // A session with no rows holds them all.
        let empty = PageEdges::of("tail", None, false);
        assert_eq!(
            ids(&splice_input_rows(Vec::new(), &rows, &anchors, SID, empty)).len(),
            3
        );
    }

    #[test]
    fn a_long_session_serves_every_anchored_input() {
        let receipts: Vec<Value> = (0..5000)
            .map(|i| receipt(&format!("wake:{i}"), json!({"origin": "wake"})))
            .chain([receipt("web-queued", json!({"status": "queued"}))])
            .collect();
        let rows = input_rows(&receipts);
        assert_eq!(rows.len(), 5001);
        assert_eq!(input_anchor_requests(&rows).len(), 5000);
        assert_eq!(rows[0].receipt["client_request_id"], "wake:0");
        assert_eq!(rows.last().unwrap().placement, InputPlacement::Tail);
    }
    #[test]
    fn a_tail_delta_cannot_carry_a_changing_input_it_does_not_hold() {
        let rows = input_rows(&[
            receipt(
                "running",
                json!({"status": "delivering", "turn": {"state": "active",
                       "started_at": "2026-12-16T21:02:00Z"}}),
            ),
            receipt("settled", json!({})),
            receipt(
                "wake:1",
                json!({"origin": "wake",
                       "turn": {"state": "active", "started_at": "2026-12-16T21:03:00Z"}}),
            ),
        ]);
        let anchors = [json!(key_json(1)), json!(key_json(1)), json!(key_json(1))];
        let edges = PageEdges {
            newest: true,
            oldest: false,
            ..Default::default()
        };
        // Anchored before the page: only the running send can still change.
        let page = splice_input_rows(vec![row(2), row(3)], &rows, &anchors, SID, edges.clone());
        assert_eq!(ids(&page), ["e2", "e3"]);
        assert_eq!(changing_inputs_off_page(&rows, &page), 1);
        // On the page that holds it, nothing is missing.
        let page = splice_input_rows(vec![row(1), row(2)], &rows, &anchors, SID, edges.clone());
        assert_eq!(changing_inputs_off_page(&rows, &page), 0);
    }

    #[test]
    fn an_input_at_a_cursor_row_stands_on_the_page_read_from_it() {
        let rows = input_rows(&[receipt("after-2", json!({}))]);
        let at_two = [key_json(2)];
        // A client holding rows ..2 reads forward from row 2 and replaces what
        // it held after row 2: the input after row 2 comes with that read.
        let forward = PageEdges::of("start", Some(key(2)), false);
        let out = splice_input_rows(vec![row(3), row(4)], &rows, &at_two, SID, forward.clone());
        assert_eq!(ids(&out), ["in:after-2", "e3", "e4"]);
        // Even when nothing new was written after row 2.
        let out = splice_input_rows(Vec::new(), &rows, &at_two, SID, forward.clone());
        assert_eq!(ids(&out), ["in:after-2"]);
        // A backward read before row 7 holds rows 4 and 5; an input after a
        // row it does not show (row 6) still closes it, and no other page.
        let at_six = [key_json(6)];
        let older = PageEdges::of("tail", Some(key(7)), true);
        let out = splice_input_rows(vec![row(4), row(5)], &rows, &at_six, SID, older.clone());
        assert_eq!(ids(&out), ["e4", "e5", "in:after-2"]);
        let newest = PageEdges::of("tail", None, true);
        let out = splice_input_rows(vec![row(7), row(8)], &rows, &at_six, SID, newest);
        assert_eq!(ids(&out), ["e7", "e8"]);
    }

    #[test]
    fn a_wake_moves_until_its_turn_starts() {
        let waiting = receipt(
            "wake:1",
            json!({"origin": "wake", "turn": {"state": "queued"}}),
        );
        let started = receipt(
            "wake:2",
            json!({"origin": "wake", "turn": {"state": "active", "started_at": "2026-12-16T21:02:00Z"}}),
        );
        assert!(input_may_move(&waiting));
        assert!(!input_may_move(&started));
        assert!(input_may_move(&receipt(
            "sending",
            json!({"status": "delivering"})
        )));
        assert!(!input_may_move(&receipt("settled", json!({}))));
    }
}
