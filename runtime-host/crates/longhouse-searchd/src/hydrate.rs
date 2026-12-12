//! Bounded zstd content-addressed render-object hydrator with SHA-256 verification and LRU cache.

use longhouse_search_core::budget::{clip_utf8, format_tool_input_text};
use longhouse_search_core::publish::hex_lower;
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct RenderRecord {
    #[serde(default)]
    pub content_text: Option<String>,
    #[serde(default)]
    pub tool_input_json: Option<Value>,
    #[serde(default)]
    pub tool_output_text: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RenderObjectFile {
    #[serde(default)]
    records: Vec<RenderRecord>,
}

pub struct HydrationResult {
    pub rows: Vec<Map<String, Value>>,
    pub complete: bool,
}

pub struct RenderHydrator {
    root: PathBuf,
    max_bytes: usize,
    entries: HashMap<String, (Vec<RenderRecord>, usize)>,
    lru: VecDeque<String>,
    cache_bytes: usize,
}

impl RenderHydrator {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            max_bytes: DEFAULT_CACHE_MAX_BYTES,
            entries: HashMap::new(),
            lru: VecDeque::new(),
            cache_bytes: 0,
        }
    }

    pub fn hydrate(
        &mut self,
        rows: Vec<Map<String, Value>>,
        byte_budget: usize,
        per_row_byte_cap: Option<usize>,
        include_identity: bool,
    ) -> HydrationResult {
        let mut hydrated = Vec::with_capacity(rows.len());
        let mut used = 0usize;
        let mut complete = true;

        for mut row in rows {
            let digest = row
                .get("source_object_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ordinal = row
                .get("record_ordinal")
                .and_then(Value::as_i64)
                .unwrap_or(-1);

            let record = if ordinal >= 0 {
                self.read_record(&digest, ordinal as usize)
            } else {
                None
            };

            let Some(rec) = record else {
                row.insert("content_text".into(), Value::Null);
                row.insert("tool_input_text".into(), Value::Null);
                row.insert("tool_output_text".into(), Value::Null);
                row.insert(
                    "hydration_gap".into(),
                    Value::String("render_object_unavailable".into()),
                );
                hydrated.push(row);
                complete = false;
                continue;
            };

            let mut content_text = rec.content_text.clone();
            let tool_input_text = format_tool_input_text(rec.tool_input_json.as_ref());
            let mut tool_output_text = rec.tool_output_text.clone();
            let mut content_full_bytes: Option<usize> = None;

            if let Some(cap) = per_row_byte_cap {
                let mut remaining = cap;
                if let Some(ref s) = content_text {
                    let full = s.len();
                    if full > remaining {
                        content_full_bytes = Some(full);
                        content_text = Some(clip_utf8(s, remaining).to_string());
                    }
                    remaining = remaining.saturating_sub(full.min(remaining));
                }
                if let Some(ref s) = tool_output_text {
                    let full = s.len();
                    if full > remaining {
                        tool_output_text = Some(clip_utf8(s, remaining).to_string());
                    }
                }
            }

            let size = content_text.as_ref().map_or(0, String::len)
                + tool_output_text.as_ref().map_or(0, String::len);
            if !hydrated.is_empty() && used + size > byte_budget {
                return HydrationResult {
                    rows: hydrated,
                    complete: false,
                };
            }

            row.insert(
                "content_text".into(),
                content_text.map(Value::String).unwrap_or(Value::Null),
            );
            row.insert(
                "tool_input_text".into(),
                tool_input_text.map(Value::String).unwrap_or(Value::Null),
            );
            row.insert(
                "tool_output_text".into(),
                tool_output_text.map(Value::String).unwrap_or(Value::Null),
            );
            row.insert(
                "tool_name".into(),
                rec.tool_name
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            if include_identity {
                row.insert(
                    "tool_call_id".into(),
                    rec.tool_call_id
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                row.insert(
                    "thread_id".into(),
                    rec.thread_id
                        .clone()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
            if let Some(full) = content_full_bytes {
                row.insert("content_text_full_bytes".into(), Value::from(full));
            }
            hydrated.push(row);
            used += size;
        }

        HydrationResult {
            rows: hydrated,
            complete,
        }
    }

    fn read_record(&mut self, digest: &str, ordinal: usize) -> Option<RenderRecord> {
        if let Some((records, _)) = self.entries.get(digest) {
            return records.get(ordinal).cloned();
        }
        if digest.len() < 4 {
            return None;
        }
        let path = self
            .root
            .join("render")
            .join("v2")
            .join(&digest[..2])
            .join(format!("{digest}.zst"));
        let decoded = load_render_object(&path, digest)?;
        let size: usize = decoded
            .iter()
            .map(|r| {
                r.content_text.as_ref().map_or(0, String::len)
                    + r.tool_output_text.as_ref().map_or(0, String::len)
            })
            .sum();
        let rec = decoded.get(ordinal).cloned();
        self.entries.insert(digest.to_string(), (decoded, size));
        self.lru.push_back(digest.to_string());
        self.cache_bytes += size;
        while self.cache_bytes > self.max_bytes {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            if let Some((_, removed)) = self.entries.remove(&oldest) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed);
            }
        }
        rec
    }
}

fn load_render_object(path: &Path, expected_hash: &str) -> Option<Vec<RenderRecord>> {
    let compressed = fs::read(path).ok()?;
    let actual_hash = hex_lower(&Sha256::digest(&compressed));
    if actual_hash != expected_hash {
        return None;
    }
    let raw = zstd::stream::decode_all(compressed.as_slice()).ok()?;
    let parsed: RenderObjectFile = serde_json::from_slice(&raw).ok()?;
    Some(parsed.records)
}
