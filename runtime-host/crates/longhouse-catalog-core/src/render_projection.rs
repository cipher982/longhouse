#![forbid(unsafe_code)]

//! Pure domain rules for render-generation projection, order-key comparison,
//! turn-tail folding, semantic title reset, and projector selection (Slice 2b-W8k-a).
//!
//! Mirrors:
//! - `zerg.storage_v2.turn_state.{fold_turn_state, fold_turn_tails, encode_turn_json}`
//! - `zerg.storage_v2.tool_starts.{tool_start_batch, later_batch_closes}`
//! - `zerg.catalogd.store_mixins._storage_render.{_render_order_columns, _semantic_title_needs_reset}`
//! - `zerg.catalogd.store_mixins._common.{KNOWN_PROJECTORS, storage_projectors_for_provider}`

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::title::sanitize_title;

pub const MAX_OPEN_CALLS: usize = 64;
pub const RENDER_PREVIEW_MAX_BYTES: usize = 2_000;
pub const MAX_TURN_JSON_BYTES: usize = 32_768;
pub const SEMANTIC_PROJECTION_VERSION: i64 = 2;

pub const EMBEDDING_PROJECTOR_ID: &str = "embeddings-5090578d9565-256d-p3";
pub const SEMANTIC_PROJECTOR_ID: &str = "semantic-v2";
pub const KNOWN_PROJECTORS: &[&str] = &[SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID];

/// Mirrors `storage_projectors_for_provider`.
pub fn storage_projectors_for_provider(provider: Option<&str>) -> Vec<&'static str> {
    if provider
        .map(|s| s.trim().eq_ignore_ascii_case("claude"))
        .unwrap_or(false)
    {
        vec![SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID]
    } else {
        vec!["search-v2", EMBEDDING_PROJECTOR_ID]
    }
}

/// Decoded 7-element render order key tuple:
/// `(order_time_us, machine_id, provider, opaque_source_id, source_epoch, source_position, event_subordinal)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOrderColumns {
    pub order_time_us: i64,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: String,
    pub source_position: i64,
    pub event_subordinal: i64,
}

impl Ord for RenderOrderColumns {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order_time_us
            .cmp(&other.order_time_us)
            .then_with(|| self.machine_id.cmp(&other.machine_id))
            .then_with(|| self.provider.cmp(&other.provider))
            .then_with(|| self.opaque_source_id.cmp(&other.opaque_source_id))
            .then_with(|| self.source_epoch.cmp(&other.source_epoch))
            .then_with(|| self.source_position.cmp(&other.source_position))
            .then_with(|| self.event_subordinal.cmp(&other.event_subordinal))
    }
}

impl PartialOrd for RenderOrderColumns {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn parse_render_order_key(raw: &str) -> Option<RenderOrderColumns> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let arr = val.as_array()?;
    if arr.len() != 7 {
        return None;
    }
    let order_time_us = arr[0].as_i64().filter(|_| !arr[0].is_boolean())?;
    let machine_id = arr[1].as_str()?.to_string();
    let provider = arr[2].as_str()?.to_string();
    let opaque_source_id = arr[3].as_str()?.to_string();
    let source_epoch = arr[4].as_str()?.to_string();
    let source_position = arr[5].as_i64().filter(|_| !arr[5].is_boolean())?;
    let event_subordinal = arr[6].as_i64().filter(|_| !arr[6].is_boolean())?;
    Some(RenderOrderColumns {
        order_time_us,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        source_position,
        event_subordinal,
    })
}

pub fn compare_order_key_json(left: &str, right: &str) -> Ordering {
    match (parse_render_order_key(left), parse_render_order_key(right)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => left.cmp(right),
    }
}

pub fn min_order_key<'a>(left: Option<&'a str>, right: Option<&'a str>) -> Option<&'a str> {
    match (left, right) {
        (None, r) => r,
        (l, None) => l,
        (Some(l), Some(r)) => {
            if compare_order_key_json(r, l) == Ordering::Less {
                Some(r)
            } else {
                Some(l)
            }
        }
    }
}

pub fn max_order_key<'a>(left: Option<&'a str>, right: Option<&'a str>) -> Option<&'a str> {
    match (left, right) {
        (None, r) => r,
        (l, None) => l,
        (Some(l), Some(r)) => {
            if compare_order_key_json(r, l) == Ordering::Greater {
                Some(r)
            } else {
                Some(l)
            }
        }
    }
}

/// Mirrors `hashlib.sha256(b"longhouse-render-source-set-v1\0" + b"".join(bytes.fromhex(v) for v in sorted(ids))).hexdigest()`.
pub fn compute_source_chain_hash(source_envelope_ids: &[String]) -> String {
    let mut sorted: Vec<&str> = source_envelope_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(b"longhouse-render-source-set-v1\0");
    for hex_str in sorted {
        let bytes = hex_str.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            let hi = (bytes[i] as char).to_digit(16);
            let lo = (bytes[i + 1] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                hasher.update([((h << 4) | l) as u8]);
            }
            i += 2;
        }
    }
    format!("{:x}", hasher.finalize())
}

fn split_batched_call_id(call_id: &str) -> Option<&str> {
    let idx = call_id.find('_')?;
    if idx == 0 || idx + 1 >= call_id.len() {
        return None;
    }
    if call_id[..idx].bytes().all(|b| b.is_ascii_digit()) {
        Some(&call_id[idx + 1..])
    } else {
        None
    }
}

/// Mirrors `zerg.storage_v2.tool_starts.later_batch_closes`.
pub fn later_batch_closes(open_call_id: &str, new_call_id: &str) -> bool {
    let (Some(b1), Some(b2)) = (
        split_batched_call_id(open_call_id),
        split_batched_call_id(new_call_id),
    ) else {
        return false;
    };
    b1 != b2
}

/// Fold a sealed render tail onto the session's turn state (`sessions.turn_state`).
///
/// The turn clock measures a wake: after a turn end, a provider notification that
/// wakes the model starts a new turn, so the fold starts it at the newest
/// notification before the model resumed (`lead_wake_at_us`, else the remembered
/// `wake_at_us`, else the resume time). Before this a wake counted as the
/// previous turn. A call is open when it belongs to the current turn, has no
/// result, and the model has not spoken since. This runs at seal time only; reads
/// serve the folded state (`turn` in the session state contract).
pub fn fold_turn_state(
    state: Option<&Map<String, Value>>,
    tail: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let previous_turn = state
        .and_then(|s| s.get("turn_at_us"))
        .cloned()
        .unwrap_or(Value::Null);
    let previous_open = state.and_then(|s| s.get("open")).and_then(Value::as_array);
    let previous_ended = state
        .and_then(|s| s.get("ended"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_wake = state
        .and_then(|s| s.get("wake_at_us"))
        .cloned()
        .unwrap_or(Value::Null);

    let Some(tail) = tail else {
        let mut out = Map::new();
        out.insert("turn_at_us".to_string(), previous_turn);
        out.insert("open".to_string(), Value::Null);
        return out;
    };

    let lead_wake = tail.get("lead_wake_at_us").cloned().unwrap_or(Value::Null);
    let resumed_at = tail.get("resumed_at_us").cloned().unwrap_or(Value::Null);
    let mut turn_at_us = previous_turn;
    if previous_ended && !resumed_at.is_null() {
        turn_at_us = if !lead_wake.is_null() {
            lead_wake.clone()
        } else if !previous_wake.is_null() {
            previous_wake.clone()
        } else {
            resumed_at
        };
    }
    if let Some(t) = tail.get("turn_at_us") {
        if !t.is_null() {
            turn_at_us = t.clone();
        }
    }

    let tail_ended = tail.get("ended").and_then(Value::as_bool);
    let ended = tail_ended.unwrap_or(previous_ended);
    let wake_at_us = if tail_ended.is_none() {
        if ended {
            if !lead_wake.is_null() {
                lead_wake
            } else {
                previous_wake
            }
        } else {
            Value::Null
        }
    } else if ended {
        tail.get("wake_at_us").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let tail_open: Vec<Value> = tail
        .get("open")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let cleared = tail
        .get("cleared")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let open_calls: Option<Vec<Value>> = if cleared {
        Some(tail_open)
    } else if let Some(prev) = previous_open {
        let closed: HashSet<String> = tail
            .get("closed")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut combined: Vec<Value> = prev
            .iter()
            .filter(|call| {
                let cid = call.get("id").and_then(Value::as_str).unwrap_or("");
                if closed.contains(cid) {
                    return false;
                }
                !tail_open.iter().any(|new_call| {
                    let nid = new_call.get("id").and_then(Value::as_str).unwrap_or("");
                    later_batch_closes(cid, nid)
                })
            })
            .cloned()
            .collect();
        combined.extend(tail_open);
        Some(combined)
    } else {
        None
    };

    let open_val = match open_calls {
        Some(mut v) => {
            if v.len() > MAX_OPEN_CALLS {
                let drop_n = v.len() - MAX_OPEN_CALLS;
                v.drain(0..drop_n);
            }
            Value::Array(v)
        }
        None => Value::Null,
    };

    let mut folded = Map::new();
    folded.insert("turn_at_us".to_string(), turn_at_us);
    folded.insert("open".to_string(), open_val);
    if ended {
        folded.insert("ended".to_string(), Value::Bool(true));
        if !wake_at_us.is_null() {
            folded.insert("wake_at_us".to_string(), wake_at_us);
        }
    }
    folded
}

/// Mirrors `zerg.storage_v2.turn_state.fold_turn_tails`.
pub fn fold_turn_tails(tails: &[Option<Map<String, Value>>]) -> Map<String, Value> {
    let mut state = Map::new();
    state.insert("turn_at_us".to_string(), Value::Null);
    state.insert("open".to_string(), Value::Array(Vec::new()));
    for tail in tails {
        state = fold_turn_state(Some(&state), tail.as_ref());
    }
    state
}

fn canonical_json_utf8_compact(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json_utf8_compact(&map[*k]));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_utf8_compact(item));
            }
            out.push(']');
            out
        }
        _ => serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Mirrors `zerg.storage_v2.turn_state.encode_turn_json`.
pub fn encode_turn_json(value: &Map<String, Value>) -> String {
    let val = Value::Object(value.clone());
    let encoded = canonical_json_utf8_compact(&val);
    if encoded.len() <= MAX_TURN_JSON_BYTES {
        return encoded;
    }
    let Some(open_arr) = value.get("open").and_then(Value::as_array) else {
        return encoded;
    };
    let mut calls: Vec<Value> = open_arr
        .iter()
        .enumerate()
        .map(|(idx, call)| {
            if idx == 0 {
                call.clone()
            } else if let Value::Object(mut m) = call.clone() {
                m.insert("intent".to_string(), Value::Null);
                Value::Object(m)
            } else {
                call.clone()
            }
        })
        .collect();
    loop {
        let mut copy = value.clone();
        copy.insert("open".to_string(), Value::Array(calls.clone()));
        let enc = canonical_json_utf8_compact(&Value::Object(copy));
        if enc.len() <= MAX_TURN_JSON_BYTES || calls.is_empty() {
            return enc;
        }
        if calls.len() > 1 {
            calls.remove(0);
        } else {
            calls.clear();
        }
    }
}

/// Mirrors `zerg.catalogd.store_mixins._storage_render._semantic_title_needs_reset`.
pub fn semantic_title_needs_reset(
    old_first_preview: Option<&str>,
    old_summary_title: Option<&str>,
    old_anchor_title: Option<&str>,
    new_first_preview: Option<&str>,
) -> bool {
    let old_first = old_first_preview.unwrap_or("").trim();
    let new_first = new_first_preview.unwrap_or("").trim();
    if old_first.is_empty() || old_first == new_first {
        return false;
    }
    let old_fallback = sanitize_title(Some(old_first), 6);
    let lowered = old_first.to_ascii_lowercase();
    let old_first_was_control = [
        "<local-command-caveat>",
        "<local-command-stdout>",
        "<command-name>",
        "<command-message>",
        "<command-args>",
    ]
    .iter()
    .any(|m| lowered.contains(m));
    if new_first.is_empty() {
        return !old_summary_title.unwrap_or("").trim().is_empty()
            || !old_anchor_title.unwrap_or("").trim().is_empty();
    }
    if let Some(ref fb) = old_fallback {
        if old_summary_title.unwrap_or("").trim() == fb.as_str() {
            return true;
        }
        if old_anchor_title.unwrap_or("").trim() == fb.as_str() {
            return true;
        }
    }
    old_first_was_control
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_order_key_comparison_and_source_chain_hash() {
        let k1 = r#"[100,"m1","claude","src","ep1",1,0]"#;
        let k2 = r#"[200,"m1","claude","src","ep1",1,0]"#;
        assert_eq!(min_order_key(Some(k2), Some(k1)), Some(k1));
        assert_eq!(max_order_key(Some(k1), Some(k2)), Some(k2));

        let h1 = compute_source_chain_hash(&["aa".repeat(32), "bb".repeat(32)]);
        let h2 = compute_source_chain_hash(&["bb".repeat(32), "aa".repeat(32)]);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn test_fold_turn_tails_and_later_batch_closes() {
        assert!(later_batch_closes("1_batchA", "2_batchB"));
        assert!(!later_batch_closes("1_batchA", "2_batchA"));
        assert!(!later_batch_closes("call_1", "call_2"));

        let t1: Map<String, Value> = serde_json::from_value(json!({
            "turn_at_us": 1000,
            "cleared": true,
            "open": [{"id": "1_b1", "tool": "Bash", "at_us": 1005, "intent": null}],
            "closed": []
        }))
        .unwrap();
        let t2: Map<String, Value> = serde_json::from_value(json!({
            "turn_at_us": null,
            "cleared": false,
            "open": [{"id": "2_b2", "tool": "Read", "at_us": 1010, "intent": null}],
            "closed": []
        }))
        .unwrap();
        let folded = fold_turn_tails(&[Some(t1), Some(t2)]);
        assert_eq!(folded["turn_at_us"], 1000);
        let open = folded["open"].as_array().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["id"], "2_b2");
    }

    #[test]
    fn test_semantic_title_needs_reset() {
        assert!(semantic_title_needs_reset(
            Some("<command-name>/clear</command-name>"),
            Some("Clear"),
            None,
            Some("Fix bug")
        ));
        assert!(!semantic_title_needs_reset(
            Some("Fix bug"),
            Some("Fix bug"),
            None,
            Some("Fix bug")
        ));
    }
}
