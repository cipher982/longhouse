//! Pure Functional Core for recall reference codec, snippet bounding,
//! and serialized byte-ceiling enforcement for `GET /api/agents/recall/context`.
//!
//! Zero SQLite, zero Tokio, zero filesystem or network I/O.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const RECALL_SEARCH_SNIPPET_BYTES: usize = 320;
pub const RECALL_CONTEXT_TOTAL_BYTES: usize = 8 * 1024;
pub const RECALL_CONTEXT_MAX_TURN_BYTES: usize = 4_000;
pub const RECALL_SERIALIZED_RESPONSE_BYTES: usize = 12 * 1024;
pub const RECALL_REF_PREFIX: &str = "rr1_";
pub const RECALL_SNIPPET_TRUNCATION_MARKER: &str = " \u{2026}[truncated]";
pub const WORKLOG_DAY_V2_SOURCE: &str = "longhouse-worklog-search-v2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallRef {
    pub session_id: String,
    pub generation_id: String,
    pub search_event_id: Option<i64>,
    pub start_order_time_us: Option<i64>,
}

/// Encode a recall result reference (`rr1_<base64url>`).
pub fn encode_recall_ref(
    session_id: &str,
    generation_id: &str,
    search_event_id: Option<i64>,
    start_order_time_us: Option<i64>,
) -> Result<String, &'static str> {
    let s_uuid = Uuid::parse_str(session_id).map_err(|_| "invalid session_id")?;
    let g_uuid = Uuid::parse_str(generation_id).map_err(|_| "invalid generation_id")?;
    let (kind, locator) = match (search_event_id, start_order_time_us) {
        (Some(id), _) if id > 0 => (0u8, id as u64),
        (None, Some(us)) if us > 0 => (1u8, us as u64),
        _ => return Err("invalid recall reference locator"),
    };
    let mut payload = [0u8; 41];
    payload[0] = kind;
    payload[1..17].copy_from_slice(s_uuid.as_bytes());
    payload[17..33].copy_from_slice(g_uuid.as_bytes());
    payload[33..41].copy_from_slice(&locator.to_be_bytes());
    Ok(format!("{RECALL_REF_PREFIX}{}", URL_SAFE_NO_PAD.encode(payload)))
}

/// Decode a recall result reference without trusting it as authorization.
pub fn decode_recall_ref(value: &str) -> Result<RecallRef, &'static str> {
    let Some(token) = value.strip_prefix(RECALL_REF_PREFIX) else {
        return Err("unsupported recall reference");
    };
    let payload = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| "invalid recall reference encoding")?;
    if payload.len() != 41 || (payload[0] != 0 && payload[0] != 1) {
        return Err("invalid recall reference payload");
    }
    let locator = u64::from_be_bytes(payload[33..41].try_into().unwrap());
    if locator == 0 || locator > i64::MAX as u64 {
        return Err("invalid recall reference locator");
    }
    let session_uuid = Uuid::from_bytes(payload[1..17].try_into().unwrap());
    let generation_uuid = Uuid::from_bytes(payload[17..33].try_into().unwrap());
    let loc_i64 = locator as i64;
    Ok(RecallRef {
        session_id: session_uuid.hyphenated().to_string(),
        generation_id: generation_uuid.hyphenated().to_string(),
        search_event_id: if payload[0] == 0 { Some(loc_i64) } else { None },
        start_order_time_us: if payload[0] == 1 { Some(loc_i64) } else { None },
    })
}

/// Return one printable, byte-bounded card excerpt with an honest cut marker.
pub fn bounded_recall_snippet(value: &str) -> Option<String> {
    let printable: String = value
        .chars()
        .map(|c| if (c as u32) < 32 || (c as u32) == 127 { ' ' } else { c })
        .collect();
    let normalized = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if normalized.len() <= RECALL_SEARCH_SNIPPET_BYTES {
        return Some(normalized);
    }
    let marker_len = RECALL_SNIPPET_TRUNCATION_MARKER.len();
    let budget = RECALL_SEARCH_SNIPPET_BYTES.saturating_sub(marker_len);
    let mut end = budget.min(normalized.len());
    while end > 0 && !normalized.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = normalized[..end].trim_end();
    Some(format!("{prefix}{RECALL_SNIPPET_TRUNCATION_MARKER}"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallExpandedTurn {
    pub role: String,
    pub content_text: String,
    pub is_match: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub content_text_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_text_full_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallContextPayload {
    #[serde(rename = "ref")]
    pub ref_token: String,
    pub session_id: String,
    pub turns: Vec<RecallExpandedTurn>,
    pub total_events: i64,
    pub content_byte_budget: usize,
    pub content_bytes_returned: usize,
    pub max_content_bytes_applied: usize,
    pub evidence_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_reason: Option<String>,
}

fn serialized_size(resp: &RecallContextPayload) -> usize {
    serde_json::to_vec(resp).map(|v| v.len()).unwrap_or(usize::MAX)
}

fn merge_evidence_reason(current: Option<&str>, added: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(cur) = current {
        if !cur.is_empty() {
            parts.push(cur);
        }
    }
    if !parts.contains(&added) {
        parts.push(added);
    }
    parts.join(",").chars().take(300).collect()
}

fn trim_context_turn(turn: &RecallExpandedTurn, max_bytes: usize) -> RecallExpandedTurn {
    let mut end = max_bytes.min(turn.content_text.len());
    while end > 0 && !turn.content_text.is_char_boundary(end) {
        end -= 1;
    }
    let full_bytes = turn.content_text_full_bytes.unwrap_or(turn.content_text.len());
    RecallExpandedTurn {
        role: turn.role.clone(),
        content_text: turn.content_text[..end].to_string(),
        is_match: turn.is_match,
        tool_name: turn.tool_name.clone(),
        content_text_truncated: true,
        content_text_full_bytes: Some(full_bytes),
    }
}

/// Enforce the 12 KiB serialized response ceiling by trimming evidence furthest from the match first.
pub fn fit_recall_context_response(mut resp: RecallContextPayload) -> RecallContextPayload {
    if serialized_size(&resp) <= RECALL_SERIALIZED_RESPONSE_BYTES {
        return resp;
    }
    resp.evidence_status = "partial".to_string();
    resp.evidence_reason = Some(merge_evidence_reason(
        resp.evidence_reason.as_deref(),
        "response_byte_ceiling_applied",
    ));
    let match_index = resp
        .turns
        .iter()
        .position(|t| t.is_match)
        .unwrap_or(0);

    // Order turn indices: non-match turns first, furthest from match_index first; match turn last.
    let mut order: Vec<usize> = (0..resp.turns.len()).collect();
    order.sort_by_key(|&i| {
        let is_match = resp.turns[i].is_match;
        let dist = i.abs_diff(match_index);
        (is_match, std::cmp::Reverse(dist))
    });

    // Track original indices via Option so popping doesn't invalidate indices.
    let mut slots: Vec<Option<RecallExpandedTurn>> =
        std::mem::take(&mut resp.turns).into_iter().map(Some).collect();
    for target_idx in order {
        let rebuild = |slots: &[Option<RecallExpandedTurn>]| -> Vec<RecallExpandedTurn> {
            slots.iter().filter_map(|s| s.clone()).collect()
        };
        resp.turns = rebuild(&slots);
        resp.content_bytes_returned = resp.turns.iter().map(|t| t.content_text.len()).sum();
        if serialized_size(&resp) <= RECALL_SERIALIZED_RESPONSE_BYTES {
            break;
        }
        let Some(turn) = slots[target_idx].clone() else {
            continue;
        };
        let encoded_bytes = turn.content_text.len();
        let mut low: usize = 0;
        let mut high: usize = encoded_bytes;
        let mut best: Option<RecallExpandedTurn> = None;
        while low <= high {
            let mid = low + (high - low) / 2;
            let cand = trim_context_turn(&turn, mid);
            slots[target_idx] = Some(cand.clone());
            resp.turns = rebuild(&slots);
            resp.content_bytes_returned = resp.turns.iter().map(|t| t.content_text.len()).sum();
            if serialized_size(&resp) <= RECALL_SERIALIZED_RESPONSE_BYTES {
                best = Some(cand);
                low = mid.saturating_add(1);
                if mid == usize::MAX {
                    break;
                }
            } else if mid == 0 {
                break;
            } else {
                high = mid - 1;
            }
        }
        if let Some(b) = best.filter(|b| !b.content_text.is_empty()) {
            slots[target_idx] = Some(b);
        } else if !turn.is_match {
            slots[target_idx] = None;
        } else {
            slots[target_idx] = Some(trim_context_turn(&turn, high));
        }
        resp.turns = rebuild(&slots);
        resp.content_bytes_returned = resp.turns.iter().map(|t| t.content_text.len()).sum();
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_ref_roundtrip_both_kinds() {
        let sid = "11111111-2222-3333-4444-555555555555";
        let gid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let ref0 = encode_recall_ref(sid, gid, Some(42), None).unwrap();
        assert!(ref0.starts_with("rr1_"));
        let dec0 = decode_recall_ref(&ref0).unwrap();
        assert_eq!(dec0.session_id, sid);
        assert_eq!(dec0.generation_id, gid);
        assert_eq!(dec0.search_event_id, Some(42));
        assert_eq!(dec0.start_order_time_us, None);

        let ref1 = encode_recall_ref(sid, gid, None, Some(1_700_000_000_000_000)).unwrap();
        let dec1 = decode_recall_ref(&ref1).unwrap();
        assert_eq!(dec1.search_event_id, None);
        assert_eq!(dec1.start_order_time_us, Some(1_700_000_000_000_000));

        assert!(decode_recall_ref("bad_prefix").is_err());
        assert!(decode_recall_ref("rr1_notvalid").is_err());
    }

    #[test]
    fn fit_recall_context_trims_non_match_before_match() {
        let big = "a".repeat(6000);
        let payload = RecallContextPayload {
            ref_token: "rr1_test".to_string(),
            session_id: "11111111-2222-3333-4444-555555555555".to_string(),
            turns: vec![
                RecallExpandedTurn {
                    role: "user".to_string(),
                    content_text: big.clone(),
                    is_match: false,
                    tool_name: None,
                    content_text_truncated: false,
                    content_text_full_bytes: None,
                },
                RecallExpandedTurn {
                    role: "assistant".to_string(),
                    content_text: big.clone(),
                    is_match: true,
                    tool_name: None,
                    content_text_truncated: false,
                    content_text_full_bytes: None,
                },
                RecallExpandedTurn {
                    role: "user".to_string(),
                    content_text: big,
                    is_match: false,
                    tool_name: None,
                    content_text_truncated: false,
                    content_text_full_bytes: None,
                },
            ],
            total_events: 10,
            content_byte_budget: 8192,
            content_bytes_returned: 18000,
            max_content_bytes_applied: 2730,
            evidence_status: "complete".to_string(),
            evidence_reason: None,
        };
        let fitted = fit_recall_context_response(payload);
        assert!(serialized_size(&fitted) <= RECALL_SERIALIZED_RESPONSE_BYTES);
        assert_eq!(fitted.evidence_status, "partial");
        assert!(fitted
            .evidence_reason
            .as_deref()
            .unwrap()
            .contains("response_byte_ceiling_applied"));
        assert!(fitted.turns.iter().any(|t| t.is_match && t.content_text.len() == 6000));
    }

    #[test]
    fn bounded_snippet_normalizes_and_truncates() {
        assert_eq!(bounded_recall_snippet("  \n\t  "), None);
        assert_eq!(bounded_recall_snippet("hello\tworld\n"), Some("hello world".to_string()));
        let long = "word ".repeat(200);
        let snip = bounded_recall_snippet(&long).unwrap();
        assert!(snip.len() <= RECALL_SEARCH_SNIPPET_BYTES);
        assert!(snip.ends_with(RECALL_SNIPPET_TRUNCATION_MARKER));
    }
}
