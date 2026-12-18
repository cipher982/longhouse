//! Pure functional core for session turn-index projection, row identity,
//! head-branch superseding, and timeline filter ranking.
//!
//! Zero SQLite, zero Tokio, zero filesystem or network I/O.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Timelike, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// `(order_time_us, machine_id, provider, opaque_source_id, event_id, source_pos, subordinal)`
pub type OrderKey = (i64, String, String, String, String, i64, i64);

const PREVIEW_CHARS: usize = 500;
const SOURCE_TAG_HEX: usize = 8;

/// Parse a 7-element storage-v2 order key from either a JSON array or a JSON-encoded string.
pub fn parse_order_key(val: &Value) -> Option<OrderKey> {
    let owned: Value;
    let arr = match val {
        Value::Array(a) => a,
        Value::String(s) => {
            owned = serde_json::from_str(s).ok()?;
            owned.as_array()?
        }
        _ => return None,
    };
    if arr.len() != 7 {
        return None;
    }
    Some((
        arr[0].as_i64()?,
        arr[1].as_str()?.to_string(),
        arr[2].as_str()?.to_string(),
        arr[3].as_str()?.to_string(),
        arr[4].as_str()?.to_string(),
        arr[5].as_i64()?,
        arr[6].as_i64()?,
    ))
}

/// `(machine_id, opaque_source_id)` of a generation's first row, or `None`.
pub fn primary_source(first_order_key: &Value) -> Option<(String, String)> {
    let key = parse_order_key(first_order_key)?;
    Some((key.1, key.3))
}

/// Deterministic 8-hex-char tag for a `(machine_id, opaque_source_id)` source.
pub fn source_tag(machine_id: &str, opaque_source_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(machine_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(opaque_source_id.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    debug_assert_eq!(hex.len(), SOURCE_TAG_HEX);
    hex
}

/// The id a row is served under, before copies are folded.
///
/// A served id must be unique within its session, but engine ids built from a
/// record's place are unique only within one source file, and a session can
/// hold several (workers shipped into a parent, a resumed Claude conversation
/// in a second file, one conversation shipped from two files). Clients keep one
/// row per id, so before this rule 183 dogfood sessions hid 16,071 rows. The
/// primary source holds the session's first row and keeps engine ids; any other
/// source's row is `src-<8 hex of machine and source>:<engine id>` (a prefix,
/// so a prompt's `-text-N` fragments still extend its id). Ids are otherwise
/// permanent: never from a clock, the text or the render generation.
pub fn served_row_id(
    event_id: &str,
    machine_id: &str,
    opaque_source_id: &str,
    primary: Option<&(String, String)>,
) -> String {
    match primary {
        None => event_id.to_string(),
        Some((pm, ps)) if pm == machine_id && ps == opaque_source_id => event_id.to_string(),
        Some(_) => format!("src-{}:{event_id}", source_tag(machine_id, opaque_source_id)),
    }
}

/// Providers whose adapters leave a rewind as two user records with the same parent link.
pub fn infers_branches_from_parent_links(provider: Option<&str>) -> bool {
    provider
        .map(|p| p.trim().eq_ignore_ascii_case("claude"))
        .unwrap_or(false)
}

/// Event ids of user records replaced by a later sibling sharing the same `parent_uuid`.
pub fn superseded_user_event_ids<'a, I>(user_records: I) -> HashSet<String>
where
    I: IntoIterator<Item = (&'a OrderKey, &'a str, Option<&'a str>)>,
{
    let mut siblings: HashMap<&'a str, Vec<(&'a OrderKey, &'a str)>> = HashMap::new();
    for (key, event_id, parent_uuid) in user_records {
        if let Some(parent) = parent_uuid {
            if !parent.is_empty() {
                siblings.entry(parent).or_default().push((key, event_id));
            }
        }
    }
    let mut superseded = HashSet::new();
    for mut group in siblings.into_values() {
        if group.len() <= 1 {
            continue;
        }
        group.sort_by(|a, b| (a.0 .5, a.0 .6, a.0).cmp(&(b.0 .5, b.0 .6, b.0)));
        for (_, event_id) in &group[..group.len() - 1] {
            superseded.insert((*event_id).to_string());
        }
    }
    superseded
}

fn is_fragment_of(base_id: &str, event_id: &str) -> bool {
    let Some(rest) = event_id.strip_prefix(base_id) else {
        return false;
    };
    let Some(suffix) = rest.strip_prefix('-') else {
        return false;
    };
    let digits = if let Some(d) = suffix.strip_prefix("image-") {
        d
    } else if let Some(d) = suffix.strip_prefix("text-") {
        d
    } else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Format microseconds since epoch as Python `datetime(..., tz=UTC).isoformat()`.
pub fn format_timestamp_us(order_time_us: i64) -> String {
    let secs = order_time_us.div_euclid(1_000_000);
    let micros = order_time_us.rem_euclid(1_000_000) as u32;
    let dt = DateTime::<Utc>::from_timestamp(secs, micros * 1_000).unwrap_or(DateTime::UNIX_EPOCH);
    if dt.nanosecond() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        let us = dt.nanosecond() / 1_000;
        format!("{}.{:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), us)
    }
}

/// Turn rows from user-record entries, applying branch rules, fragment merge, and served ids.
pub fn build_turns(
    entries: &[Value],
    infer_parent_branches: bool,
    branch_mode: &str,
    primary: Option<&(String, String)>,
) -> Vec<Value> {
    struct ParsedEntry<'a> {
        key: OrderKey,
        event_id: &'a str,
        parent_uuid: Option<&'a str>,
        branch_kind: Option<&'a str>,
        is_turn: bool,
        preview: Option<&'a str>,
    }

    let mut ordered: Vec<ParsedEntry<'_>> = entries
        .iter()
        .filter_map(|entry| {
            let key = parse_order_key(entry.get("order_key")?)?;
            let event_id = entry.get("event_id").and_then(Value::as_str)?;
            Some(ParsedEntry {
                key,
                event_id,
                parent_uuid: entry.get("parent_uuid").and_then(Value::as_str),
                branch_kind: entry.get("branch_kind").and_then(Value::as_str),
                is_turn: entry.get("turn").and_then(Value::as_bool) == Some(true),
                preview: entry.get("preview").and_then(Value::as_str),
            })
        })
        .collect();

    ordered.sort_by(|a, b| a.key.cmp(&b.key));

    let mut served_ids: Vec<String> = Vec::with_capacity(ordered.len());
    let mut primary_turns: HashSet<(String, i64)> = HashSet::new();
    for entry in &ordered {
        let served = served_row_id(entry.event_id, &entry.key.1, &entry.key.3, primary);
        if served == entry.event_id {
            primary_turns.insert((served.clone(), entry.key.0));
        }
        served_ids.push(served);
    }

    let superseded: HashSet<String> = if infer_parent_branches {
        superseded_user_event_ids(
            ordered
                .iter()
                .map(|e| (&e.key, e.event_id, e.parent_uuid)),
        )
    } else {
        HashSet::new()
    };

    let mut turns: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, i64)> = HashSet::new();
    let mut named: HashSet<String> = HashSet::new();

    for (entry, served_raw) in ordered.iter().zip(served_ids.into_iter()) {
        if !entry.is_turn {
            continue;
        }
        if branch_mode == "head"
            && (entry.branch_kind == Some("abandoned") || superseded.contains(entry.event_id))
        {
            continue;
        }
        let at = entry.key.0;
        // A copy is another source's row carrying a primary row's engine id at
        // the same time. Only copies of the primary fold across sources, so
        // parallel workers that share a step id and a second stay apart.
        let is_primary_copy =
            served_raw != entry.event_id && primary_turns.contains(&(entry.event_id.to_string(), at));
        if is_primary_copy || seen.contains(&(served_raw.clone(), at)) {
            continue;
        }
        seen.insert((served_raw.clone(), at));

        // Guard: a repeat within one response is named by its place. Engines
        // should not mint repeats inside one source file (Antigravity step
        // reuse and Gemini `logs.json` are named by byte offset and session).
        let event_id = if named.contains(&served_raw) {
            format!("pos-{}.{}:{served_raw}", entry.key.5, entry.key.6)
        } else {
            served_raw
        };
        named.insert(event_id.clone());

        if let Some(last) = turns.last_mut() {
            let last_id = last
                .get("event_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if is_fragment_of(last_id, &event_id) {
                let mut parts: Vec<&str> = Vec::new();
                if let Some(prev) = last.get("preview").and_then(Value::as_str) {
                    let t = prev.trim();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
                if let Some(curr) = entry.preview {
                    let t = curr.trim();
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
                let joined: String = parts.join("\n\n").chars().take(PREVIEW_CHARS).collect();
                last["preview"] = if joined.is_empty() {
                    Value::Null
                } else {
                    Value::String(joined)
                };
                continue;
            }
        }

        turns.push(json!({
            "event_id": event_id,
            "timestamp": format_timestamp_us(at),
            "preview": entry.preview,
        }));
    }

    turns
}

/// Pure aggregation for `GET /api/timeline/filters` over catalog timeline rows.
pub fn rank_timeline_filters(rows: &[Value]) -> Value {
    let mut project_counts: HashMap<String, usize> = HashMap::new();
    let mut project_order: Vec<String> = Vec::new();
    let mut project_recency: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut provider_counts: HashMap<String, usize> = HashMap::new();
    let mut provider_order: Vec<String> = Vec::new();
    let mut machine_counts: HashMap<String, usize> = HashMap::new();
    let mut machine_order: Vec<String> = Vec::new();

    for row in rows {
        let Some(cat) = row.pointer("/facts/catalog") else {
            continue;
        };
        if let Some(project) = cat
            .get("project")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let entry = project_counts.entry(project.to_string()).or_insert_with(|| {
                project_order.push(project.to_string());
                0
            });
            *entry += 1;
            let raw_dt = cat
                .get("last_activity_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    cat.get("started_at")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                });
            if let Some(dt) = raw_dt.and_then(crate::time::parse_sqlite_utc) {
                project_recency
                    .entry(project.to_string())
                    .and_modify(|cur| {
                        if dt > *cur {
                            *cur = dt;
                        }
                    })
                    .or_insert(dt);
            }
        }
        if let Some(provider) = cat
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let entry = provider_counts
                .entry(provider.to_string())
                .or_insert_with(|| {
                    provider_order.push(provider.to_string());
                    0
                });
            *entry += 1;
        }
        if let Some(device_id) = cat
            .get("device_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let entry = machine_counts
                .entry(device_id.to_string())
                .or_insert_with(|| {
                    machine_order.push(device_id.to_string());
                    0
                });
            *entry += 1;
        }
    }

    let min_dt = DateTime::<Utc>::MIN_UTC;
    project_order.sort_by(|a, b| {
        let ca = project_counts.get(a).copied().unwrap_or(0);
        let cb = project_counts.get(b).copied().unwrap_or(0);
        let ra = project_recency.get(a).copied().unwrap_or(min_dt);
        let rb = project_recency.get(b).copied().unwrap_or(min_dt);
        cb.cmp(&ca).then_with(|| rb.cmp(&ra))
    });
    project_order.truncate(25);

    provider_order.sort_by(|a, b| {
        let ca = provider_counts.get(a).copied().unwrap_or(0);
        let cb = provider_counts.get(b).copied().unwrap_or(0);
        cb.cmp(&ca)
    });

    machine_order.sort_by(|a, b| {
        let ca = machine_counts.get(a).copied().unwrap_or(0);
        let cb = machine_counts.get(b).copied().unwrap_or(0);
        cb.cmp(&ca)
    });

    json!({
        "projects": project_order,
        "providers": provider_order,
        "machines": machine_order,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_tag_and_served_row_id_match_python() {
        let primary = ("cinder".to_string(), "src-a".to_string());
        assert_eq!(served_row_id("ev-1", "cinder", "src-a", Some(&primary)), "ev-1");
        let other = served_row_id("ev-1", "cinder", "src-b", Some(&primary));
        assert!(other.starts_with("src-"));
        assert!(other.ends_with(":ev-1"));
        assert_eq!(other.len(), 4 + 8 + 1 + 4);
    }

    #[test]
    fn build_turns_handles_fragments_branches_and_copies() {
        let primary = ("cinder".to_string(), "src-a".to_string());
        let entries = vec![
            json!({
                "order_key": [1_700_000_000_000_000_i64, "cinder", "claude", "src-a", "u1", 1, 0],
                "event_id": "u1",
                "parent_uuid": "root",
                "turn": true,
                "preview": "first draft"
            }),
            json!({
                "order_key": [1_700_000_001_000_000_i64, "cinder", "claude", "src-a", "u2", 2, 0],
                "event_id": "u2",
                "parent_uuid": "root",
                "turn": true,
                "preview": "rewound prompt"
            }),
            json!({
                "order_key": [1_700_000_001_500_000_i64, "cinder", "claude", "src-a", "u2-text-1", 3, 0],
                "event_id": "u2-text-1",
                "parent_uuid": "u2",
                "turn": true,
                "preview": "extra text"
            }),
            // Copy from second source at same timestamp: folded
            json!({
                "order_key": [1_700_000_001_000_000_i64, "cinder", "claude", "src-b", "u2", 2, 0],
                "event_id": "u2",
                "turn": true,
                "preview": "rewound prompt"
            }),
        ];
        let head = build_turns(&entries, true, "head", Some(&primary));
        assert_eq!(head.len(), 1);
        assert_eq!(head[0]["event_id"], "u2");
        assert_eq!(head[0]["preview"], "rewound prompt\n\nextra text");
        assert_eq!(head[0]["timestamp"], "2023-11-14T22:13:21+00:00");

        let all = build_turns(&entries, true, "all", Some(&primary));
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["event_id"], "u1");
        assert_eq!(all[1]["event_id"], "u2");
    }

    #[test]
    fn rank_timeline_filters_orders_by_count_then_recency() {
        let rows = vec![
            json!({"facts": {"catalog": {"project": "alpha", "provider": "claude", "device_id": "cinder", "last_activity_at": "2026-12-10T00:00:00Z"}}}),
            json!({"facts": {"catalog": {"project": "beta", "provider": "codex", "device_id": "cube", "last_activity_at": "2026-12-11T00:00:00Z"}}}),
            json!({"facts": {"catalog": {"project": "alpha", "provider": "claude", "device_id": "cinder", "last_activity_at": "2026-12-09T00:00:00Z"}}}),
        ];
        let ranked = rank_timeline_filters(&rows);
        assert_eq!(ranked["projects"], json!(["alpha", "beta"]));
        assert_eq!(ranked["providers"], json!(["claude", "codex"]));
        assert_eq!(ranked["machines"], json!(["cinder", "cube"]));
    }
}
