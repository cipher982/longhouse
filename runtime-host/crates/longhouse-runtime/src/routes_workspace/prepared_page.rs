//! The mobile opener and web projection share prepared lite transcript pages.
//! Session chrome, permissions and read watermarks are always resolved live.
use std::collections::VecDeque;
use std::sync::Arc;

use axum::response::Response;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::detail::{requested_input_rows, with_input_rows};
use super::projection::ResolvedSession;
use super::render_cache::read_storage_v2_events_page_with_inputs;
use crate::transcript_render::{
    build_projection_value, changing_inputs_off_page, input_anchor_requests, lite_projection,
    project_last_turn, project_page_items,
    served_event_id, RenderPageResult, DETAIL_LITE,
};
use crate::AppState;

// 32 pages x 256 KiB = at most 8 MiB of encoded rows per tenant. Keep the
// bytes, not trees of allocated JSON values. Old revisions drop out on use.
type Key = [u8; 32];
#[derive(Default)]
pub(super) struct PreparedPages(Mutex<VecDeque<(Key, Arc<[u8]>)>>);

impl PreparedPages {
    fn get(&self, key: Key) -> Option<PreparedPage> {
        let bytes = {
            let mut pages = self.0.lock();
            let at = pages.iter().position(|(k, _)| k == &key)?;
            let entry = pages.remove(at)?;
            let bytes = Arc::clone(&entry.1);
            pages.push_front(entry);
            bytes
        };
        serde_json::from_slice(&bytes).ok()
    }

    fn put(&self, key: Key, page: &PreparedPage) {
        let Ok(bytes) = serde_json::to_vec(page) else {
            return;
        };
        if bytes.len() > 256 * 1024 {
            return;
        }
        let mut pages = self.0.lock();
        pages.retain(|(k, _)| k != &key);
        pages.push_front((key, bytes.into()));
        pages.truncate(32);
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct PreparedPage {
    pub projection: Value,
    #[serde(skip)]
    pub reused: bool,
    pub last_turn: Option<Value>,
    pub snapshot_event_id: Option<String>,
    pub latest_event_id: Option<String>,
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
    if page.events.len() <= count {
        return;
    }
    page.events.drain(..page.events.len() - count);
    page.has_more = true;
    page.next_cursor = page.events[0]["cursor"].as_str().map(str::to_owned);
}

pub(super) struct PageRequest<'a> {
    pub anchor: &'a str,
    pub cursor: Option<&'a str>,
    pub limit: usize,
    pub branch: &'a str,
    pub detail: &'a str,
    pub adaptive: bool,
    /// Serve Longhouse inputs as transcript rows (`inputs=rows`, `input_rows`).
    pub inputs: bool,
}

impl PageRequest<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read(
        &self,
        state: &AppState,
        owner_id: i64,
        id: Uuid,
        resolved: &ResolvedSession,
        storage: Option<&Value>,
        facts: &[Value],
        media: &[Value],
        sleeps: &[(DateTime<Utc>, DateTime<Utc>)],
        receipts: &[Value],
    ) -> Result<PreparedPage, Response> {
        let catalog = &resolved.legacy_facts["catalog"];
        let provider = catalog["provider"].as_str();
        let closed = resolved.session_state.disposition.state == "closed";
        let machine = catalog["device_name"]
            .as_str()
            .or_else(|| catalog["device_id"].as_str());
        let root = catalog["thread_root_session_id"]
            .as_str()
            .unwrap_or(&resolved.effective_session_id);
        let revision = resolved.session_state.transcript.transcript_revision;
        let lite = self.detail == DETAIL_LITE;
        // The revision covers render writes and repairs. Receipts, sleeps,
        // facts and attachment availability can change independently. Rows
        // contain content-addressed paths. Access to the bytes is checked
        // separately on every request to the media route. The recent input
        // list stands in for the page's send origins, which are read after
        // the page: a send is linked to its row, or changes state, only while
        // that list still holds it, and it changes again when the send ages
        // out, so a cached page never keeps an origin that moved.
        let key = storage.and_then(|s| {
            let session = &s["session"];
            let generation = session["current_render_generation"].as_str()?;
            let rev = crate::http_util::i64_field(session, "transcript_revision")?;
            if !lite || rev != revision || rev <= 0 {
                return None;
            }
            let inputs = (
                (
                    owner_id,
                    id.as_bytes(),
                    generation,
                    revision,
                    root,
                    provider,
                    machine,
                    closed,
                ),
                (
                    self.anchor,
                    self.cursor,
                    self.limit,
                    self.branch,
                    self.adaptive,
                    self.inputs,
                ),
                facts,
                media,
                sleeps,
                receipts,
            );
            Some(<[u8; 32]>::from(Sha256::digest(
                serde_json::to_vec(&inputs).ok()?,
            )))
        });
        let cache = &state.render_object_cache.pages;
        if let Some(mut hit) = key.and_then(|k| cache.get(k)) {
            hit.reused = true;
            return Ok(hit);
        }

        let rows = requested_input_rows(self.inputs.then_some("rows"), receipts);
        let anchor_requests = rows
            .as_deref()
            .map(input_anchor_requests)
            .unwrap_or_default();
        let loaded = read_storage_v2_events_page_with_inputs(
            state,
            id,
            owner_id,
            self.cursor,
            self.anchor,
            self.limit,
            self.branch,
            &anchor_requests,
        )
        .await?;
        let input_anchors = loaded.input_anchors;
        let mut page = loaded.page;
        let Some(origins) = crate::routes_session_chat::input_origins_for_events(
            state,
            &resolved.effective_session_id,
            owner_id,
            &page.events,
        )
        .await
        else {
            return Err(super::projection::input_origins_unavailable());
        };
        let prepare = |page: &RenderPageResult| {
            let (mut items, ends) = project_page_items(
                id,
                provider,
                closed,
                false,
                Some(page),
                self.anchor,
                self.cursor,
                facts,
                media,
                sleeps,
                machine,
                &origins,
            );
            super::detail::insert_machine_change(&mut items, &resolved.legacy_facts);
            let items = with_input_rows(
                items,
                rows.as_deref(),
                &input_anchors,
                id,
                self.anchor,
                self.cursor,
                page.has_more,
            );
            let changing_elsewhere = rows
                .as_deref()
                .map(|rows| changing_inputs_off_page(rows, &items));
            let full = build_projection_value(
                id,
                self.branch,
                self.anchor,
                self.cursor,
                Some(page),
                items,
                root,
                &resolved.effective_session_id,
                Some(revision),
            );
            let mut projection = if lite { lite_projection(&full) } else { full };
            if let Some(n) = changing_elsewhere {
                projection["changing_inputs_off_page"] = n.into();
            }
            PreparedPage {
                reused: false,
                projection,
                last_turn: project_last_turn(facts, &ends),
                snapshot_event_id: page
                    .events
                    .first()
                    .map(served_event_id)
                    .filter(|s| !s.is_empty()),
                latest_event_id: page
                    .events
                    .last()
                    .map(served_event_id)
                    .filter(|s| !s.is_empty()),
            }
        };
        if self.adaptive {
            let count = opening_count(&page.events);
            keep_newest(&mut page, count);
        }
        let mut ready = prepare(&page);
        // Budget only the extra history. Always deliver the baseline window
        // intact, including a single large user message. Reproject on a cut
        // so notices, tool outcomes and the exclusive cursor agree.
        if self.adaptive
            && page.events.len() > 50
            && serde_json::to_vec(&ready.projection).is_ok_and(|v| v.len() > 192 * 1024)
        {
            keep_newest(&mut page, 50);
            ready = prepare(&page);
        }
        if let Some(key) = key {
            if Some(page.generation_id.as_str())
                == storage.and_then(|s| s.pointer("/session/current_render_generation")?.as_str())
            {
                cache.put(key, &ready);
            }
        }
        Ok(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            events,
            total: 200,
            has_more: false,
            next_cursor: None,
            abandoned_events: 0,
        };
        keep_newest(&mut page, 82);
        assert_eq!(page.next_cursor.as_deref(), Some("118"));
        assert!(page.has_more);
        assert_eq!(page.events.len(), 82);
        assert_eq!(
            opening_count(&vec![json!({"role":"user","content_text":"a"}); 200]),
            50
        );
    }
}
