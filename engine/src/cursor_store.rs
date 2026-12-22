//! Read-only, source-faithful Cursor `store.db` capture.
//!
//! Cursor's durable transcript is a content-addressed SQLite store. This
//! module deliberately captures the whole observed logical store before any
//! renderer decides which message or block shapes it understands. The emitted
//! records are deterministic wrappers around exact SQLite values, so unknown
//! Cursor material remains re-renderable evidence instead of a decode failure.
//!
//! # What Cursor writes to disk (reverse engineered; nothing upstream documents it)
//!
//! Per conversation, keyed by a stable `conversationUuid` (Cursor calls it
//! `agentId`):
//!
//! ```text
//! ~/.cursor/chats/<workspaceHash>/<conversationUuid>/
//!     meta.json          {schemaVersion, createdAtMs, title, updatedAtMs}
//!     store.db           SQLite content-addressed blob DAG: the real transcript
//!     store.db-wal/-shm  present for a live session
//!     prompt_history.json  what a person typed (see `CursorPromptHistory`)
//! ~/.cursor/projects/<workspaceSlug>/agent-transcripts/<conversationUuid>/<conversationUuid>.jsonl
//!     LOSSY projection; raw evidence only, never the render source
//! ~/.cursor/ai-tracking/ai-code-tracking.db   conversation_summaries (title, model, mode)
//! ```
//!
//! The agent-transcripts JSONL holds only `user`/`assistant` messages with
//! `text` and `tool_use` blocks plus `{"type":"turn_ended","status":...}`
//! lines: no `tool_result`, no timestamps, no reasoning, no `tool_call_id`.
//! Measured on one live Helm session (2026-09): 265 `tool_use` in both
//! sources, but 0 vs 265 `tool_result`, 0 vs 90 typed reasoning blocks, and one
//! distinct event time across 2h11m. That is why the store is the only render
//! authority (see `cursor_projection_is_raw_only`).
//!
//! `store.db` has two tables: `meta(key TEXT PRIMARY KEY, value TEXT)` and
//! `blobs(id TEXT PRIMARY KEY, data BLOB)` where `id` is the sha256 hex of
//! `data`. `meta['0']` is a hex-encoded JSON string holding the session root:
//! `agentId`, `latestRootBlobId`, `name`, `mode`, `createdAt` (epoch ms),
//! `lastUsedModel`, and on newer stores `isRunEverything` and `approvalMode`
//! (older ones omit them).
//!
//! The root blob is protobuf. Only the fields this module reads are
//! load-bearing; the others are preserved as raw bytes and never interpreted:
//!
//! | field | meaning |
//! | --- | --- |
//! | 1 | repeated 32-byte message-blob ids, in transcript order |
//! | 13 | repeated 32-byte compaction-archive ids, oldest first |
//! | 3, 8 | repeated ids on longer sessions (8 looks like a parent/branch-head chain); meaning unproven |
//! | 5, 10, 15, 18 | small metadata, flags, per-turn context (nested protobuf of file paths) |
//! | 9 | workspace: a 32-byte id on newer stores, `file://<path>` text on older ones |
//!
//! A naive wire parser (varints and length-delimited fields, error on any
//! other wire type) extracts field 1; no `.proto` is needed.
//!
//! Each field 1 id resolves to a complete UTF-8 JSON message
//! (`{"role": "system"|"user"|"assistant"|"tool", "content": ...}`). Its first
//! byte is `{` (0x7b), which a protobuf parser misreads as field 15 with wire
//! type 3 (start-group): that is a trap, not the encoding. Block types are
//! hyphenated (`text`, `reasoning`, `redacted-reasoning`, `tool-call`,
//! `tool-result`), not Anthropic's `tool_use`. Calls and results pair on
//! `toolCallId`, and the `tool` message's top-level `id` equals it, so no
//! synthetic ids are needed. Several `tool-call` blocks in one assistant
//! message each get their own `tool` message, in order, right after it.
//!
//! Cursor also writes its own text into `role="user"` records: harness
//! preambles and auto-continuations wrapped in the same `<user_query>` envelope
//! as a real prompt (see `CURSOR_INJECTION_TAGS` and `CursorPromptHistory`).
//! `prompt_history.json` elides pastes as `[Pasted text #1 +83 lines]` while
//! the store holds them expanded.
//!
//! Legacy stores (pre-2026, composer-1) chunk message content into protobuf
//! group blobs (field 15, wire type 3) with the JSON split across repeated
//! field 4 fragments. They are not decoded: a blob that does not parse as a
//! JSON message is skipped by the renderer.
//!
//! Messages carry no timestamps, but the root also lists the turns (field 8),
//! and there each prompt, reply, thought and tool call has its own epoch-ms
//! clock (`CursorStep`; measured on Grok 2.0.25 and December 2026 Cursor
//! stores, absent from Cursor stores a 2026-06-30 spike checked). Order still
//! comes from root field 1; `cursor_message_clocks` gives each message the
//! clock of the step it matches. Without one, a user prompt takes its own
//! `<timestamp>` stamp, sharpened by `prompt_history`-style receipts, and any
//! other message follows the one before it by a millisecond. Never fabricate
//! per-event times beyond that. Merging the JSONL for timing was rejected: it
//! adds no timing and drops data.
//!
//! Identity is `conversationUuid` / `meta['0'].agentId`. Paths, workspace hash,
//! title and "newest store after launch" are diagnostics, never identity or
//! binding proof. Capture is source fidelity: every `meta` value and `blobs`
//! row is kept as exact bytes, including rows no decoder understands.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::import_scope::ImportScope;
#[cfg(test)]
use crate::state::file_identity::identity_from_metadata;

/// The provider id Grok Build sessions ship under.
pub const GROK_PROVIDER: &str = "grok";

/// Whether `provider` writes Cursor's agent-harness store, so its sessions
/// take the record-ordinal store path: Cursor's own CLI, and Grok Build 2.x,
/// which runs Cursor's agent harness under a new name and home.
pub fn is_cursor_harness_provider(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("cursor") || provider.eq_ignore_ascii_case(GROK_PROVIDER)
}

/// The `ItemTable` row holding a Grok session's identity and current root.
const GROK_SESSION_MANIFEST_KEY: &str = "agentHost:sessionManifest";

/// Which product wrote a Cursor-harness store, and so where its rows live.
///
/// The transcript inside is the same either way: one protobuf root blob whose
/// field 1 lists JSON message blobs, every blob id the sha256 of its bytes.
/// Measured on Grok 2.0.25 (2026-12-20): same message and block shapes, same
/// `providerOptions.cursor`, same root fields, same tool names. Only the
/// container differs, and the file name tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreLayout {
    /// Cursor CLI: `<cursor home>/chats/<workspace hash>/<conversation>/store.db`
    /// with tables `meta` (root metadata at hex JSON `meta['0']`) and
    /// `blobs(id, data)`.
    CursorChats,
    /// Grok Build 2.x: `<grok home>/agent-host/sessions/<session>/session.sqlite`
    /// with tables `ItemTable` (root metadata at JSON
    /// `agentHost:sessionManifest`) and `cursorDiskKV`, each blob keyed
    /// `agentKv:blob:<id>`. Grok's prompts carry no `<timestamp>` stamp.
    GrokAgentHost,
}

impl StoreLayout {
    pub fn for_path(path: &Path) -> Option<Self> {
        match path.file_name()?.to_str()? {
            "store.db" => Some(Self::CursorChats),
            "session.sqlite" => Some(Self::GrokAgentHost),
            _ => None,
        }
    }

    pub fn provider(self) -> &'static str {
        match self {
            Self::CursorChats => "cursor",
            Self::GrokAgentHost => GROK_PROVIDER,
        }
    }

    /// Whether Longhouse can launch and claim this store's sessions. Only
    /// Cursor's are; a Grok session is always observed (Shadow).
    pub fn is_managed(self) -> bool {
        self == Self::CursorChats
    }

    pub fn opaque_source_id(self, conversation_uuid: &str) -> String {
        match self {
            Self::CursorChats => cursor_opaque_source_id(conversation_uuid),
            Self::GrokAgentHost => format!("grok-store-v1:{conversation_uuid}"),
        }
    }

    /// The Longhouse session a store's conversation becomes. Grok's namespace
    /// is its own, so a Grok session that continues a Cursor chat under the
    /// same id is a second session, never a second source for the first.
    pub fn longhouse_session_id(self, conversation_uuid: &str) -> String {
        match self {
            Self::CursorChats => longhouse_session_id_for_cursor(conversation_uuid),
            Self::GrokAgentHost => Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("{GROK_PROVIDER}:{conversation_uuid}").as_bytes(),
            )
            .to_string(),
        }
    }

    /// The key the per-conversation root bookkeeping (`cursor_store_root`) is
    /// held under. Cursor keeps its bare id, which existing rows use.
    pub fn conversation_key(self, conversation_uuid: &str) -> String {
        match self {
            Self::CursorChats => conversation_uuid.to_string(),
            Self::GrokAgentHost => format!("{GROK_PROVIDER}:{conversation_uuid}"),
        }
    }

    fn meta_rows_sql(self) -> &'static str {
        match self {
            Self::CursorChats => "SELECT key, value FROM meta ORDER BY key",
            Self::GrokAgentHost => "SELECT key, value FROM ItemTable ORDER BY key",
        }
    }

    fn blob_by_id_sql(self) -> &'static str {
        match self {
            Self::CursorChats => "SELECT id, data FROM blobs WHERE id = ?1",
            Self::GrokAgentHost => {
                "SELECT substr(key, 14), value FROM cursorDiskKV WHERE key = 'agentKv:blob:' || ?1"
            }
        }
    }

    /// One page of blobs after `?1` (or from the head), in id order. Grok's
    /// keys share one prefix, so key order is id order; `;` sorts right
    /// after `:` and bounds the prefix range.
    fn blob_page_sql(self) -> &'static str {
        match self {
            Self::CursorChats => {
                "SELECT id, data FROM blobs WHERE id > COALESCE(?1, '') ORDER BY id LIMIT ?2"
            }
            Self::GrokAgentHost => {
                "SELECT substr(key, 14), value FROM cursorDiskKV \
                 WHERE key > 'agentKv:blob:' || COALESCE(?1, '') AND key < 'agentKv:blob;' \
                 ORDER BY key LIMIT ?2"
            }
        }
    }

    #[cfg(test)]
    fn all_blobs_sql(self) -> &'static str {
        match self {
            Self::CursorChats => "SELECT id, data FROM blobs ORDER BY id",
            Self::GrokAgentHost => {
                "SELECT substr(key, 14), value FROM cursorDiskKV \
                 WHERE key > 'agentKv:blob:' AND key < 'agentKv:blob;' ORDER BY key"
            }
        }
    }

    /// The conversation's identity, current root and creation time.
    fn root_metadata(self, meta_rows: &[CursorStoreMetaRow]) -> Result<RootMetadata> {
        match self {
            Self::CursorChats => {
                let row = meta_rows
                    .iter()
                    .find(|row| row.key == "0")
                    .context("Cursor store has no meta['0'] root metadata")?;
                let value = decode_root_metadata(&row.value_bytes)?;
                Ok(RootMetadata {
                    conversation_uuid: required_string(&value, "agentId")?,
                    root_blob_id: optional_string(&value, "latestRootBlobId"),
                    created_at_ms: value.get("createdAt").and_then(Value::as_i64),
                })
            }
            Self::GrokAgentHost => {
                let row = meta_rows
                    .iter()
                    .find(|row| row.key == GROK_SESSION_MANIFEST_KEY)
                    .context("Grok store has no agentHost:sessionManifest")?;
                let value: Value = serde_json::from_slice(&row.value_bytes)
                    .context("parsing Grok agentHost:sessionManifest JSON")?;
                Ok(RootMetadata {
                    conversation_uuid: required_string(&value, "sessionId")?,
                    root_blob_id: optional_string(&value, "latestRootBlobIdHex"),
                    created_at_ms: value.get("createdAtMs").and_then(Value::as_i64),
                })
            }
        }
    }
}

struct RootMetadata {
    conversation_uuid: String,
    root_blob_id: Option<String>,
    created_at_ms: Option<i64>,
}

fn store_layout(path: &Path) -> Result<StoreLayout> {
    StoreLayout::for_path(path)
        .with_context(|| format!("{} is not a Cursor-harness store", path.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorStoreSnapshot {
    pub conversation_uuid: String,
    pub root_blob_id: Option<String>,
    pub created_at_ms: Option<i64>,
    pub updated_at_ms: Option<i64>,
    pub meta_rows: Vec<CursorStoreMetaRow>,
    pub blob_rows: Vec<CursorStoreBlobRow>,
    /// The conversation order (`cursor_conversation_order`): every compaction
    /// archive's messages and summary, then the current root's messages.
    pub root_message_blob_ids: RootMessageBlobIds,
    /// The compaction archives (root field 13, oldest first) that order was
    /// built from; their blob rows are in `blob_rows`.
    pub compaction_archive_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorStoreMetaRow {
    pub key: String,
    pub value_bytes: Vec<u8>,
    pub value_storage_class: SqliteStorageClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorStoreBlobRow {
    pub id: String,
    pub data_bytes: Vec<u8>,
    pub data_storage_class: SqliteStorageClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteStorageClass {
    Text,
    Blob,
}

impl SqliteStorageClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Blob => "blob",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootMessageBlobIds {
    Parsed(Vec<String>),
    Unavailable { reason: String },
}

#[derive(Debug, Clone)]
pub struct CursorStoreRawSnapshot {
    pub conversation_uuid: String,
    pub root_blob_id: Option<String>,
    pub store_incarnation: String,
    pub created_at_ms: Option<i64>,
    pub root_message_blob_ids: RootMessageBlobIds,
    #[allow(dead_code)]
    pub source_revision: String,
    pub records: Vec<Vec<u8>>,
}

#[derive(Serialize)]
struct RawMetaRecord<'a> {
    v: u8,
    kind: &'static str,
    conversation_uuid: &'a str,
    store_incarnation: &'a str,
    meta_key: &'a str,
    meta_value_bytes_b64: String,
    meta_value_storage_class: &'static str,
}

#[derive(Serialize)]
struct RawBlobRecord<'a> {
    v: u8,
    kind: &'static str,
    conversation_uuid: &'a str,
    store_incarnation: &'a str,
    blob_id: &'a str,
    blob_bytes_b64: String,
    blob_storage_class: &'static str,
}

#[derive(Serialize)]
struct RawRootObservationRecord<'a> {
    v: u8,
    kind: &'static str,
    conversation_uuid: &'a str,
    store_incarnation: &'a str,
    root_blob_id: &'a str,
    root_blob_bytes_b64: String,
    root_blob_storage_class: &'static str,
}

#[derive(Serialize)]
struct RawRootReferenceRecord<'a> {
    v: u8,
    kind: &'static str,
    conversation_uuid: &'a str,
    store_incarnation: &'a str,
    root_blob_id: &'a str,
    blob_id: &'a str,
    blob_bytes_b64: String,
    blob_storage_class: &'static str,
}

/// The exact `blob` record the blob walker emits for `row`. A capture that
/// writes this record ahead of the walker makes the walker skip the blob, since
/// records are deduplicated by their bytes.
pub fn blob_record(
    conversation_uuid: &str,
    store_incarnation: &str,
    row: &CursorStoreBlobRow,
) -> Result<Vec<u8>> {
    serde_json::to_vec(&RawBlobRecord {
        v: 1,
        kind: "blob",
        conversation_uuid,
        store_incarnation,
        blob_id: &row.id,
        blob_bytes_b64: BASE64_STANDARD.encode(&row.data_bytes),
        blob_storage_class: row.data_storage_class.as_str(),
    })
    .context("encoding Cursor blob record")
}

pub fn root_reference_records(
    snapshot: &CursorStoreSnapshot,
    store_incarnation: &str,
    blob_ids: &[String],
) -> Result<Vec<Vec<u8>>> {
    let Some(root_blob_id) = snapshot.root_blob_id.as_deref() else {
        return Ok(Vec::new());
    };
    blob_ids
        .iter()
        .filter_map(|blob_id| {
            snapshot
                .blob_rows
                .iter()
                .find(|row| row.id == *blob_id)
                .map(|row| (blob_id, row))
        })
        .map(|(blob_id, row)| {
            serde_json::to_vec(&RawRootReferenceRecord {
                v: 1,
                kind: "root_reference",
                conversation_uuid: &snapshot.conversation_uuid,
                store_incarnation,
                root_blob_id,
                blob_id,
                blob_bytes_b64: BASE64_STANDARD.encode(&row.data_bytes),
                blob_storage_class: row.data_storage_class.as_str(),
            })
            .context("encoding Cursor root reference record")
        })
        .collect()
}

/// Read the Cursor store through SQLite's WAL-aware read-only URI mode.
///
/// This never checkpoints or changes Cursor's database: a live interactive
/// session flushes `store.db` per turn and Cursor owns the WAL. A malformed root is a
/// renderer concern, not a source-capture failure: the raw meta/blob rows are
/// still returned with an explicit ordering gap.
#[cfg(test)]
pub fn read_cursor_store(path: &Path) -> Result<CursorStoreSnapshot> {
    let layout = store_layout(path)?;
    let mut conn = open_readonly(path)?;
    // Keep `meta` and `blobs` in one WAL-consistent snapshot. In autocommit
    // mode SQLite could otherwise advance between the two SELECTs while
    // cursor-agent is writing a new root.
    let snapshot = conn.transaction()?;
    let meta_rows = read_meta_rows(&snapshot, layout)?;
    let RootMetadata {
        conversation_uuid,
        root_blob_id,
        created_at_ms,
    } = layout.root_metadata(&meta_rows)?;
    let updated_at_ms = cursor_updated_at_ms(path, created_at_ms);
    let blob_rows = read_blob_rows(&snapshot, layout)?;
    let (root_message_blob_ids, archive_rows) = match root_blob_id.as_deref() {
        Some(root_blob_id) => match blob_rows.iter().find(|row| row.id == root_blob_id) {
            Some(root_blob) => root_ordering(&root_blob.data_bytes, |id| {
                Ok(blob_rows.iter().find(|row| row.id == id).cloned())
            })?,
            None => (
                RootMessageBlobIds::Unavailable {
                    reason: format!("Cursor root blob {root_blob_id} is missing from blobs"),
                },
                Vec::new(),
            ),
        },
        None => (
            RootMessageBlobIds::Unavailable {
                reason: "Cursor meta['0'] has no latestRootBlobId".to_string(),
            },
            Vec::new(),
        ),
    };
    snapshot.commit()?;
    Ok(CursorStoreSnapshot {
        conversation_uuid,
        root_blob_id,
        created_at_ms,
        updated_at_ms,
        meta_rows,
        blob_rows,
        root_message_blob_ids,
        compaction_archive_ids: archive_rows.into_iter().map(|row| row.id).collect(),
    })
}

/// One timed step of a turn, from the turn list in root field 8. Text is as
/// the provider recorded it: a prompt as typed, without its envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorStep {
    Prompt {
        text: String,
        at_ms: i64,
    },
    /// A reply or a thought, at the moment it was complete.
    Text {
        text: String,
        at_ms: i64,
    },
    Tool {
        call_id: String,
        started_at_ms: i64,
        completed_at_ms: Option<i64>,
    },
}

/// What `cursor_message_clocks` reads: the conversation's messages by blob id
/// and every timed step, oldest first.
#[derive(Debug, Default)]
pub(crate) struct CursorClockInputs {
    pub messages: HashMap<String, Vec<u8>>,
    pub steps: Vec<CursorStep>,
}

/// Read the messages in `message_ids` and the steps of the root's turns in one
/// snapshot. Both are looked up by id: a store keeps every root it ever wrote,
/// and those are not read. A turn list this reader does not understand leaves
/// no steps, never an error, since a clock only enriches the capture.
pub(crate) fn read_cursor_clock_inputs(
    path: &Path,
    root_blob_id: Option<&str>,
    message_ids: &[String],
) -> Result<CursorClockInputs> {
    let layout = store_layout(path)?;
    let mut conn = open_readonly(path)?;
    let snapshot = conn.transaction()?;
    let mut inputs = CursorClockInputs::default();
    for id in message_ids {
        if !inputs.messages.contains_key(id) {
            if let Some(row) = read_blob_row(&snapshot, layout, id)? {
                inputs.messages.insert(row.id, row.data_bytes);
            }
        }
    }
    if let Some(root_blob_id) = root_blob_id {
        let read = |id: &str| -> Result<Option<Vec<u8>>> {
            Ok(read_blob_row(&snapshot, layout, id)?.map(|row| row.data_bytes))
        };
        inputs.steps = read_turn_steps(root_blob_id, read).unwrap_or_else(|error| {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "Cursor turn list does not parse; its messages keep coarse clocks"
            );
            Vec::new()
        });
    }
    snapshot.commit()?;
    Ok(inputs)
}

/// Root field 8 lists the turns, oldest first. A turn's field 1 is an agent
/// turn: field 1 names the user message blob, field 2 each step blob in order,
/// and field 17 the turn's own clock (3 started, 4 ended).
fn read_turn_steps(
    root_blob_id: &str,
    read_blob: impl Fn(&str) -> Result<Option<Vec<u8>>>,
) -> Result<Vec<CursorStep>> {
    let Some(root) = read_blob(root_blob_id)? else {
        return Ok(Vec::new());
    };
    let mut steps = Vec::new();
    for (_, turn_id) in blob_id_fields(&root, "root", &[8])? {
        let Some(turn_bytes) = read_blob(&turn_id)? else {
            continue;
        };
        let Some(turn) = proto_message(&proto_fields(&turn_bytes)?, 1) else {
            continue;
        };
        let turn_started_at = proto_message(&turn, 17).and_then(|clock| proto_clock(&clock, 3));
        for (field, value) in &turn {
            let (1 | 2, ProtoValue::Bytes(id)) = (field, value) else {
                continue;
            };
            let Some(bytes) = read_blob(&hex_bytes(id))? else {
                continue;
            };
            let fields = proto_fields(&bytes)?;
            steps.extend(if *field == 1 {
                prompt_step(&fields, turn_started_at)
            } else {
                turn_step(&fields)
            });
        }
    }
    Ok(steps)
}

fn prompt_step(fields: &ProtoFields<'_>, turn_started_at: Option<i64>) -> Option<CursorStep> {
    Some(CursorStep::Prompt {
        text: proto_text(fields, 1)?,
        at_ms: proto_clock(fields, 25).or(turn_started_at)?,
    })
}

/// A step is one of: a reply (field 1: text 1, started 2, completed 3), a tool
/// call (field 2: call id 57, started 59, completed 60) or a thought (field 3:
/// text 1, started 3, completed 4). Older Cursor stores have no reply end.
fn turn_step(fields: &ProtoFields<'_>) -> Option<CursorStep> {
    if let Some(tool) = proto_message(fields, 2) {
        return Some(CursorStep::Tool {
            call_id: proto_text(&tool, 57)?,
            started_at_ms: proto_clock(&tool, 59)?,
            completed_at_ms: proto_clock(&tool, 60),
        });
    }
    let (text, started, completed) = match proto_message(fields, 1) {
        Some(reply) => (reply, 2, 3),
        None => (proto_message(fields, 3)?, 3, 4),
    };
    Some(CursorStep::Text {
        at_ms: proto_clock(&text, completed).or_else(|| proto_clock(&text, started))?,
        text: proto_text(&text, 1)?,
    })
}

/// Read only metadata, the current root blob and the compaction archives it
/// lists. Referenced messages are loaded separately only when a root extension
/// needs an explicit reference record; raw source capture uses the paged
/// visitor below. The archives sit in `blob_rows` after the root, so a capture
/// records them ahead of the root observation that names them.
pub fn read_cursor_render_snapshot(path: &Path) -> Result<CursorStoreSnapshot> {
    let layout = store_layout(path)?;
    let mut conn = open_readonly(path)?;
    let snapshot = conn.transaction()?;
    let meta_rows = read_meta_rows(&snapshot, layout)?;
    let RootMetadata {
        conversation_uuid,
        root_blob_id,
        created_at_ms,
    } = layout.root_metadata(&meta_rows)?;
    let updated_at_ms = cursor_updated_at_ms(path, created_at_ms);
    let mut blob_rows = Vec::new();
    let mut compaction_archive_ids = Vec::new();
    let root_message_blob_ids = match root_blob_id.as_deref() {
        Some(root_id) => match read_blob_row(&snapshot, layout, root_id)? {
            Some(root_blob) => {
                let (ordering, archive_rows) = root_ordering(&root_blob.data_bytes, |id| {
                    read_blob_row(&snapshot, layout, id)
                })?;
                blob_rows.push(root_blob);
                compaction_archive_ids = archive_rows.iter().map(|row| row.id.clone()).collect();
                blob_rows.extend(archive_rows);
                ordering
            }
            None => RootMessageBlobIds::Unavailable {
                reason: format!("Cursor root blob {root_id} is missing from blobs"),
            },
        },
        None => RootMessageBlobIds::Unavailable {
            reason: "Cursor meta['0'] has no latestRootBlobId".to_string(),
        },
    };
    snapshot.commit()?;
    Ok(CursorStoreSnapshot {
        conversation_uuid,
        root_blob_id,
        created_at_ms,
        updated_at_ms,
        meta_rows,
        blob_rows,
        root_message_blob_ids,
        compaction_archive_ids,
    })
}

/// The conversation order of a root, and the compaction archive rows it was
/// built from. A root that does not parse has no order; an archive the store
/// lacks or that does not parse is left out, and the host, told which
/// archives were used, leaves it out too.
fn root_ordering(
    root_bytes: &[u8],
    mut read_blob: impl FnMut(&str) -> Result<Option<CursorStoreBlobRow>>,
) -> Result<(RootMessageBlobIds, Vec<CursorStoreBlobRow>)> {
    let root_ids = match parse_root_message_blob_ids(root_bytes) {
        Ok(ids) => ids,
        Err(error) => {
            return Ok((
                RootMessageBlobIds::Unavailable {
                    reason: error.to_string(),
                },
                Vec::new(),
            ))
        }
    };
    // A field 13 this reader does not understand leaves the root's own order,
    // as before archives were read.
    let archive_ids = parse_root_compaction_archive_ids(root_bytes).unwrap_or_else(|error| {
        tracing::warn!(error = %error, "Cursor root field 13 does not parse; no compaction history");
        Vec::new()
    });
    let mut archives = Vec::with_capacity(archive_ids.len());
    let mut archive_rows = Vec::with_capacity(archive_ids.len());
    for archive_id in &archive_ids {
        let Some(row) = read_blob(archive_id)? else {
            tracing::warn!(
                archive_id,
                "Cursor compaction archive is missing from blobs; its history is left out"
            );
            continue;
        };
        match parse_compaction_archive(&row.data_bytes) {
            Ok(archive) => {
                archives.push(archive);
                archive_rows.push(row);
            }
            Err(error) => tracing::warn!(
                archive_id,
                error = %error,
                "Cursor compaction archive does not parse; its history is left out"
            ),
        }
    }
    Ok((
        RootMessageBlobIds::Parsed(cursor_conversation_order(&archives, &root_ids)),
        archive_rows,
    ))
}

pub fn read_cursor_blob_rows(path: &Path, blob_ids: &[String]) -> Result<Vec<CursorStoreBlobRow>> {
    const MAX_REFERENCE_ROWS: usize = 256;
    if blob_ids.len() > MAX_REFERENCE_ROWS {
        anyhow::bail!("Cursor root extension exceeds the bounded reference capture limit");
    }
    let layout = store_layout(path)?;
    let mut conn = open_readonly(path)?;
    let snapshot = conn.transaction()?;
    let mut rows = Vec::with_capacity(blob_ids.len());
    for blob_id in blob_ids {
        if let Some(row) = read_blob_row(&snapshot, layout, blob_id)? {
            rows.push(row);
        }
    }
    snapshot.commit()?;
    Ok(rows)
}

#[cfg(test)]
thread_local! {
    /// Blob pages read from a Cursor store on this thread, so a test can say a
    /// scan pass did not open one.
    pub(crate) static BLOB_PAGE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// Times a Cursor store was opened for reading on this thread, for any
    /// reason: a scan pass over a store that did not move must not open it.
    pub(crate) static STORE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorBlobVisit {
    pub last_blob_id: Option<String>,
    pub has_more: bool,
}

/// Visit exact generic blob wrappers through one WAL-consistent cursor without
/// retaining the table in memory. Returning false stops at the current row and
/// reports that source rows remain.
///
/// The hash-sorted cursor is retained only while a page is full or a bounded
/// callback stops early. A short page proves EOF; clearing the cursor there
/// makes the next externally-triggered capture restart at the head, so a later
/// lower-sorting content hash cannot remain stranded behind a stale mark.
pub fn visit_cursor_blob_records(
    path: &Path,
    conversation_uuid: &str,
    store_incarnation: &str,
    after_blob_id: Option<&str>,
    max_rows: usize,
    mut visitor: impl FnMut(Vec<u8>) -> Result<bool>,
) -> Result<CursorBlobVisit> {
    #[cfg(test)]
    BLOB_PAGE_READS.with(|reads| reads.set(reads.get() + 1));
    let layout = store_layout(path)?;
    let mut conn = open_readonly(path)?;
    let snapshot = conn.transaction()?;
    // `usize::MAX` means the whole store; SQLite's LIMIT tops out at i64::MAX.
    let maximum = i64::try_from(max_rows).unwrap_or(i64::MAX);
    let mut statement = snapshot.prepare(layout.blob_page_sql())?;
    let mut rows = statement.query(rusqlite::params![after_blob_id, maximum])?;
    let mut last_blob_id = after_blob_id.map(str::to_owned);
    let mut visited = 0usize;
    while let Some(row) = rows.next()? {
        let (data_bytes, data_storage_class) = sqlite_bytes(row.get_ref(1)?)?;
        let blob_id: String = row.get(0)?;
        let blob_row = CursorStoreBlobRow {
            id: blob_id,
            data_bytes: data_bytes.to_vec(),
            data_storage_class,
        };
        let record = blob_record(conversation_uuid, store_incarnation, &blob_row)?;
        let blob_id = blob_row.id;
        if !visitor(record)? {
            drop(rows);
            drop(statement);
            snapshot.commit()?;
            return Ok(CursorBlobVisit {
                last_blob_id,
                has_more: true,
            });
        }
        last_blob_id = Some(blob_id);
        visited += 1;
    }
    drop(rows);
    drop(statement);
    snapshot.commit()?;
    Ok(CursorBlobVisit {
        // A short page is the only bounded proof that the hash-sorted walk
        // reached EOF. Do not persist its high-water ID: the next external
        // capture must restart at the head to see lower IDs inserted later.
        last_blob_id: if visited == max_rows {
            last_blob_id
        } else {
            None
        },
        has_more: visited == max_rows,
    })
}

/// Return deterministic raw storage-v2 records for all observed Cursor data.
///
/// Root observation is intentionally separate from its generic blob record:
/// the same exact root bytes are durable evidence of the ordering snapshot
/// without assigning meaning to unknown protobuf fields.
#[cfg(test)]
pub fn cursor_store_raw_snapshot(path: &Path) -> Result<CursorStoreRawSnapshot> {
    let metadata = path
        .metadata()
        .with_context(|| format!("reading Cursor store metadata {}", path.display()))?;
    let store_incarnation =
        identity_from_metadata(&metadata).context("Cursor store has no stable file incarnation")?;
    let snapshot = read_cursor_store(path)?;
    cursor_store_raw_snapshot_from(&snapshot, store_incarnation)
}

/// Build raw wrappers from the exact readable snapshot used by the renderer.
/// Callers that need both views must use this seam so a concurrent Cursor WAL
/// commit cannot mix roots and blobs from different SQLite snapshots.
pub fn cursor_store_raw_snapshot_from(
    snapshot: &CursorStoreSnapshot,
    store_incarnation: String,
) -> Result<CursorStoreRawSnapshot> {
    let mut records = Vec::with_capacity(snapshot.meta_rows.len() + snapshot.blob_rows.len() + 1);
    for row in &snapshot.meta_rows {
        records.push(serde_json::to_vec(&RawMetaRecord {
            v: 1,
            kind: "meta",
            conversation_uuid: &snapshot.conversation_uuid,
            store_incarnation: &store_incarnation,
            meta_key: &row.key,
            meta_value_bytes_b64: BASE64_STANDARD.encode(&row.value_bytes),
            meta_value_storage_class: row.value_storage_class.as_str(),
        })?);
    }
    for row in &snapshot.blob_rows {
        records.push(serde_json::to_vec(&RawBlobRecord {
            v: 1,
            kind: "blob",
            conversation_uuid: &snapshot.conversation_uuid,
            store_incarnation: &store_incarnation,
            blob_id: &row.id,
            blob_bytes_b64: BASE64_STANDARD.encode(&row.data_bytes),
            blob_storage_class: row.data_storage_class.as_str(),
        })?);
    }
    if let Some((root_blob_id, root_blob)) = snapshot.root_blob_id.as_deref().and_then(|root_id| {
        snapshot
            .blob_rows
            .iter()
            .find(|row| row.id == root_id)
            .map(|row| (root_id, row))
    }) {
        records.push(serde_json::to_vec(&RawRootObservationRecord {
            v: 1,
            kind: "root_observation",
            conversation_uuid: &snapshot.conversation_uuid,
            store_incarnation: &store_incarnation,
            root_blob_id,
            root_blob_bytes_b64: BASE64_STANDARD.encode(&root_blob.data_bytes),
            root_blob_storage_class: root_blob.data_storage_class.as_str(),
        })?);
    }
    Ok(CursorStoreRawSnapshot {
        conversation_uuid: snapshot.conversation_uuid.clone(),
        root_blob_id: snapshot.root_blob_id.clone(),
        store_incarnation,
        created_at_ms: snapshot.created_at_ms,
        root_message_blob_ids: snapshot.root_message_blob_ids.clone(),
        source_revision: revision_for_records(&records),
        records,
    })
}

pub fn cursor_opaque_source_id(conversation_uuid: &str) -> String {
    format!("cursor-store-v1:{conversation_uuid}")
}

/// A Cursor-harness store database: Cursor's `store.db` or Grok's
/// `session.sqlite` (`StoreLayout`).
pub fn is_cursor_store_database_path(path: &Path) -> bool {
    StoreLayout::for_path(path).is_some()
}

/// The working directory a store's `meta.json` sidecar names: Cursor writes
/// `cwd`, Grok writes `workspacePaths` (the first is the one it was started in).
fn sidecar_cwd(sidecar: &Value) -> Option<String> {
    let cwd = sidecar
        .get("cwd")
        .and_then(Value::as_str)
        .or_else(|| sidecar.get("workspacePaths")?.as_array()?.first()?.as_str())?;
    let cwd = cwd.trim();
    (!cwd.is_empty()).then(|| cwd.to_string())
}

/// Cursor's provider-written sidecar records store progress, unlike filesystem
/// mtimes, which also change when an archive is copied or imported.
fn cursor_updated_at_ms(db_path: &Path, created_at_ms: Option<i64>) -> Option<i64> {
    let bytes = std::fs::read(db_path.parent()?.join("meta.json")).ok()?;
    let metadata: Value = serde_json::from_slice(&bytes).ok()?;
    if metadata.get("schemaVersion").and_then(Value::as_u64) != Some(1)
        || metadata.get("createdAtMs").and_then(Value::as_i64) != created_at_ms
        || created_at_ms.is_none()
    {
        return None;
    }
    metadata.get("updatedAtMs").and_then(Value::as_i64)
}

pub(crate) fn cursor_session_timestamps(
    created_at_ms: Option<i64>,
    updated_at_ms: Option<i64>,
    evidence: Option<&crate::cursor_visibility::CursorVisibilityEvidence>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let started_at = created_at_ms
        .and_then(DateTime::from_timestamp_millis)
        .or_else(|| evidence.and_then(|evidence| evidence.first_activity_at))?;
    let last_activity_at = updated_at_ms
        .and_then(DateTime::from_timestamp_millis)
        .into_iter()
        .chain(evidence.and_then(|evidence| evidence.last_activity_at))
        .max()
        .unwrap_or(started_at)
        .max(started_at);
    Some((started_at, last_activity_at))
}

/// The JSONL projection and store describe the same provider conversation.
/// Recover its clock once per parse; missing per-message times remain coarse
/// session-start ordering anchors, never the time Longhouse reads the archive.
pub(crate) fn cursor_transcript_timestamps(path: &Path) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if !path
        .components()
        .any(|part| part.as_os_str() == "agent-transcripts")
    {
        return None;
    }
    let conversation_id = path.file_stem().and_then(|value| value.to_str())?;
    if Uuid::parse_str(conversation_id).is_err() {
        return None;
    }
    let snapshot = crate::cursor_visibility::configured_cursor_store(conversation_id)
        .and_then(|store| {
            read_cursor_render_snapshot(&store)
                .inspect_err(|error| {
                    tracing::warn!(
                        path = %store.display(),
                        error = %error,
                        "Ignoring unreadable optional Cursor store clock; preserving JSONL archival"
                    );
                })
                .ok()
        })
        .filter(|snapshot| snapshot.conversation_uuid == conversation_id);
    // These clocks enrich an independently readable JSONL source. A failure
    // must not turn optional provider evidence into an archive prerequisite.
    // Log once per failed evidence source per parse, never once per message.
    let evidence =
        crate::cursor_launch_binding::launch_binding_state_for_conversation(conversation_id)
            .and_then(|binding| match binding {
                crate::cursor_launch_binding::CursorLaunchBindingState::Managed(binding) => {
                    crate::cursor_visibility::load_cursor_visibility_evidence(
                        &binding.session_id,
                        conversation_id,
                    )
                }
                _ => Ok(None),
            })
            .inspect_err(|error| {
                tracing::warn!(
                    conversation_id,
                    error = %error,
                    "Ignoring unreadable optional Cursor receipt clock; preserving JSONL archival"
                );
            })
            .ok()
            .flatten();
    cursor_session_timestamps(
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.created_at_ms),
        snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.updated_at_ms),
        evidence.as_ref(),
    )
}

/// Workspace facts for a Cursor session, read from the sidecar Cursor writes
/// next to `store.db`.
///
/// Cursor keeps the working directory in `meta.json` beside the store rather
/// than anywhere inside the transcript, so a parser that only reads `store.db`
/// can never attribute the session. `{"schemaVersion":1,...,"cwd":"/abs/path"}`
/// is the whole contract we depend on; anything else about the file is ignored.
///
/// Returns `(cwd, project, git_repo)`. A missing or malformed sidecar yields
/// `None` rather than an error: an unattributed session is the status quo, and
/// is preferable to failing an otherwise healthy ingest.
pub fn cursor_workspace_facts(db_path: &Path) -> Option<(String, Option<String>, Option<String>)> {
    let sidecar = db_path.parent()?.join("meta.json");
    let raw = std::fs::read_to_string(&sidecar).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let cwd = sidecar_cwd(&parsed)?;
    let (project, git_repo) = crate::pipeline::parser::resolve_git_info(Path::new(&cwd));
    Some((cwd, project, git_repo))
}

/// Whether a Cursor source is inside the machine's import scope.
///
/// Cursor keeps one `store.db` per conversation, with a `meta.json` beside it,
/// and writes a projection of the same conversation to
/// `projects/<workspace>/agent-transcripts/<id>/<id>.jsonl`. Neither file's age
/// is the conversation's age: the projection is first written some time after
/// the conversation begins, and a copied archive gives both a fresh file. So both
/// are judged by the conversation's own start and folder, which the store and
/// its sidecar record. A projection whose store is gone has only its file.
pub(crate) fn source_in_import_scope(scope: &ImportScope, path: &Path) -> bool {
    if scope.is_unrestricted() {
        return true;
    }
    // The file system can only say "old". When it does and no project could bring
    // the conversation back, nothing is looked up: a machine with thousands of
    // old conversations pays one stat each.
    if scope.projects.is_empty() && scope.file_is_older(path) {
        return false;
    }
    let conversations = conversation_dirs(path);
    if conversations.is_empty() {
        return scope.admits_file(path);
    }
    // An identity held by more than one store is never read in the direction
    // that leaks: every store has to admit it.
    conversations.iter().all(|dir| {
        scope.admits_recorded(
            path,
            || conversation_started_at(dir),
            || conversation_cwd(dir),
        )
    })
}

/// The conversation a store or projection belongs to.
pub(crate) fn conversation_id(path: &Path) -> Option<Uuid> {
    let name = if is_cursor_store_database_path(path) {
        path.parent()?.file_name()?
    } else {
        path.file_stem()?
    };
    Uuid::parse_str(name.to_str()?).ok()
}

/// The folder a conversation ran in. Stores that disagree name none.
pub(crate) fn source_cwd(path: &Path) -> Option<String> {
    let dirs = conversation_dirs(path);
    let mut folders = dirs.iter().map(|dir| conversation_cwd(dir));
    match folders.next() {
        None => crate::import_scope::file_cwd(path),
        Some(first) => folders.all(|other| other == first).then_some(first)?,
    }
}

/// The directories (`store.db` and `meta.json`) of the conversation a source
/// belongs to.
fn conversation_dirs(path: &Path) -> Vec<PathBuf> {
    if is_cursor_store_database_path(path) {
        return path
            .parent()
            .map(|dir| vec![dir.to_path_buf()])
            .unwrap_or_default();
    }
    let Some(conversation_id) = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| Uuid::parse_str(stem).ok())
        .map(|id| id.to_string())
    else {
        return Vec::new();
    };
    // `<cursor home>/projects/<workspace>/agent-transcripts/...`: the chats sit
    // beside `projects`. Machine-wide roots cover an XDG layout.
    let mut roots: Vec<PathBuf> = path
        .ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "agent-transcripts")
        })
        .and_then(|transcripts| transcripts.parent()?.parent()?.parent())
        .map(|cursor_home| cursor_home.join("chats"))
        .into_iter()
        .collect();
    roots.extend(crate::cursor_visibility::cursor_chat_roots());
    // Every root that holds the conversation, not the first: an identity held by
    // two stores is judged by both.
    let mut dirs: Vec<PathBuf> = Vec::new();
    for root in &roots {
        for store in crate::cursor_visibility::cursor_store_candidates_in(
            std::slice::from_ref(root),
            &conversation_id,
        ) {
            if let Some(dir) = store.parent().map(Path::to_path_buf) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

fn read_sidecar(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()
}

/// When the conversation began. The store is the authority: it is what the
/// shipper dates the session by. The sidecar is a second witness, and one that
/// disagrees with its store (a store replaced under an older `meta.json`, a
/// copied archive) is never read in the direction that leaks: the earlier wins.
fn conversation_started_at(dir: &Path) -> Option<DateTime<Utc>> {
    let store = ["store.db", "session.sqlite"]
        .iter()
        .map(|name| dir.join(name))
        .find(|store| store.exists())
        .and_then(|store| store_created_at(&store));
    let sidecar = read_sidecar(dir)
        .and_then(|sidecar| sidecar.get("createdAtMs")?.as_i64())
        .and_then(DateTime::from_timestamp_millis);
    match (store, sidecar) {
        (Some(store), Some(sidecar)) => Some(store.min(sidecar)),
        (store, sidecar) => store.or(sidecar),
    }
}

/// A conversation's creation time never changes, so a store read once is not
/// opened again by every later scan: only sources that look new reach this, and
/// on a long-running machine that is every conversation since the scope began.
fn store_created_at(store: &Path) -> Option<DateTime<Utc>> {
    static KNOWN: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, DateTime<Utc>>>,
    > = std::sync::LazyLock::new(Default::default);
    const MAX_KNOWN: usize = 50_000;
    if let Some(known) = KNOWN
        .lock()
        .ok()
        .and_then(|known| known.get(store).copied())
    {
        return Some(known);
    }
    let created = read_store_created_at(store)?;
    if let Ok(mut known) = KNOWN.lock() {
        if known.len() >= MAX_KNOWN {
            known.clear();
        }
        known.insert(store.to_path_buf(), created);
    }
    Some(created)
}

fn read_store_created_at(store: &Path) -> Option<DateTime<Utc>> {
    let layout = StoreLayout::for_path(store)?;
    let conn = open_readonly(store).ok()?;
    let meta_rows = read_meta_rows(&conn, layout).ok()?;
    layout
        .root_metadata(&meta_rows)
        .ok()?
        .created_at_ms
        .and_then(DateTime::from_timestamp_millis)
}

fn conversation_cwd(dir: &Path) -> Option<String> {
    sidecar_cwd(&read_sidecar(dir)?)
}

pub fn longhouse_session_id_for_cursor(conversation_uuid: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("cursor:{conversation_uuid}").as_bytes(),
    )
    .to_string()
}

fn open_readonly(path: &Path) -> Result<Connection> {
    #[cfg(test)]
    STORE_OPENS.with(|opens| opens.set(opens.get() + 1));
    let conn = Connection::open_with_flags(
        sqlite_readonly_uri(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening Cursor store {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(2))?;
    Ok(conn)
}

fn sqlite_readonly_uri(path: &Path) -> String {
    let path = path.to_string_lossy();
    let mut uri = String::from("file:");
    for byte in path.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' => {
                uri.push(char::from(*byte));
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro");
    uri
}

fn read_meta_rows(conn: &Connection, layout: StoreLayout) -> Result<Vec<CursorStoreMetaRow>> {
    let mut statement = conn.prepare(layout.meta_rows_sql())?;
    let rows = statement.query_map([], |row| {
        let (value_bytes, value_storage_class) = sqlite_bytes(row.get_ref(1)?)?;
        Ok(CursorStoreMetaRow {
            key: row.get(0)?,
            value_bytes,
            value_storage_class,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("reading Cursor meta rows")
}

#[cfg(test)]
fn read_blob_rows(conn: &Connection, layout: StoreLayout) -> Result<Vec<CursorStoreBlobRow>> {
    let mut statement = conn.prepare(layout.all_blobs_sql())?;
    let rows = statement.query_map([], |row| {
        let (data_bytes, data_storage_class) = sqlite_bytes(row.get_ref(1)?)?;
        Ok(CursorStoreBlobRow {
            id: row.get(0)?,
            data_bytes,
            data_storage_class,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("reading Cursor blob rows")
}

fn read_blob_row(
    conn: &Connection,
    layout: StoreLayout,
    blob_id: &str,
) -> Result<Option<CursorStoreBlobRow>> {
    conn.query_row(layout.blob_by_id_sql(), [blob_id], |row| {
        let (data_bytes, data_storage_class) = sqlite_bytes(row.get_ref(1)?)?;
        Ok(CursorStoreBlobRow {
            id: row.get(0)?,
            data_bytes,
            data_storage_class,
        })
    })
    .optional()
    .context("reading Cursor blob row")
}

fn sqlite_bytes(value: ValueRef<'_>) -> rusqlite::Result<(Vec<u8>, SqliteStorageClass)> {
    match value {
        ValueRef::Text(bytes) => Ok((bytes.to_vec(), SqliteStorageClass::Text)),
        ValueRef::Blob(bytes) => Ok((bytes.to_vec(), SqliteStorageClass::Blob)),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            1,
            other.data_type(),
            "Cursor store value must be TEXT or BLOB".into(),
        )),
    }
}

fn decode_root_metadata(value: &[u8]) -> Result<Value> {
    let decoded = decode_hex(value).context("decoding Cursor meta['0'] hex payload")?;
    serde_json::from_slice(&decoded).context("parsing Cursor meta['0'] JSON payload")
}

fn required_string(value: &Value, key: &str) -> Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Cursor meta['0'] is missing {key}"))
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
}

pub(crate) fn decode_hex(value: &[u8]) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        bail!("hex payload has odd length");
    }
    value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            let high = hex_nibble(chunk[0])?;
            let low = hex_nibble(chunk[1])?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("hex payload contains non-hex byte {byte}"),
    }
}

/// Root field 1: the ordered message-blob ids, which is the transcript order.
/// Order never comes from blob ids, SQLite row order or timestamps.
pub(crate) fn parse_root_message_blob_ids(bytes: &[u8]) -> Result<Vec<String>> {
    Ok(blob_id_fields(bytes, "root", &[1])?
        .into_iter()
        .map(|(_, id)| id)
        .collect())
}

/// Root field 13: the compaction archives, oldest first.
pub(crate) fn parse_root_compaction_archive_ids(bytes: &[u8]) -> Result<Vec<String>> {
    Ok(blob_id_fields(bytes, "root", &[13])?
        .into_iter()
        .map(|(_, id)| id)
        .collect())
}

/// One compaction as Cursor archives it. A compaction replaces the root with
/// a short new one (`[system, user_info, the in-progress prompt, the summary,
/// the continuation]`) and lists, in the new root's field 13, an archive blob
/// whose field 1 holds the messages it summarized away, in order, and whose
/// field 4 names the summary message it wrote. Every later root keeps the
/// whole field 13 list. Field 2 repeats the summary text; field 3 is not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorCompactionArchive {
    pub messages: Vec<String>,
    pub summary: Option<String>,
}

pub(crate) fn parse_compaction_archive(bytes: &[u8]) -> Result<CursorCompactionArchive> {
    let mut archive = CursorCompactionArchive {
        messages: Vec::new(),
        summary: None,
    };
    for (field, id) in blob_id_fields(bytes, "compaction archive", &[1, 4])? {
        match field {
            1 => archive.messages.push(id),
            4 => archive.summary = Some(id),
            _ => {}
        }
    }
    Ok(archive)
}

/// The whole conversation in Cursor's order: each compaction archive's
/// messages and then its summary, oldest first, then the current root.
/// A message Cursor lists again after a compaction (the prompt in progress
/// when it compacted, carried into the new root) is the same blob, so each
/// blob takes the first place Cursor lists it; the current root alone keeps
/// its own order exactly, so a root with no compaction is unchanged.
/// Checked against 38 real stores holding 114 compactions (2026-12-10): every
/// summary placed, typed prompts in time order.
/// Cursor stores identical bytes as one blob, so a message repeated word for
/// word across compactions shows at its first place only. A compaction also
/// replays the whole epoch: each new root carries a new system prompt, so the
/// order is not a prefix extension.
pub(crate) fn cursor_conversation_order(
    archives: &[CursorCompactionArchive],
    root_ids: &[String],
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut order = Vec::new();
    for id in archives
        .iter()
        .flat_map(|archive| archive.messages.iter().chain(archive.summary.iter()))
    {
        if seen.insert(id.as_str()) {
            order.push(id.clone());
        }
    }
    order.extend(
        root_ids
            .iter()
            .filter(|id| !seen.contains(id.as_str()))
            .cloned(),
    );
    order
}

/// The 32-byte blob ids in `fields` of a Cursor root or archive protobuf, in
/// order, as `(field, hex id)`. Other fields are skipped unread.
fn blob_id_fields(bytes: &[u8], what: &str, fields: &[u64]) -> Result<Vec<(u64, String)>> {
    let mut ids = Vec::new();
    for (field, value) in proto_fields(bytes).with_context(|| format!("Cursor {what}"))? {
        let ProtoValue::Bytes(value) = value else {
            continue;
        };
        if !fields.contains(&field) {
            continue;
        }
        if value.len() != 32 {
            bail!(
                "Cursor {what} field {field} blob id has length {}, expected 32",
                value.len()
            );
        }
        ids.push((field, hex_bytes(value)));
    }
    Ok(ids)
}

#[derive(Clone, Copy, Debug)]
enum ProtoValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

type ProtoFields<'a> = Vec<(u64, ProtoValue<'a>)>;

/// One protobuf message's own fields, in order. Fixed-width fields are
/// skipped: nothing here reads one.
fn proto_fields(bytes: &[u8]) -> Result<ProtoFields<'_>> {
    let mut index = 0usize;
    let mut fields = Vec::new();
    while index < bytes.len() {
        let key = read_varint(bytes, &mut index)?;
        match key & 0x07 {
            0 => fields.push((
                key >> 3,
                ProtoValue::Varint(read_varint(bytes, &mut index)?),
            )),
            1 => skip(bytes, &mut index, 8)?,
            2 => {
                let length = usize::try_from(read_varint(bytes, &mut index)?)
                    .context("protobuf length exceeds usize")?;
                fields.push((
                    key >> 3,
                    ProtoValue::Bytes(take(bytes, &mut index, length)?),
                ));
            }
            5 => skip(bytes, &mut index, 4)?,
            wire => bail!("unsupported protobuf wire type {wire}"),
        }
    }
    Ok(fields)
}

fn proto_bytes<'a>(fields: &ProtoFields<'a>, number: u64) -> Option<&'a [u8]> {
    fields.iter().find_map(|(field, value)| match value {
        ProtoValue::Bytes(bytes) if *field == number => Some(*bytes),
        _ => None,
    })
}

fn proto_message<'a>(fields: &ProtoFields<'a>, number: u64) -> Option<ProtoFields<'a>> {
    proto_fields(proto_bytes(fields, number)?).ok()
}

fn proto_text(fields: &ProtoFields<'_>, number: u64) -> Option<String> {
    Some(
        std::str::from_utf8(proto_bytes(fields, number)?)
            .ok()?
            .to_string(),
    )
}

/// An epoch-ms field. A value outside 2020 to 2100 is some other number under
/// a field this reader misread, never a time.
fn proto_clock(fields: &ProtoFields<'_>, number: u64) -> Option<i64> {
    const CLOCK_RANGE_MS: std::ops::Range<i64> = 1_577_836_800_000..4_102_444_800_000;
    fields.iter().find_map(|(field, value)| match value {
        ProtoValue::Varint(value) if *field == number => i64::try_from(*value)
            .ok()
            .filter(|at| CLOCK_RANGE_MS.contains(at)),
        _ => None,
    })
}

fn read_varint(bytes: &[u8], index: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*index).context("truncated protobuf varint")?;
        *index += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("protobuf varint exceeds 64 bits")
}

fn take<'a>(bytes: &'a [u8], index: &mut usize, length: usize) -> Result<&'a [u8]> {
    let end = index
        .checked_add(length)
        .context("protobuf length overflow")?;
    let value = bytes.get(*index..end).context("truncated protobuf field")?;
    *index = end;
    Ok(value)
}

fn skip(bytes: &[u8], index: &mut usize, length: usize) -> Result<()> {
    take(bytes, index, length)?;
    Ok(())
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn revision_for_records(records: &[Vec<u8>]) -> String {
    let mut digest = Sha256::new();
    for record in records {
        digest.update((record.len() as u64).to_be_bytes());
        digest.update(record);
    }
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONVERSATION_ID: &str = "60bf2c11-01da-456e-8216-c5dbd2fa52b4";
    const ROOT_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MESSAGE_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn fixture(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value BLOB);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let root_metadata = format!(
            r#"{{"agentId":"{CONVERSATION_ID}","latestRootBlobId":"{ROOT_ID}","unknown":{{"preserved":true}}}}"#
        );
        let encoded_metadata: String = root_metadata
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            rusqlite::params!["0", encoded_metadata],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)",
            rusqlite::params!["extra", vec![0_u8, 0xff, 42]],
        )
        .unwrap();
        let mut root = vec![0x0a_u8, 0x20];
        root.extend_from_slice(&[0xbb; 32]);
        root.extend_from_slice(&[0x10, 0x01]);
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![ROOT_ID, root],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![
                MESSAGE_ID,
                br#"{"role":"assistant","content":[{"type":"unknown","binary":true}]}"#.to_vec()
            ],
        )
        .unwrap();
        conn
    }

    /// A Grok Build 2.x `session.sqlite` holding the same root and message as
    /// `fixture`, laid out as Grok 2.0.25 writes it, plus rows that are not
    /// blobs and must never be read as one.
    fn grok_fixture(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
             CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                GROK_SESSION_MANIFEST_KEY,
                format!(
                    r#"{{"manifestVersion":1,"sessionId":"{CONVERSATION_ID}","latestRootBlobIdHex":"{ROOT_ID}","origin":"host-native","createdAtMs":1797809654087,"migratedBlobCount":0}}"#
                )
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ItemTable (key, value) VALUES ('agentHost:turnModel', ?1)",
            [r#"{"modelId":"grok-4.7","parameters":[]}"#],
        )
        .unwrap();
        let mut root = vec![0x0a_u8, 0x20];
        root.extend_from_slice(&[0xbb; 32]);
        for (key, value) in [
            (format!("agentKv:blob:{ROOT_ID}"), root),
            (
                format!("agentKv:blob:{MESSAGE_ID}"),
                br#"{"role":"user","content":"<timestamp>Sunday</timestamp> hi"}"#.to_vec(),
            ),
            // Same table, not blobs: one sorts before the prefix, one after.
            ("agentKv:bl".to_string(), vec![1_u8]),
            ("agentKv:blobz".to_string(), vec![2_u8]),
            ("composerData:x".to_string(), vec![3_u8]),
        ] {
            conn.execute(
                "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn grok_store_reads_its_manifest_root_and_only_its_blobs() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.sqlite");
        drop(grok_fixture(&path));
        assert_eq!(
            StoreLayout::for_path(&path),
            Some(StoreLayout::GrokAgentHost)
        );
        assert!(is_cursor_store_database_path(&path));

        let snapshot = read_cursor_render_snapshot(&path).unwrap();
        assert_eq!(snapshot.conversation_uuid, CONVERSATION_ID);
        assert_eq!(snapshot.root_blob_id.as_deref(), Some(ROOT_ID));
        assert_eq!(snapshot.created_at_ms, Some(1797809654087));
        assert_eq!(
            snapshot.root_message_blob_ids,
            RootMessageBlobIds::Parsed(vec![MESSAGE_ID.to_string()])
        );
        // Every ItemTable row is captured, as Cursor's meta rows are.
        assert_eq!(
            snapshot
                .meta_rows
                .iter()
                .map(|row| row.key.as_str())
                .collect::<Vec<_>>(),
            vec![GROK_SESSION_MANIFEST_KEY, "agentHost:turnModel"]
        );

        let mut ids = Vec::new();
        let visit =
            visit_cursor_blob_records(&path, CONVERSATION_ID, "fixture", None, 1, |record| {
                let value: Value = serde_json::from_slice(&record)?;
                ids.push(value["blob_id"].as_str().unwrap().to_string());
                Ok(true)
            })
            .unwrap();
        assert!(visit.has_more, "a full page of one is not EOF");
        let rest = visit_cursor_blob_records(
            &path,
            CONVERSATION_ID,
            "fixture",
            visit.last_blob_id.as_deref(),
            256,
            |record| {
                let value: Value = serde_json::from_slice(&record)?;
                ids.push(value["blob_id"].as_str().unwrap().to_string());
                Ok(true)
            },
        )
        .unwrap();
        assert!(!rest.has_more);
        assert_eq!(ids, vec![ROOT_ID.to_string(), MESSAGE_ID.to_string()]);

        let rows = read_cursor_blob_rows(&path, &[MESSAGE_ID.to_string()]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_storage_class, SqliteStorageClass::Blob);
        let clocks = read_cursor_clock_inputs(
            &path,
            Some(ROOT_ID),
            &[MESSAGE_ID.to_string(), "ff".repeat(32)],
        )
        .unwrap();
        assert_eq!(clocks.messages.keys().collect::<Vec<_>>(), vec![MESSAGE_ID]);
        assert!(clocks.steps.is_empty(), "a root with no turn list");
        assert_eq!(
            read_store_created_at(&path),
            DateTime::from_timestamp_millis(1797809654087)
        );
    }

    #[test]
    fn grok_and_cursor_stores_get_separate_sources_and_sessions() {
        let grok = StoreLayout::GrokAgentHost;
        let cursor = StoreLayout::CursorChats;
        assert_eq!(grok.provider(), GROK_PROVIDER);
        assert!(is_cursor_harness_provider("grok") && is_cursor_harness_provider("Cursor"));
        assert!(!is_cursor_harness_provider("cursor_acp"));
        assert!(!grok.is_managed() && cursor.is_managed());
        assert_eq!(
            grok.opaque_source_id(CONVERSATION_ID),
            format!("grok-store-v1:{CONVERSATION_ID}")
        );
        assert_eq!(
            cursor.opaque_source_id(CONVERSATION_ID),
            cursor_opaque_source_id(CONVERSATION_ID)
        );
        // One id in both stores (a Grok session continuing a Cursor chat)
        // is two sessions with two root histories, never one.
        assert_ne!(
            grok.longhouse_session_id(CONVERSATION_ID),
            cursor.longhouse_session_id(CONVERSATION_ID)
        );
        assert_eq!(
            cursor.longhouse_session_id(CONVERSATION_ID),
            longhouse_session_id_for_cursor(CONVERSATION_ID)
        );
        assert_ne!(
            grok.conversation_key(CONVERSATION_ID),
            cursor.conversation_key(CONVERSATION_ID)
        );
    }

    #[test]
    fn grok_workspace_comes_from_the_sidecar_workspace_paths() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp
            .path()
            .join("agent-host/sessions")
            .join(CONVERSATION_ID);
        std::fs::create_dir_all(&session_dir).unwrap();
        let workspace = temp.path().join("git/longhouse");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            session_dir.join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "sessionId": CONVERSATION_ID,
                "createdAtMs": 1797809654087_i64,
                "updatedAtMs": 1797809657490_i64,
                "workspacePaths": [workspace.to_string_lossy()],
            }))
            .unwrap(),
        )
        .unwrap();
        drop(grok_fixture(&session_dir.join("session.sqlite")));

        let facts = cursor_workspace_facts(&session_dir.join("session.sqlite")).unwrap();
        assert_eq!(facts.0, workspace.to_string_lossy());
        assert_eq!(facts.1.as_deref(), Some("longhouse"));
        assert_eq!(
            conversation_cwd(&session_dir).as_deref(),
            Some(workspace.to_string_lossy().as_ref())
        );
        // The sidecar's clock matches the manifest's, so it dates progress.
        let snapshot = read_cursor_render_snapshot(&session_dir.join("session.sqlite")).unwrap();
        assert_eq!(snapshot.updated_at_ms, Some(1797809657490));
    }

    #[test]
    fn cursor_workspace_facts_reads_the_sidecar_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("chats/abc123/session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let workspace = temp.path().join("git/g55");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            session_dir.join("meta.json"),
            format!(
                r#"{{"schemaVersion":1,"hasConversation":true,"cwd":"{}"}}"#,
                workspace.display()
            ),
        )
        .unwrap();

        let facts = cursor_workspace_facts(&session_dir.join("store.db")).unwrap();
        assert_eq!(facts.0, workspace.to_string_lossy());
        // No git repo on disk, so the project falls back to the cwd basename
        // through the shared derivation rather than a Cursor-specific rule.
        assert_eq!(facts.1.as_deref(), Some("g55"));
        assert_eq!(facts.2, None);
    }

    #[test]
    fn cursor_workspace_facts_absent_sidecar_is_not_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        assert!(cursor_workspace_facts(&session_dir.join("store.db")).is_none());

        std::fs::write(session_dir.join("meta.json"), "{\"schemaVersion\":1}").unwrap();
        assert!(cursor_workspace_facts(&session_dir.join("store.db")).is_none());

        std::fs::write(session_dir.join("meta.json"), "not json").unwrap();
        assert!(cursor_workspace_facts(&session_dir.join("store.db")).is_none());

        std::fs::write(session_dir.join("meta.json"), r#"{"cwd":"   "}"#).unwrap();
        assert!(cursor_workspace_facts(&session_dir.join("store.db")).is_none());
    }

    #[test]
    fn capture_preserves_all_meta_and_blob_bytes_in_stable_records() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        drop(fixture(&path));

        let first = cursor_store_raw_snapshot(&path).unwrap();
        let second = cursor_store_raw_snapshot(&path).unwrap();
        assert_eq!(first.source_revision, second.source_revision);
        assert_eq!(first.records, second.records);
        assert_eq!(first.records.len(), 5);

        let records: Vec<Value> = first
            .records
            .iter()
            .map(|record| serde_json::from_slice(record).unwrap())
            .collect();
        assert_eq!(records[0]["kind"], "meta");
        assert_eq!(records[0]["meta_key"], "0");
        assert_eq!(records[0]["meta_value_storage_class"], "text");
        assert_eq!(records[1]["meta_key"], "extra");
        assert_eq!(records[1]["meta_value_storage_class"], "blob");
        assert_eq!(records[2]["kind"], "blob");
        assert_eq!(records[4]["kind"], "root_observation");
        assert_eq!(records[0]["store_incarnation"], first.store_incarnation);
        let extra = BASE64_STANDARD
            .decode(records[1]["meta_value_bytes_b64"].as_str().unwrap())
            .unwrap();
        assert_eq!(extra, vec![0, 0xff, 42]);
        let message = records
            .iter()
            .find(|record| record["blob_id"] == MESSAGE_ID)
            .unwrap();
        assert_eq!(
            BASE64_STANDARD
                .decode(message["blob_bytes_b64"].as_str().unwrap())
                .unwrap(),
            br#"{"role":"assistant","content":[{"type":"unknown","binary":true}]}"#
        );
    }

    #[test]
    fn capture_reads_wal_without_checkpointing_or_writer_interference() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        drop(conn);

        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "BEGIN IMMEDIATE; INSERT INTO meta (key, value) VALUES ('pending', X'01');",
            )
            .unwrap();

        let snapshot = read_cursor_store(&path).unwrap();
        assert!(snapshot.meta_rows.iter().all(|row| row.key != "pending"));
        assert!(path.with_file_name("store.db-wal").exists());
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn malformed_root_keeps_raw_capture_and_reports_ordering_gap() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        conn.execute("UPDATE blobs SET data = X'0b' WHERE id = ?1", [ROOT_ID])
            .unwrap();
        drop(conn);

        let snapshot = read_cursor_store(&path).unwrap();
        assert!(matches!(
            snapshot.root_message_blob_ids,
            RootMessageBlobIds::Unavailable { .. }
        ));
        assert_eq!(cursor_store_raw_snapshot(&path).unwrap().records.len(), 5);
    }

    #[test]
    fn missing_root_pointer_keeps_meta_and_blob_capture() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        let metadata = format!(r#"{{"agentId":"{CONVERSATION_ID}"}}"#);
        let encoded: String = metadata
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        conn.execute("UPDATE meta SET value = ?1 WHERE key = '0'", [encoded])
            .unwrap();
        drop(conn);

        let snapshot = cursor_store_raw_snapshot(&path).unwrap();
        assert_eq!(snapshot.root_blob_id, None);
        assert!(matches!(
            snapshot.root_message_blob_ids,
            RootMessageBlobIds::Unavailable { .. }
        ));
        assert_eq!(snapshot.records.len(), 4);
    }

    fn id(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn ids(bytes: &[u8]) -> Vec<String> {
        bytes.iter().map(|byte| id(*byte)).collect()
    }

    fn id_field(field: u8, byte: u8) -> Vec<u8> {
        let mut out = vec![(field << 3) | 2, 0x20];
        out.extend_from_slice(&[byte; 32]);
        out
    }

    fn archive(messages: &[u8], summary: u8) -> CursorCompactionArchive {
        CursorCompactionArchive {
            messages: ids(messages),
            summary: Some(id(summary)),
        }
    }

    /// The shapes real stores hold (38 stores, 114 compactions, 2026-12-10):
    /// the prompt in progress is carried into the new root, before the summary
    /// or after it, and each archive's summary sits where it compacted.
    #[test]
    fn conversation_order_puts_each_summary_after_its_archive_and_each_message_once() {
        // Compacted mid-turn twice: the new root is [system, user_info, the
        // prompt in progress, summary, continuation], and the next archive
        // starts with that prompt again.
        let archives = [
            archive(&[0x01, 0x02, 0x03], 0x0a),
            archive(&[0x03, 0x04, 0x05], 0x0b),
        ];
        assert_eq!(
            cursor_conversation_order(&archives, &ids(&[0x90, 0x91, 0x03, 0x0b, 0x06])),
            ids(&[0x01, 0x02, 0x03, 0x0a, 0x04, 0x05, 0x0b, 0x90, 0x91, 0x06])
        );
        // The prompt that set off the compaction listed after the summary.
        assert_eq!(
            cursor_conversation_order(
                &[archive(&[0x01, 0x02, 0x03], 0x0a)],
                &ids(&[0x90, 0x91, 0x0a, 0x03, 0x04])
            ),
            ids(&[0x01, 0x02, 0x03, 0x0a, 0x90, 0x91, 0x04])
        );
        // No compaction: the root exactly as Cursor lists it.
        let root = ids(&[0x90, 0x91, 0x01, 0x02, 0x01]);
        assert_eq!(cursor_conversation_order(&[], &root), root);
    }

    #[test]
    fn render_snapshot_reads_compaction_archives_ahead_of_the_root_observation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        let archive_id = id(0xa0);
        let missing_archive_id = id(0xa1);
        let mut archive_bytes = id_field(1, 0xc1);
        archive_bytes.extend(id_field(1, 0xc2));
        archive_bytes.extend([0x12, 0x03, b'S', b'u', b'm']);
        archive_bytes.extend([0x18, 0x03]);
        archive_bytes.extend(id_field(4, 0xc3));
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params![archive_id, archive_bytes],
        )
        .unwrap();
        // The current root lists the old archive and one the store lost.
        let mut root = id_field(1, 0xbb);
        root.extend_from_slice(&[0x10, 0x01]);
        root.extend(id_field(13, 0xa0));
        root.extend(id_field(13, 0xa1));
        conn.execute(
            "UPDATE blobs SET data = ?1 WHERE id = ?2",
            rusqlite::params![root, ROOT_ID],
        )
        .unwrap();
        drop(conn);

        let snapshot = read_cursor_render_snapshot(&path).unwrap();
        assert_eq!(
            snapshot.root_message_blob_ids,
            RootMessageBlobIds::Parsed(ids(&[0xc1, 0xc2, 0xc3, 0xbb])),
            "the archive's messages and summary come before the current root"
        );
        assert_eq!(snapshot.compaction_archive_ids, vec![archive_id.clone()]);
        assert!(!snapshot
            .compaction_archive_ids
            .contains(&missing_archive_id));
        assert_eq!(
            read_cursor_store(&path).unwrap().root_message_blob_ids,
            snapshot.root_message_blob_ids
        );

        let raw = cursor_store_raw_snapshot_from(&snapshot, "fixture".to_string()).unwrap();
        let kinds: Vec<(String, Option<String>)> = raw
            .records
            .iter()
            .map(|record| {
                let value: Value = serde_json::from_slice(record).unwrap();
                (
                    value["kind"].as_str().unwrap().to_string(),
                    value["blob_id"].as_str().map(str::to_owned),
                )
            })
            .collect();
        let archive_at = kinds
            .iter()
            .position(|(kind, blob)| kind == "blob" && blob.as_deref() == Some(archive_id.as_str()))
            .expect("the archive is captured with the root");
        let observation_at = kinds
            .iter()
            .position(|(kind, _)| kind == "root_observation")
            .unwrap();
        assert!(archive_at < observation_at);
    }

    /// A length-delimited protobuf field, and a varint one.
    fn message(field: u64, bytes: &[u8]) -> Vec<u8> {
        let mut out = varint(field << 3 | 2);
        out.extend(varint(bytes.len() as u64));
        out.extend_from_slice(bytes);
        out
    }

    fn number(field: u64, value: u64) -> Vec<u8> {
        [varint(field << 3), varint(value)].concat()
    }

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    /// The shapes Grok 2.0.25 wrote on 2026-12-21, checked against a wall
    /// clock kept outside it; Cursor's December 2026 replies have no end.
    #[test]
    fn turn_steps_carry_the_clock_each_step_recorded() {
        let at = 1_797_867_260_000_u64;
        let blobs = HashMap::from([
            (id(1), message(8, &[2; 32])),
            (
                id(2),
                message(
                    1,
                    &[
                        message(1, &[3; 32]),
                        message(2, &[4; 32]),
                        message(2, &[5; 32]),
                        message(2, &[6; 32]),
                        message(2, &[7; 32]),
                        message(17, &[number(3, at), number(4, at + 9_000)].concat()),
                    ]
                    .concat(),
                ),
            ),
            (
                id(3),
                [message(1, b"count lines"), number(25, at + 100)].concat(),
            ),
            (
                id(4),
                message(
                    3,
                    &[
                        message(1, b"a thought"),
                        number(2, 257),
                        number(3, at + 200),
                        number(4, at + 450),
                    ]
                    .concat(),
                ),
            ),
            (
                id(5),
                message(
                    2,
                    &[
                        message(8, b""),
                        message(57, b"call_1"),
                        number(59, at + 500),
                        number(60, at + 6_600),
                    ]
                    .concat(),
                ),
            ),
            // Still running, and a reply that says only when it started.
            (
                id(6),
                message(
                    2,
                    &[message(57, b"call_2"), number(59, at + 7_000)].concat(),
                ),
            ),
            (
                id(7),
                message(1, &[message(1, b"3 lines"), number(2, at + 8_000)].concat()),
            ),
        ]);
        let ms = |offset: i64| at as i64 + offset;
        let steps = read_turn_steps(&id(1), |id| Ok(blobs.get(id).cloned())).unwrap();
        assert_eq!(
            steps,
            vec![
                CursorStep::Prompt {
                    text: "count lines".into(),
                    at_ms: ms(100)
                },
                CursorStep::Text {
                    text: "a thought".into(),
                    at_ms: ms(450)
                },
                CursorStep::Tool {
                    call_id: "call_1".into(),
                    started_at_ms: ms(500),
                    completed_at_ms: Some(ms(6_600)),
                },
                CursorStep::Tool {
                    call_id: "call_2".into(),
                    started_at_ms: ms(7_000),
                    completed_at_ms: None,
                },
                CursorStep::Text {
                    text: "3 lines".into(),
                    at_ms: ms(8_000)
                },
            ]
        );
        // A prompt with no clock of its own takes its turn's; a small number
        // under a clock field is not a time.
        let mut blobs = blobs;
        blobs.insert(id(3), [message(1, b"count lines"), number(25, 7)].concat());
        let steps = read_turn_steps(&id(1), |id| Ok(blobs.get(id).cloned())).unwrap();
        assert_eq!(
            steps[0],
            CursorStep::Prompt {
                text: "count lines".into(),
                at_ms: ms(0)
            }
        );
    }

    #[test]
    fn root_field_one_preserves_provider_order_without_interpreting_other_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        drop(fixture(&path));

        let snapshot = read_cursor_store(&path).unwrap();
        assert_eq!(
            snapshot.root_message_blob_ids,
            RootMessageBlobIds::Parsed(vec![MESSAGE_ID.to_string()])
        );
    }

    #[test]
    fn completed_blob_scan_restarts_for_a_later_lower_hash_id() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params!["ffffffffffffffffffffffffffffffff", vec![1_u8]],
        )
        .unwrap();
        drop(conn);

        let first =
            visit_cursor_blob_records(&path, CONVERSATION_ID, "fixture", None, 256, |_| Ok(true))
                .unwrap();
        assert!(!first.has_more);
        assert_eq!(
            first.last_blob_id, None,
            "confirmed EOF clears the hash mark"
        );

        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params!["00000000000000000000000000000000", vec![2_u8]],
        )
        .unwrap();
        drop(conn);

        let mut second_ids = Vec::new();
        let second = visit_cursor_blob_records(
            &path,
            CONVERSATION_ID,
            "fixture",
            first.last_blob_id.as_deref(),
            256,
            |record| {
                let value: Value = serde_json::from_slice(&record)?;
                second_ids.push(value["blob_id"].as_str().unwrap().to_string());
                Ok(true)
            },
        )
        .unwrap();
        assert!(!second.has_more);
        assert!(second_ids.contains(&"00000000000000000000000000000000".to_string()));
        assert_eq!(second.last_blob_id, None);
    }

    #[test]
    fn blob_capture_pages_without_rescanning_the_first_page() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.db");
        let conn = fixture(&path);
        for index in 0..300 {
            conn.execute(
                "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
                rusqlite::params![format!("page-{index:03}"), vec![index as u8]],
            )
            .unwrap();
        }
        drop(conn);

        let mut first_ids = Vec::new();
        let first =
            visit_cursor_blob_records(&path, CONVERSATION_ID, "fixture", None, 256, |record| {
                let value: Value = serde_json::from_slice(&record)?;
                first_ids.push(value["blob_id"].as_str().unwrap().to_string());
                Ok(true)
            })
            .unwrap();
        assert!(first.has_more);
        assert_eq!(first_ids.len(), 256);

        // A write after the first bounded page belongs to the continuation
        // range even though this scan's first page is already complete.
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO blobs (id, data) VALUES (?1, ?2)",
            rusqlite::params!["page-254-new", vec![254_u8]],
        )
        .unwrap();
        drop(conn);

        let mut second_ids = Vec::new();
        let second = visit_cursor_blob_records(
            &path,
            CONVERSATION_ID,
            "fixture",
            first.last_blob_id.as_deref(),
            256,
            |record| {
                let value: Value = serde_json::from_slice(&record)?;
                second_ids.push(value["blob_id"].as_str().unwrap().to_string());
                Ok(true)
            },
        )
        .unwrap();
        assert!(!second.has_more);
        assert_eq!(
            second.last_blob_id, None,
            "the empty tail confirms EOF and clears continuation"
        );
        assert_eq!(second_ids.len(), 47);
        assert!(second_ids.contains(&"page-254-new".to_string()));
        assert!(first_ids.iter().all(|id| !second_ids.contains(id)));
    }
}

/// Fixtures for the import-scope tests here and in `discovery`.
#[cfg(test)]
pub(crate) mod scope_fixtures {
    use super::*;
    use std::fs;

    /// One Cursor conversation on disk: `chats/<workspace>/<id>/store.db` (whose
    /// own metadata records `created_ms`), its `meta.json` sidecar when `sidecar`
    /// names a folder, and the projection Cursor writes under `projects`.
    pub(crate) struct Conversation {
        pub(crate) store: PathBuf,
        pub(crate) projection: PathBuf,
    }

    pub(crate) fn conversation(
        home: &Path,
        workspace: &str,
        id: &str,
        created_ms: i64,
        sidecar: Option<&str>,
    ) -> Conversation {
        let dir = home.join("chats").join(workspace).join(id);
        fs::create_dir_all(&dir).unwrap();
        let store = dir.join("store.db");
        let conn = Connection::open(&store).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value BLOB);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let root = format!(r#"{{"agentId":"{id}","createdAt":{created_ms}}}"#);
        let encoded: String = root.bytes().map(|byte| format!("{byte:02x}")).collect();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('0', ?1)",
            rusqlite::params![encoded],
        )
        .unwrap();
        drop(conn);
        if let Some(cwd) = sidecar {
            fs::write(
                dir.join("meta.json"),
                format!(
                    r#"{{"schemaVersion":1,"createdAtMs":{created_ms},"hasConversation":true,"cwd":"{cwd}"}}"#
                ),
            )
            .unwrap();
        }
        let transcripts = home
            .join("projects")
            .join(workspace)
            .join("agent-transcripts")
            .join(id);
        fs::create_dir_all(&transcripts).unwrap();
        let projection = transcripts.join(format!("{id}.jsonl"));
        fs::write(&projection, "{\"role\":\"user\"}\n").unwrap();
        Conversation { store, projection }
    }
}

#[cfg(test)]
mod import_scope_tests {
    use super::scope_fixtures::conversation;
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn ms(time: DateTime<Utc>) -> i64 {
        time.timestamp_millis()
    }

    fn pause() {
        std::thread::sleep(Duration::from_millis(60));
    }

    /// Both files of a conversation are judged by when the conversation began,
    /// not by when either file was written: here the files are created after the
    /// scope, as a copied archive or a late-written projection is.
    #[test]
    fn a_conversation_is_dated_by_its_own_start_not_by_its_files() {
        let home = tempfile::tempdir().unwrap();
        let since = Utc::now();
        pause();
        let old_id = "11111111-1111-4111-8111-111111111111";
        let new_id = "22222222-2222-4222-8222-222222222222";
        let began_before = since - chrono::Duration::days(30);
        let began_after = since + chrono::Duration::seconds(30);
        let old = conversation(home.path(), "ws", old_id, ms(began_before), Some("/work/a"));
        let new = conversation(home.path(), "ws", new_id, ms(began_after), Some("/work/a"));

        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &old.store));
        assert!(
            !source_in_import_scope(&scope, &old.projection),
            "the projection of an old conversation is old however recently it was written"
        );
        assert!(source_in_import_scope(&scope, &new.store));
        assert!(source_in_import_scope(&scope, &new.projection));
        // Widened to all history: everything, reading nothing.
        assert!(source_in_import_scope(&ImportScope::all("cli"), &old.store));
        assert!(source_in_import_scope(
            &ImportScope::all("cli"),
            &old.projection
        ));
    }

    #[test]
    fn a_store_with_no_sidecar_is_dated_by_its_own_metadata() {
        let home = tempfile::tempdir().unwrap();
        let since = Utc::now();
        pause();
        let old = conversation(
            home.path(),
            "ws",
            "33333333-3333-4333-8333-333333333333",
            ms(since - chrono::Duration::days(3)),
            None,
        );
        let new = conversation(
            home.path(),
            "ws",
            "44444444-4444-4444-8444-444444444444",
            ms(since + chrono::Duration::seconds(30)),
            None,
        );
        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &old.store));
        assert!(!source_in_import_scope(&scope, &old.projection));
        assert!(source_in_import_scope(&scope, &new.store));
        assert!(source_in_import_scope(&scope, &new.projection));
    }

    /// A conversation older than the scope is brought back by its folder, which
    /// Cursor records in the sidecar, for the store and its projection alike.
    #[test]
    fn a_project_opts_an_old_conversation_in_through_the_sidecar_folder() {
        let home = tempfile::tempdir().unwrap();
        let in_project = conversation(
            home.path(),
            "ws-a",
            "55555555-5555-4555-8555-555555555555",
            ms(Utc::now() - chrono::Duration::days(9)),
            Some("/work/a/sub"),
        );
        let elsewhere = conversation(
            home.path(),
            "ws-b",
            "66666666-6666-4666-8666-666666666666",
            ms(Utc::now() - chrono::Duration::days(9)),
            Some("/work/b"),
        );
        let no_folder = conversation(
            home.path(),
            "ws-c",
            "77777777-7777-4777-8777-777777777777",
            ms(Utc::now() - chrono::Duration::days(9)),
            None,
        );
        pause();
        let scope = ImportScope {
            projects: vec![PathBuf::from("/work/a")],
            ..ImportScope::starting(Utc::now(), "cli")
        };
        for source in [&in_project.store, &in_project.projection] {
            assert!(source_in_import_scope(&scope, source), "{source:?}");
        }
        for source in [
            &elsewhere.store,
            &elsewhere.projection,
            &no_folder.store,
            &no_folder.projection,
        ] {
            assert!(!source_in_import_scope(&scope, source), "{source:?}");
        }
    }

    /// The store is judged by its conversation even when the store and the
    /// projection disagree about how old the files are.
    #[test]
    fn a_projection_written_after_the_scope_for_an_older_conversation_stays_out() {
        let home = tempfile::tempdir().unwrap();
        let id = "88888888-8888-4888-8888-888888888888";
        let old = conversation(
            home.path(),
            "ws",
            id,
            ms(Utc::now() - chrono::Duration::hours(2)),
            Some("/work/a"),
        );
        pause();
        let since = Utc::now();
        pause();
        // Cursor resumes the conversation and writes its projection afresh.
        fs::remove_file(&old.projection).unwrap();
        fs::write(&old.projection, "{\"role\":\"user\"}\n").unwrap();
        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &old.store));
        assert!(!source_in_import_scope(&scope, &old.projection));
    }

    #[test]
    fn a_projection_whose_store_is_gone_has_only_its_own_file_to_go_on() {
        let home = tempfile::tempdir().unwrap();
        let id = "99999999-9999-4999-8999-999999999999";
        let transcripts = home.path().join("projects/ws/agent-transcripts").join(id);
        fs::create_dir_all(&transcripts).unwrap();
        let old = transcripts.join(format!("{id}.jsonl"));
        fs::write(&old, "{\"role\":\"user\"}\n").unwrap();
        pause();
        let since = Utc::now();
        pause();
        let new_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let new_dir = home
            .path()
            .join("projects/ws/agent-transcripts")
            .join(new_id);
        fs::create_dir_all(&new_dir).unwrap();
        let new = new_dir.join(format!("{new_id}.jsonl"));
        fs::write(&new, "{\"role\":\"user\"}\n").unwrap();
        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &old));
        assert!(source_in_import_scope(&scope, &new));
    }

    /// One conversation id held by two workspaces: neither may leak.
    #[test]
    fn a_conversation_held_by_two_stores_needs_both_to_be_in_scope() {
        let home = tempfile::tempdir().unwrap();
        let id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let since = Utc::now();
        pause();
        let old = conversation(
            home.path(),
            "ws-one",
            id,
            ms(since - chrono::Duration::days(1)),
            Some("/work/a"),
        );
        let new = conversation(
            home.path(),
            "ws-two",
            id,
            ms(since + chrono::Duration::seconds(30)),
            Some("/work/a"),
        );
        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &old.store));
        assert!(source_in_import_scope(&scope, &new.store));
        // The projection is shared by both stores, so it follows the older one.
        assert!(!source_in_import_scope(&scope, &old.projection));
        assert_eq!(conversation_dirs(&old.projection).len(), 2);
    }

    /// The store, not the sidecar, dates the conversation: a `meta.json` that
    /// claims a later start than its store (a store replaced under it, a copied
    /// archive) must not bring an older conversation in.
    #[test]
    fn a_sidecar_that_disagrees_with_its_store_never_admits() {
        let home = tempfile::tempdir().unwrap();
        let since = Utc::now();
        pause();
        let id = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let conv = conversation(
            home.path(),
            "ws",
            id,
            ms(since - chrono::Duration::days(2)),
            Some("/work/a"),
        );
        // The sidecar says the conversation began after the scope; the store says otherwise.
        fs::write(
            conv.store.with_file_name("meta.json"),
            format!(
                r#"{{"schemaVersion":1,"createdAtMs":{},"cwd":"/work/a"}}"#,
                ms(since + chrono::Duration::seconds(30))
            ),
        )
        .unwrap();
        let scope = ImportScope::starting(since, "cli");
        assert!(!source_in_import_scope(&scope, &conv.store));
        assert!(!source_in_import_scope(&scope, &conv.projection));
    }

    /// Cursor keeps chats in `~/.cursor` and, on some installs, under the XDG
    /// config directory too; a conversation found in both is judged by both.
    #[test]
    fn a_conversation_held_under_two_chat_roots_needs_both_to_be_in_scope() {
        let old_home = tempfile::tempdir().unwrap();
        let new_home = tempfile::tempdir().unwrap();
        let id = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let since = Utc::now();
        pause();
        let old = conversation(
            old_home.path(),
            "ws",
            id,
            ms(since - chrono::Duration::days(1)),
            Some("/work/a"),
        );
        let _new = conversation(
            new_home.path(),
            "ws",
            id,
            ms(since + chrono::Duration::seconds(30)),
            Some("/work/a"),
        );
        let scope = ImportScope::starting(since, "cli");
        temp_env::with_vars(
            [
                ("CURSOR_HOME", Some(new_home.path().as_os_str().to_owned())),
                ("XDG_CONFIG_HOME", None),
            ],
            || {
                assert_eq!(conversation_dirs(&old.projection).len(), 2);
                assert!(!source_in_import_scope(&scope, &old.projection));
            },
        );
    }

    #[test]
    fn a_source_that_is_not_a_cursor_source_falls_back_to_its_file() {
        let home = tempfile::tempdir().unwrap();
        let stray = home.path().join("notes.jsonl");
        fs::write(&stray, "{}\n").unwrap();
        pause();
        let scope = ImportScope::starting(Utc::now(), "cli");
        assert!(conversation_dirs(&stray).is_empty());
        assert!(!source_in_import_scope(&scope, &stray));
    }
}
