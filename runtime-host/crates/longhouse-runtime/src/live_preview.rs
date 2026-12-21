//! Live transcript preview fan-out and snapshot projection.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::runtime_events::{candidate_should_replace, with_call_text};
use longhouse_catalog_core::time::{format_python_utc_iso, parse_sqlite_utc};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::broadcast;

const PREVIEW_CHANNEL_CAPACITY: usize = 2048;
const PARTIAL_PREVIEW_FRESHNESS_SECONDS: i64 = 2 * 60;
const COMPLETE_PREVIEW_FRESHNESS_SECONDS: i64 = 10 * 60;
const MAX_PUBLISHED_PREVIEW_HEADS: usize = 16384;
const SAME_START_CHARS: usize = 64;
const LONG_TEXT_CHARS: usize = 1000;

#[derive(Debug, Clone)]
pub struct PreviewEvent {
    pub owner_id: i64,
    pub session_id: String,
    pub provider: Option<String>,
    pub source: Option<String>,
    pub seq: i64,
    pub transcript_preview: Value,
    pub published_at_ms: i64,
}

#[derive(Debug, Clone)]
struct PublishedPreviewHead {
    turn_key: String,
    seq: Option<i64>,
    observed_at: DateTime<Utc>,
    observation_id: String,
}

#[derive(Debug, Clone)]
struct PreviewPublicationMeta {
    session_id: String,
    turn_key: String,
    seq: Option<i64>,
    observed_at: DateTime<Utc>,
    observation_id: String,
    lane: String,
    text: String,
}

/// The live fast path fans a preview out before catalogd applies the batch, so
/// it must not queue behind the single catalog writer. Instead each hub keeps the
/// head it last published per session and lane (reply, thinking, each tool or
/// subagent call) and publishes only what the projection's own acceptance rule
/// (`candidate_should_replace`) would take against that head: the same
/// observation never shows twice and a straggler never rewinds the client. The
/// heads are process-local; a restart starts a new `stream_epoch`, clients
/// refetch, and at most one preview repeats. Known limit: an equal timestamp
/// across different items passes the gate, so two items minted in the same
/// microsecond look like a replay. Engine timestamps are per event, so only test
/// fixtures hit this.
#[derive(Debug)]
pub struct LivePreviewHub {
    tx: broadcast::Sender<PreviewEvent>,
    heads: Mutex<HashMap<String, PublishedPreviewHead>>,
}

fn continues_text(held: &str, text: &str) -> bool {
    let held = held.trim();
    let text = text.trim();
    if held.is_empty() {
        return true;
    }
    let head: String = held.chars().take(SAME_START_CHARS).collect();
    if text.starts_with(&head) {
        return true;
    }
    if held.chars().count() >= LONG_TEXT_CHARS {
        let tail: String = {
            let chars: Vec<char> = held.chars().collect();
            chars[chars.len().saturating_sub(200)..].iter().collect()
        };
        return text.contains(&tail);
    }
    false
}

fn publication_meta(item: &Value) -> Option<PreviewPublicationMeta> {
    let session_id = item.get("session_id")?.as_str()?.to_string();
    let turn_key = item.get("turn_key")?.as_str()?.to_string();
    let observation_id = item.get("last_observation_id")?.as_str()?.to_string();
    let preview = item.get("transcript_preview")?;
    let observed_at = preview
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_utc)?;
    let kind = preview
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("reply")
        .to_string();
    let tool_call_id = preview
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let lane = if kind == "reply" || kind == "thinking" {
        kind.clone()
    } else {
        format!(
            "call:{}",
            tool_call_id.as_deref().unwrap_or(turn_key.as_str())
        )
    };
    let text = preview
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(PreviewPublicationMeta {
        session_id,
        turn_key,
        seq: item.get("seq").and_then(Value::as_i64),
        observed_at,
        observation_id,
        lane,
        text,
    })
}

impl Default for LivePreviewHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LivePreviewHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(PREVIEW_CHANNEL_CAPACITY);
        Self {
            tx,
            heads: Mutex::new(HashMap::new()),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PreviewEvent> {
        self.tx.subscribe()
    }

    pub fn publish(&self, event: PreviewEvent) {
        let _ = self.tx.send(event);
    }

    /// Filter one applied runtime batch to what subscribers have not seen and
    /// publish it in observed-time order. One head per session and lane keeps a
    /// replay or straggler from rewinding reply text, thinking, or a tool call.
    /// Order is per lane, not per session: one head per session dropped frames when a batch
    /// held a tool start and a reply snapshot (each item counts its own `seq` from 1), or when
    /// a reply post arrived after a call post stamped earlier. A resent post republishes nothing.
    /// The hub does not replay previews to a first connection: a frame published before a
    /// client subscribes is gone for it, and it sees a tool or subagent start only when the
    /// durable row lands (1 to 2 s for Codex Helm).
    pub fn publish_batch(&self, owner_id: i64, previews: Vec<Value>) -> Vec<Value> {
        let mut latest: Vec<((String, String), (Value, PreviewPublicationMeta))> = Vec::new();
        let mut block_seq = 0usize;
        for item in previews {
            let Some(meta) = publication_meta(&item) else {
                continue;
            };
            let key = (meta.session_id.clone(), meta.lane.clone());
            if let Some(index) = latest.iter().position(|(k, _)| k == &key) {
                let existing = &latest[index].1 .1;
                if matches!(meta.lane.as_str(), "reply" | "thinking")
                    && !continues_text(&existing.text, &meta.text)
                {
                    let old = latest.remove(index);
                    block_seq += 1;
                    let old_key = (
                        old.0 .0.clone(),
                        format!("{}#{block_seq}", old.0 .1),
                    );
                    latest.push((old_key, old.1));
                    latest.push((key, (item, meta)));
                } else if candidate_should_replace(
                    &meta.turn_key,
                    meta.seq,
                    meta.observed_at,
                    &existing.turn_key,
                    existing.seq,
                    existing.observed_at,
                ) {
                    latest[index].1 = (item, meta);
                }
            } else {
                latest.push((key, (item, meta)));
            }
        }
        latest.sort_by_key(|(_, (_, meta))| meta.observed_at);

        let mut heads = self
            .heads
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut admitted = Vec::new();
        for (_, (item, meta)) in latest {
            let head_key = format!("{}\x1f{}", meta.session_id, meta.lane);
            if let Some(head) = heads.get(&head_key) {
                if head.observation_id == meta.observation_id {
                    continue;
                }
                if !candidate_should_replace(
                    &meta.turn_key,
                    meta.seq,
                    meta.observed_at,
                    &head.turn_key,
                    head.seq,
                    head.observed_at,
                ) {
                    continue;
                }
            }
            heads.insert(
                head_key,
                PublishedPreviewHead {
                    turn_key: meta.turn_key,
                    seq: meta.seq,
                    observed_at: meta.observed_at,
                    observation_id: meta.observation_id,
                },
            );
            if heads.len() > MAX_PUBLISHED_PREVIEW_HEADS {
                if let Some(oldest) = heads.keys().next().cloned() {
                    heads.remove(&oldest);
                }
            }
            let Some(session_id) = item
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let seq = item.get("seq").and_then(Value::as_i64).unwrap_or(0);
            let transcript_preview = item
                .get("transcript_preview")
                .cloned()
                .unwrap_or(Value::Null);
            let _ = self.tx.send(PreviewEvent {
                owner_id,
                session_id,
                provider: item
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                source: item
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                seq,
                transcript_preview,
                published_at_ms: Utc::now().timestamp_millis(),
            });
            admitted.push(item);
        }
        admitted
    }
}

/// Parse `preview_kinds` query parameter into the accepted set beyond the default
/// reply/tool/subagent kinds.
///
/// Old clients must not get worse: thinking goes only to a stream that asks for it
/// (`preview_kinds=thinking`) and is never stored or returned by the polled API, so a client
/// that predates preview kinds can neither show thinking as the reply nor fail to decode it.
/// Tool and subagent frames keep the old tool-shaped fields; `kind` is an extra key.
#[derive(Debug, Clone, Default)]
pub struct PreviewKindFilter {
    extra: HashSet<String>,
}

impl PreviewKindFilter {
    pub fn parse(query: Option<&str>) -> Self {
        let extra = query
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        Self { extra }
    }

    pub fn allows_payload(&self, payload: &Value) -> bool {
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        match kind.as_deref() {
            None | Some("reply") | Some("tool") | Some("subagent") => true,
            Some(other) => self.extra.contains(other),
        }
    }

}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| parse_sqlite_utc(raw))
}

fn normalize_utc_iso(raw: &str) -> String {
    match parse_rfc3339_utc(raw) {
        Some(dt) => format_python_utc_iso(dt).replace("+00:00", "Z"),
        None => raw.to_string(),
    }
}

fn bool_field(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on"
        ),
        _ => false,
    }
}

fn str_field(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Build the public `transcript_preview` object from a session's live-preview fact row.
/// Returns `None` when the row is absent, superseded, stale, or carries no text.
/// The kind is the one stored with the row, which is the kind the live frame carried.
pub fn transcript_preview_from_facts(
    facts: &Value,
    durable_activity_at: Option<&str>,
    now: DateTime<Utc>,
) -> Option<Value> {
    let row = facts.get("live_preview")?.as_object()?;
    if row
        .get("superseded_at")
        .is_some_and(|v| !v.is_null())
    {
        return None;
    }
    let text = str_field(row.get("preview_text"))?.to_string();
    let observed_raw = str_field(row.get("preview_observed_at"));
    let observed_at = observed_raw.and_then(parse_rfc3339_utc);
    let event_origin = str_field(row.get("event_origin")).unwrap_or("live_provisional");
    let provisional_complete = bool_field(row.get("provisional_complete"));
    let max_age = if provisional_complete {
        Duration::seconds(COMPLETE_PREVIEW_FRESHNESS_SECONDS)
    } else {
        Duration::seconds(PARTIAL_PREVIEW_FRESHNESS_SECONDS)
    };
    let mut is_stale = false;
    let mut stale_reason: Option<&str> = None;
    match observed_at {
        None => {
            is_stale = true;
            stale_reason = Some("missing_preview_timestamp");
        }
        Some(preview_at) => {
            if let Some(durable_at) = durable_activity_at.and_then(parse_rfc3339_utc) {
                if durable_at > preview_at {
                    is_stale = true;
                    stale_reason = Some("superseded_by_durable");
                }
            }
            if !is_stale && event_origin == "live_provisional" && now - preview_at > max_age {
                is_stale = true;
                stale_reason = Some("freshness_window_expired");
            }
        }
    }
    if is_stale {
        return None;
    }
    let timestamp = observed_raw.map(normalize_utc_iso);
    let seq = row.get("seq").and_then(Value::as_i64);
    let event_id = seq.unwrap_or_else(|| {
        observed_at
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0)
    });
    let tool_name = str_field(row.get("tool_name")).map(str::to_string);
    let kind = str_field(row.get("kind"))?.to_string();
    let tool_input_json = match row.get("tool_input_json") {
        Some(Value::String(raw)) => serde_json::from_str(raw).unwrap_or(Value::Null),
        Some(other) if !other.is_null() => other.clone(),
        _ => Value::Null,
    };
    Some(with_call_text(json!({
        "event_id": event_id,
        "text": text,
        "role": str_field(row.get("preview_role")).unwrap_or("assistant"),
        "tool_name": tool_name,
        "tool_input_json": tool_input_json,
        "tool_output_text": row.get("tool_output_text").cloned().unwrap_or(Value::Null),
        "tool_call_id": row.get("tool_call_id").cloned().unwrap_or(Value::Null),
        "tool_call_state": row.get("tool_call_state").cloned().unwrap_or(Value::Null),
        "kind": kind,
        "event_origin": event_origin,
        "timestamp": timestamp,
        "is_provisional": event_origin == "live_provisional",
        "is_complete": provisional_complete,
        "content_cursor": row.get("provisional_cursor").cloned().unwrap_or(Value::Null),
        "is_stale": false,
        "stale_reason": stale_reason,
    })))
}

/// Stable signature for one preview payload; used to suppress duplicate frames.
pub fn preview_signature(payload: &Value) -> Option<String> {
    let obj = payload.as_object()?;
    Some(format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        obj.get("event_id"),
        obj.get("kind"),
        obj.get("text"),
        obj.get("timestamp"),
        obj.get("tool_name"),
        obj.get("tool_call_id"),
        obj.get("tool_call_state"),
        obj.get("is_complete"),
        obj.get("content_cursor"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn preview_item(
        session_id: &str,
        turn_key: &str,
        seq: Option<i64>,
        timestamp: &str,
        kind: &str,
        tool_call_id: Option<&str>,
        text: &str,
        observation_id: &str,
    ) -> Value {
        json!({
            "session_id": session_id,
            "provider": "codex",
            "source": "codex_bridge_live",
            "turn_key": turn_key,
            "last_observation_id": observation_id,
            "seq": seq,
            "age_ms": 1.0,
            "text_len": text.chars().count(),
            "complete": false,
            "transcript_preview": {
                "event_id": seq.unwrap_or(0),
                "text": text,
                "role": "assistant",
                "tool_name": if kind == "reply" || kind == "thinking" { Value::Null } else { json!("Bash") },
                "tool_input_json": Value::Null,
                "tool_output_text": Value::Null,
                "tool_call_id": tool_call_id,
                "tool_call_state": if tool_call_id.is_some() { json!("running") } else { Value::Null },
                "kind": kind,
                "event_origin": "live_provisional",
                "timestamp": timestamp,
                "is_provisional": true,
                "is_complete": false,
                "content_cursor": format!("{turn_key}:{}", seq.unwrap_or(0)),
                "is_stale": false,
                "stale_reason": Value::Null,
            }
        })
    }

    #[test]
    fn publish_batch_orders_lanes_dedupes_and_blocks_older_replays() {
        let hub = LivePreviewHub::new();
        let mut rx = hub.subscribe();
        let session = "11111111-1111-1111-1111-111111111111";
        let batch = vec![
            preview_item(
                session,
                "turn-1",
                Some(1),
                "2026-12-15T12:00:00Z",
                "tool",
                Some("call-1"),
                "running tool",
                "obs-tool",
            ),
            preview_item(
                session,
                "turn-1#thinking",
                Some(2),
                "2026-12-15T12:00:02Z",
                "thinking",
                None,
                "reasoning",
                "obs-thinking",
            ),
            preview_item(
                session,
                "turn-1",
                Some(2),
                "2026-12-15T12:00:01Z",
                "reply",
                None,
                "hello",
                "obs-reply-1",
            ),
            preview_item(
                session,
                "turn-1",
                Some(2),
                "2026-12-15T12:00:01Z",
                "reply",
                None,
                "hello",
                "obs-reply-1",
            ),
        ];

        let admitted = hub.publish_batch(1, batch);
        assert_eq!(admitted.len(), 3);
        let kinds: Vec<String> = admitted
            .iter()
            .map(|item| item["transcript_preview"]["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, vec!["tool", "reply", "thinking"]);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[1].transcript_preview["text"], json!("hello"));
        assert_eq!(events[2].transcript_preview["kind"], json!("thinking"));

        let replay = vec![
            preview_item(
                session,
                "turn-1",
                Some(2),
                "2026-12-15T12:00:01Z",
                "reply",
                None,
                "hello",
                "obs-reply-1",
            ),
            preview_item(
                session,
                "turn-0",
                Some(1),
                "2026-12-15T11:59:59Z",
                "reply",
                None,
                "older",
                "obs-reply-old",
            ),
        ];
        assert!(hub.publish_batch(1, replay).is_empty());
    }

    #[test]
    fn preview_kind_filter_hides_thinking_unless_requested() {
        let thinking = json!({"kind": "thinking"});
        assert!(!PreviewKindFilter::parse(None).allows_payload(&thinking));
        assert!(PreviewKindFilter::parse(Some("thinking")).allows_payload(&thinking));
        assert!(PreviewKindFilter::parse(None).allows_payload(&json!({"kind": "reply"})));
    }
}
