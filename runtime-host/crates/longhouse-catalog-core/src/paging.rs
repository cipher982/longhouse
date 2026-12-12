//! Pure paging, byte-budgeting, and render-row selection rules.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;

pub const MAX_REBUILD_PAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_REBUILD_PAGE_ROWS: usize = 2_000;
pub const REBUILD_INPUT_SECTIONS: &[&str] =
    &["raw_objects", "facts", "render_objects", "media", "checked"];

struct ByteCounter(usize);

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_byte_len(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Mirrors `zerg.catalogd.store_mixins.render_shadow._page`.
///
/// Emits at most `limit` rows and `MAX_REBUILD_PAGE_BYTES` serialized JSON bytes
/// (always admitting at least 1 row if `rows` is non-empty).
pub fn page_rebuild_rows<F>(rows: Vec<Value>, key_fn: F, limit: usize) -> Value
where
    F: Fn(&Value) -> Value,
{
    let mut page: Vec<Value> = Vec::new();
    let mut size: usize = 0;
    let mut more = false;
    for row in rows {
        let row_size = json_byte_len(&row) + 1;
        if !page.is_empty() && (page.len() >= limit || size + row_size > MAX_REBUILD_PAGE_BYTES) {
            more = true;
            break;
        }
        size += row_size;
        page.push(row);
    }
    let next = if more {
        page.last().map(key_fn).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "rows": page,
        "next": next,
    })
}

/// Mirrors `list_storage_session_render_object_ids` slice + `bisect_right` cursor logic.
pub struct RenderObjectIdPage {
    pub snapshot_object_count: usize,
    pub snapshot_event_count: i64,
    pub object_ids: Vec<String>,
    pub has_more: bool,
}

pub fn slice_render_object_ids(
    snapshot: &[(String, i64)],
    after_object_id: Option<&str>,
    limit: usize,
) -> RenderObjectIdPage {
    let snapshot_object_count = snapshot.len();
    let snapshot_event_count: i64 = snapshot.iter().map(|(_, count)| *count).sum();
    let start = match after_object_id {
        Some(cursor) => snapshot.partition_point(|(id, _)| id.as_str() <= cursor),
        None => 0,
    };
    let end = (start + limit).min(snapshot_object_count);
    let object_ids = snapshot[start..end]
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    RenderObjectIdPage {
        snapshot_object_count,
        snapshot_event_count,
        object_ids,
        has_more: start + limit < snapshot_object_count,
    }
}

/// Input row for `_rebuild_render_rows` selection.
#[derive(Debug, Clone)]
pub struct RebuildRenderCandidateRow {
    pub source_envelope_id: String,
    pub object_path: String,
    pub object_hash: String,
    pub event_count: i64,
    pub render_source: Option<String>,
    pub parser_revision: Option<String>,
    pub generation_id: String,
    pub commit_seq: i64,
}

/// Pure ranking matching `RenderShadowMixin._rebuild_render_rows`.
///
/// Picks the winning render row per `source_envelope_id` ordered by
/// `(generation_id == current_generation, commit_seq)`, while accumulating
/// every `generation_id` whose `render_source == "host"`.
pub fn select_rebuild_render_rows(
    rows: Vec<RebuildRenderCandidateRow>,
    current_generation: Option<&str>,
) -> Vec<Value> {
    struct Chosen {
        rank: (bool, i64),
        row: RebuildRenderCandidateRow,
        host_generations: Vec<String>,
    }

    let mut chosen: BTreeMap<String, Chosen> = BTreeMap::new();
    for row in rows {
        let is_current = current_generation == Some(row.generation_id.as_str());
        let rank = (is_current, row.commit_seq);
        let is_host = row.render_source.as_deref() == Some("host");
        let gen_id = row.generation_id.clone();

        match chosen.get_mut(&row.source_envelope_id) {
            Some(entry) => {
                if is_host {
                    entry.host_generations.push(gen_id);
                }
                if rank > entry.rank {
                    entry.rank = rank;
                    entry.row = row;
                }
            }
            None => {
                let mut host_generations = Vec::new();
                if is_host {
                    host_generations.push(gen_id);
                }
                chosen.insert(
                    row.source_envelope_id.clone(),
                    Chosen {
                        rank,
                        row,
                        host_generations,
                    },
                );
            }
        }
    }

    chosen
        .into_values()
        .map(|entry| {
            json!({
                "source_envelope_id": entry.row.source_envelope_id,
                "object_path": entry.row.object_path,
                "object_hash": entry.row.object_hash,
                "event_count": entry.row.event_count,
                "render_source": entry.row.render_source,
                "parser_revision": entry.row.parser_revision,
                "generation_id": entry.row.generation_id,
                "host_generations": entry.host_generations,
            })
        })
        .collect()
}

/// Outline row for `storage.session.turn_index.v2` selection.
#[derive(Debug, Clone)]
pub struct TurnIndexOutlineRow {
    pub object_id: String,
    pub first_machine_id: Option<String>,
    pub first_provider: Option<String>,
    pub first_opaque_source_id: Option<String>,
    pub first_source_epoch: Option<String>,
    pub event_count: i64,
    pub user_messages: i64,
    pub semantic_projection_version: i64,
    pub turns_missing: bool,
    pub turns_empty: bool,
}

pub const SEQUENCE_CONTEXT_NEIGHBOR_OBJECTS: usize = 2;

/// Mirrors `zerg.catalogd.store_mixins.storage._turn_index_selection`.
///
/// Returns `(wanted_object_ids_in_order, decode_set)`.
pub fn select_turn_index_objects(
    outline: &[TurnIndexOutlineRow],
) -> (Vec<String>, std::collections::HashSet<String>) {
    use std::collections::{HashMap, HashSet};

    type StreamKey<'a> = (
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    );
    let mut streams: HashMap<StreamKey<'_>, Vec<&TurnIndexOutlineRow>> = HashMap::new();
    for row in outline {
        let key = (
            row.first_machine_id.as_deref(),
            row.first_provider.as_deref(),
            row.first_opaque_source_id.as_deref(),
            row.first_source_epoch.as_deref(),
        );
        streams.entry(key).or_default().push(row);
    }

    let mut decode: HashSet<String> = HashSet::new();
    for stream in streams.values() {
        for (idx, row) in stream.iter().enumerate() {
            if row.semantic_projection_version < 1 {
                let start = idx.saturating_sub(SEQUENCE_CONTEXT_NEIGHBOR_OBJECTS);
                let end = (idx + SEQUENCE_CONTEXT_NEIGHBOR_OBJECTS + 1).min(stream.len());
                for item in &stream[start..end] {
                    if item.event_count > 0 {
                        decode.insert(item.object_id.clone());
                    }
                }
            }
        }
    }

    let mut wanted: Vec<String> = Vec::new();
    for row in outline {
        if row.event_count == 0 {
            continue;
        }
        if row.turns_missing && row.user_messages > 0 {
            decode.insert(row.object_id.clone());
        }
        if decode.contains(&row.object_id) || (!row.turns_missing && !row.turns_empty) {
            wanted.push(row.object_id.clone());
        }
    }

    (wanted, decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_render_object_ids_matches_bisect_right() {
        let snap = vec![
            ("aaa".to_string(), 2),
            ("bbb".to_string(), 3),
            ("ccc".to_string(), 5),
        ];
        let p1 = slice_render_object_ids(&snap, None, 2);
        assert_eq!(p1.snapshot_object_count, 3);
        assert_eq!(p1.snapshot_event_count, 10);
        assert_eq!(p1.object_ids, vec!["aaa", "bbb"]);
        assert!(p1.has_more);

        let p2 = slice_render_object_ids(&snap, Some("bbb"), 2);
        assert_eq!(p2.object_ids, vec!["ccc"]);
        assert!(!p2.has_more);
    }

    #[test]
    fn page_rebuild_rows_respects_limit_and_next_key() {
        let rows = vec![json!({"id": 1}), json!({"id": 2}), json!({"id": 3})];
        let out = page_rebuild_rows(rows, |r| r["id"].clone(), 2);
        assert_eq!(out["rows"].as_array().unwrap().len(), 2);
        assert_eq!(out["next"], json!(2));
    }

    #[test]
    fn select_rebuild_render_rows_prefers_current_generation_and_collects_hosts() {
        let rows = vec![
            RebuildRenderCandidateRow {
                source_envelope_id: "env1".into(),
                object_path: "old".into(),
                object_hash: "h1".into(),
                event_count: 1,
                render_source: Some("host".into()),
                parser_revision: Some("p1".into()),
                generation_id: "g-old".into(),
                commit_seq: 99,
            },
            RebuildRenderCandidateRow {
                source_envelope_id: "env1".into(),
                object_path: "cur".into(),
                object_hash: "h2".into(),
                event_count: 2,
                render_source: Some("laptop".into()),
                parser_revision: Some("p2".into()),
                generation_id: "g-cur".into(),
                commit_seq: 10,
            },
        ];
        let out = select_rebuild_render_rows(rows, Some("g-cur"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["generation_id"], "g-cur");
        assert_eq!(out[0]["host_generations"], json!(["g-old"]));
    }
}
