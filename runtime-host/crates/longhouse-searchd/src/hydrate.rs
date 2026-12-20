//! Bounded zstd content-addressed render-object hydrator with SHA-256 verification and FIFO cache.
//!
//! Text lives once, in render objects; the search store holds only references
//! `(render object, record ordinal)` and hydrates snippets and jump targets from
//! here. Render objects are the source, not raw provider records: they carry the
//! parser-composed, redacted text, and a prototype that rebuilt text from raw
//! records could not recover composed classes (placeholders, Cursor transforms,
//! streaming composition, synthetic engine rows, late Claude caveats). Redaction
//! therefore applies before matching and before any snippet leaves. Moving the
//! text out of the old `events` table took the store from 24.6 GB to 11.5 GB, and
//! the v7 layout (see `db.rs`) to 7.3 GB.

use longhouse_search_core::budget::{clip_utf8, format_tool_input_text};
use longhouse_search_core::publish::hex_lower;
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct RenderRecord {
    #[serde(default)]
    pub content_text: Option<String>,
    #[serde(
        default,
        rename = "tool_input_json",
        deserialize_with = "tool_input_text"
    )]
    pub tool_input_text: Option<String>,
    #[serde(default)]
    pub tool_output_text: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
}

// Search only uses the bounded text projection. Discard the full tool payload
// after decoding each record, even when the rest of the object stays cached.
fn tool_input_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let input = Option::<Value>::deserialize(d)?;
    Ok(format_tool_input_text(input.as_ref()))
}

impl RenderRecord {
    fn string_bytes(&self) -> usize {
        [
            &self.content_text,
            &self.tool_input_text,
            &self.tool_output_text,
            &self.tool_name,
            &self.tool_call_id,
            &self.thread_id,
        ]
        .into_iter()
        .flatten()
        .map(String::capacity)
        .sum()
    }
}

type Records = Arc<Vec<RenderRecord>>;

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
    entries: HashMap<String, (Records, usize)>,
    fifo: VecDeque<String>,
    cache_bytes: usize,
}

impl RenderHydrator {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            max_bytes: DEFAULT_CACHE_MAX_BYTES,
            entries: HashMap::new(),
            fifo: VecDeque::new(),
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

            let records = (ordinal >= 0).then(|| self.read_object(&digest)).flatten();
            let Some(rec) = records.as_ref().and_then(|r| r.get(ordinal as usize)) else {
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

            let mut content_text = rec.content_text.as_deref();
            let mut tool_output_text = rec.tool_output_text.as_deref();
            let mut content_full_bytes: Option<usize> = None;

            if let Some(cap) = per_row_byte_cap {
                let mut remaining = cap;
                if let Some(s) = content_text {
                    let full = s.len();
                    if full > remaining {
                        content_full_bytes = Some(full);
                        content_text = Some(clip_utf8(s, remaining));
                    }
                    remaining = remaining.saturating_sub(full.min(remaining));
                }
                if let Some(s) = tool_output_text {
                    let full = s.len();
                    if full > remaining {
                        tool_output_text = Some(clip_utf8(s, remaining));
                    }
                }
            }

            let size = content_text.map_or(0, str::len) + tool_output_text.map_or(0, str::len);
            if !hydrated.is_empty() && used + size > byte_budget {
                return HydrationResult {
                    rows: hydrated,
                    complete: false,
                };
            }

            row.insert(
                "content_text".into(),
                content_text.map(Value::from).unwrap_or(Value::Null),
            );
            row.insert(
                "tool_input_text".into(),
                rec.tool_input_text
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            row.insert(
                "tool_output_text".into(),
                tool_output_text.map(Value::from).unwrap_or(Value::Null),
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

    pub(crate) fn recall_preview(
        &mut self,
        digest: &str,
        ordinal: usize,
        query: &str,
    ) -> Option<String> {
        let records = self.read_object(digest)?;
        let record = records.get(ordinal)?;
        // Match only the redacted fields and byte ranges used by the index.
        let tool = longhouse_search_core::budget::fts_tool_text(
            record.tool_input_text.as_deref(),
            record.tool_output_text.as_deref(),
        );
        longhouse_search_core::excerpt::recall_excerpt(
            &[
                record.content_text.as_deref().unwrap_or_default(),
                tool.as_deref().unwrap_or_default(),
            ],
            query,
        )
    }

    fn read_object(&mut self, digest: &str) -> Option<Records> {
        if let Some((records, _)) = self.entries.get(digest) {
            return Some(Arc::clone(records));
        }
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let decoded = Arc::new(load_render_object(&self.root, digest)?);
        // Charge record slots, all owned string buffers, and both cache keys.
        // Allocator and hash table overhead are outside this payload budget.
        let size = decoded.capacity() * size_of::<RenderRecord>()
            + decoded
                .iter()
                .map(RenderRecord::string_bytes)
                .sum::<usize>()
            + 2 * (size_of::<String>() + digest.len())
            + size_of::<Vec<RenderRecord>>()
            + size_of::<(Records, usize)>();
        if size > self.max_bytes {
            return Some(decoded);
        }
        self.entries
            .insert(digest.to_string(), (Arc::clone(&decoded), size));
        self.fifo.push_back(digest.to_string());
        self.cache_bytes += size;
        while self.cache_bytes > self.max_bytes {
            let Some(oldest) = self.fifo.pop_front() else {
                break;
            };
            if let Some((_, removed)) = self.entries.remove(&oldest) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed);
            }
        }
        Some(decoded)
    }
}

fn load_render_object(root: &Path, expected_hash: &str) -> Option<Vec<RenderRecord>> {
    let key = format!("render/v2/{}/{expected_hash}.zst", &expected_hash[..2]);
    let compressed = match fs::read(root.join(&key)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            longhouse_pack::read_packed(root, &key, 8 << 20).ok()?
        }
        Err(_) => return None,
    };
    let actual_hash = hex_lower(&Sha256::digest(&compressed));
    if actual_hash != expected_hash {
        return None;
    }
    let raw = zstd::stream::decode_all(compressed.as_slice()).ok()?;
    let parsed: RenderObjectFile = serde_json::from_slice(&raw).ok()?;
    Some(parsed.records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_object(root: &Path, record: Value) -> String {
        let raw = json!({"records": [record]}).to_string();
        let blob = zstd::stream::encode_all(raw.as_bytes(), 1).unwrap();
        let digest = hex_lower(&Sha256::digest(&blob));
        let dir = root.join("render/v2").join(&digest[..2]);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{digest}.zst")), blob).unwrap();
        digest
    }

    #[test]
    fn packed_render_supplies_search_snippets_without_loose_file() {
        let root = std::env::temp_dir().join(format!("searchd-pack-{}", uuid::Uuid::new_v4()));
        let digest = store_object(&root, json!({"content_text":"from archive"}));
        let file = root.join(format!("render/v2/{}/{digest}.zst", &digest[..2]));
        let data = fs::read(&file).unwrap();
        let mut item = (data.len() as u32).to_le_bytes().to_vec();
        item.extend_from_slice(&data);
        fs::create_dir(root.join("pack-v1")).unwrap();
        let db = rusqlite::Connection::open(root.join("pack-v1/render.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE blocks(id INTEGER PRIMARY KEY, data BLOB);
            CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO blocks VALUES (1,?)",
            [zstd::bulk::compress(&item, 3).unwrap()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO files VALUES ('render',?,?,0,4294967296)",
            (Sha256::digest(&data).to_vec(), data.len()),
        )
        .unwrap();
        drop(db);
        fs::remove_file(&file).unwrap();
        let mut cache = RenderHydrator::new(root.clone());
        assert_eq!(
            cache.read_object(&digest).unwrap()[0]
                .content_text
                .as_deref(),
            Some("from archive")
        );
        fs::write(&file, b"corrupt").unwrap();
        assert!(RenderHydrator::new(root.clone())
            .read_object(&digest)
            .is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recall_preview_reads_only_indexed_tool_text_from_the_selected_record() {
        let root = std::env::temp_dir().join(format!("searchd-preview-{}", uuid::Uuid::new_v4()));
        let digest = store_object(
            &root,
            json!({
                "content_text": "status update",
                "tool_input_json": {"command": "check_input", "ignored": "private_field"},
                "tool_output_text": format!("{}found_output {}unindexed_suffix", "x ".repeat(1200), " ".repeat(8192))
            }),
        );
        let mut cache = RenderHydrator::new(root.clone());
        let preview = cache.recall_preview(&digest, 0, "found_output").unwrap();
        assert!(preview.contains("found_output"));
        assert!(preview.len() <= longhouse_search_core::recall::RECALL_SEARCH_SNIPPET_BYTES);
        assert!(cache
            .recall_preview(&digest, 0, "check_input")
            .unwrap()
            .contains("check_input"));
        assert!(cache.recall_preview(&digest, 0, "private_field").is_none());
        assert!(cache
            .recall_preview(&digest, 0, "unindexed_suffix")
            .is_none());
        assert!(cache.recall_preview(&digest, 1, "found_output").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_only_objects_are_charged_and_oversize_reads_keep_hot_entries() {
        let root = std::env::temp_dir().join(format!("searchd-cache-{}", uuid::Uuid::new_v4()));
        let small = store_object(
            &root,
            json!({"tool_input_json": {
            "command": "  date  ", "ignored": "x".repeat(100_000)
        }, "thread_id": "thread"}),
        );
        let large = store_object(&root, json!({"tool_input_json": "a".repeat(8192)}));
        let text = store_object(&root, json!({"content_text": "b".repeat(8192)}));
        let mut cache = RenderHydrator::new(root.clone());
        cache.max_bytes = 4096;
        let rows = [&small, &large, &text].map(|id| {
            json!({"source_object_id":id, "record_ordinal":0})
                .as_object()
                .unwrap()
                .clone()
        });
        let result = cache.hydrate(rows.into(), 32768, None, true);
        fs::remove_dir_all(root).unwrap();
        assert!(result.complete);
        assert_eq!(result.rows[0]["tool_input_text"], "date");
        assert_eq!(result.rows[1]["tool_input_text"], "a".repeat(8192));
        assert_eq!(result.rows[2]["content_text"], "b".repeat(8192));
        assert_eq!(result.rows[0]["thread_id"], "thread");
        assert!(cache.cache_bytes >= size_of::<RenderRecord>() + "datethread".len());
        assert!(cache.cache_bytes <= cache.max_bytes);
        assert!(cache.entries.contains_key(&small));
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.fifo.len(), 1);
    }
}
