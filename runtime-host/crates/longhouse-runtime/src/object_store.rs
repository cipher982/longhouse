//! Multi-tenant-safe immutable storage-v2 object store and wire codecs.
//!
//! Mirrors the exact on-disk and wire contracts of:
//! - `server/zerg/storage_v2/envelope_wire.py`
//! - `server/zerg/storage_v2/raw_objects.py`
//! - `server/zerg/storage_v2/render_objects.py`
//! - `server/zerg/storage_v2/media_objects.py`
//! - `server/zerg/storage_v2/object_store.py`
//! - `server/zerg/provider_contract/storage_envelope_contract.py`
//! - `engine/src/storage_v2_wire.rs` & `engine/src/storage_v2_contract.rs`
//!
//! Architectural invariants:
//! - Zero process-global mutable state and zero `std::env::var` reads.
//! - Each [`ImmutableObjectStore`] is scoped explicitly to one per-tenant
//!   `objects_root: PathBuf`.
//! - Every disk write is atomic and durable: private `0600` temporary file inside
//!   the target parent directory -> `sync_all()` -> atomic `rename()` -> parent
//!   directory `fsync`. Re-sealing an existing identical content-addressed object
//!   is idempotent; tampered on-disk bytes fail closed with [`ObjectStoreError::Corrupt`].
//! - Strict path-traversal protection and canonical lowercase 64-char SHA-256
//!   verification on every read and write.
//! - Bounded decompression and payload size checks matching Python.
//!
//! Product invariants this store exists to hold (design for a first user who
//! arrives with months of history on several machines while running live
//! sessions):
//! - Immutable raw objects are the durable, replayable history. The catalog
//!   records identities, manifests, progress and current facts and does not copy
//!   every raw record into SQL; render, search and recall are asynchronous
//!   projections rebuilt from raw. Raw acknowledgement is parser-independent:
//!   a parse, render or search failure never makes durable raw bytes be resent.
//! - No acknowledged-byte loss across API, worker, container or ordinary host
//!   restart. The customer's machine is not the backup: a corrupt derived store
//!   is rebuilt from raw, never by asking the customer to reship.
//! - Live control, presence, transcript, timeline and detail keep reserved
//!   capacity; historical import and repair never consume it.
//! - A visible session is readable, explicitly `syncing`, or explicitly
//!   degraded; never an empty or 404 placeholder. No hidden fallback: a degraded
//!   store reports its state and never quietly queries a legacy store or the
//!   customer's machine.
//! - Hashes and URLs are never cross-tenant bearer tokens, and there is no
//!   cross-tenant dedupe.
//! - Deletion reaches the catalog, raw/render/media objects, indexes, replicas
//!   and backup expiry. Logical deletion is immediate; a delete marker is not a
//!   physical purge. A restore of a later tombstone snapshot must not resurrect a
//!   deleted session.
//! - The filesystem is the only raw authority. Backup plus a tested restore is
//!   the launch stopping point; do not add a second acknowledgement authority
//!   (remote object storage as raw authority) without customer or operational
//!   evidence. A remote adapter that cannot do conditional create must only hold
//!   content-addressed backup blobs and manifests, full-hash-verify every read,
//!   and never sit on the raw acknowledgement path. Keep immutable envelopes
//!   unpacked; reconsider packing only past about 1,000,000 cataloged objects per
//!   tenant (about 100x one heavy user's inventory of 9,947 sources and 24 GB,
//!   which scanned in 724 ms).
//! - Change the architecture only on evidence: direct upload only after proxied
//!   ingress is measured as the bottleneck; replace SQLite search only if
//!   contention breaks product SLOs after isolation and tuning; a shared catalog
//!   database only if per-tenant catalog operations are the bottleneck; drop
//!   per-tenant containers only with proven savings and equal fault, auth, backup
//!   and rollback isolation.

#![allow(dead_code)]

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use chrono::DateTime;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

// ---------------------------------------------------------------------------
// Storage-v2 protocol & durability bounds (exact Python parity)
// ---------------------------------------------------------------------------

/// Maximum HTTP envelope wire body size (compressed OR decompressed), matching
/// `agents_storage_v2.py::MAX_WIRE_BODY_BYTES`.
pub const MAX_WIRE_BODY_BYTES: usize = 48 * 1024 * 1024;

/// Maximum zstd decoder window size (32 MiB = 2^25), matching
/// `agents_storage_v2.py::_ZSTD_MAX_WINDOW_BYTES`.
pub const ZSTD_MAX_WINDOW_LOG: u32 = 25;

/// Binary magic header for raw objects (`raw_objects.py::MAGIC`).
pub const RAW_OBJECT_MAGIC: &[u8; 8] = b"LHRAW2\x00\x00";
pub const RAW_FORMAT_VERSION: u16 = 2;
pub const MAX_RAW_RECORD_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_RAW_RECORDS: usize = 10_000;
pub const MAX_RAW_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_RAW_ENCODED_BYTES: usize =
    MAX_RAW_RECORD_BYTES + MAX_RAW_HEADER_BYTES + (MAX_RAW_RECORDS * 12);
pub const MAX_RAW_COMPRESSED_BYTES: usize = 40 * 1024 * 1024;

/// Render object format & bounds (`render_objects.py`).
pub const RENDER_FORMAT_VERSION: u32 = 3;
pub const MAX_RENDER_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_RENDER_EVENTS: usize = 10_000;
pub const MAX_RENDER_COMPRESSED_BYTES: usize = 8 * 1024 * 1024;
pub const MIN_ORDER_TIME_US: i64 = -62_135_596_800_000_000;
pub const MAX_ORDER_TIME_US: i64 = 253_402_300_799_999_999;

/// Maximum immutable media blob size. The engine enforces the same 32 MiB
/// (`MAX_BLOB_MEDIA_BYTES` in `media_redaction.rs`), separate from composer
/// caps. The engine refuses an upload above the negotiated bound (it fails the
/// upload with an error, it does not ship an `oversize` state).
pub const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;

const ENVELOPE_DOMAIN: &[u8] = b"longhouse-envelope-v2\0";
const MAX_OPAQUE_SOURCE_ID_BYTES: usize = 4_096;
const MAX_TENANT_OR_MACHINE_BYTES: usize = 255;
const MAX_PROVIDER_BYTES: usize = 32;
const MAX_RENDER_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_RENDER_SHORT_TEXT_BYTES: usize = 255;
const MAX_RENDER_KIND_BYTES: usize = 64;
const MAX_INTENT_BYTES: usize = 2_048;
const MAX_COMMAND_NAME_BYTES: usize = 64;
const MAX_COMMAND_DESCRIPTION_CHARS: usize = 500;
const MAX_COMPACTION_ID_BYTES: usize = 255;
const MAX_COMPACTION_COVERS: usize = 256;

const EXPECTED_ENVELOPE_FIELDS: &[&str] = &[
    "protocol_version",
    "tenant_id",
    "machine_id",
    "session_id",
    "provider",
    "opaque_source_id",
    "source_epoch",
    "predecessor_source_epoch",
    "epoch_opened_at",
    "range_kind",
    "range_start",
    "range_end",
    "render",
    "media",
    "session",
    "records",
    "expected_envelope_id",
];

const OPTIONAL_ENVELOPE_FIELDS: &[&str] = &["facts"];

const VALID_PROVENANCE_KINDS: &[&str] = &[
    "native",
    "legacy_source_lines",
    "legacy_fallback",
    "legacy_normalized_event",
];

const VALID_RENDER_ROLES: &[&str] = &["user", "assistant", "tool", "system"];

const VALID_INTERACTION_KINDS: &[&str] = &[
    "durable_user_message",
    "local_control",
    "local_control_output",
    "provider_system",
    "provider_reasoning",
    "provider_notification",
    "compaction_boundary",
    "conversation_boundary",
    "unknown_user_input",
];

const RENDER_RECORD_FIELDS: &[&str] = &[
    "event_id",
    "order_time_us",
    "source_position",
    "event_subordinal",
    "role",
    "content_text",
    "tool_name",
    "tool_input_json",
    "tool_output_text",
    "tool_call_id",
    "thread_id",
    "branch_kind",
    "parent_uuid",
    "raw_record_ordinal",
    "interaction_kind",
    "item",
];

const COMPACTION_PARTS: &[&str] = &["marker", "summary", "whole"];
const COMPACTION_KINDS: &[&str] = &["full", "micro"];
const COMPACTION_SUMMARIES: &[&str] = &["text", "encrypted"];
const COMPACTION_COUNTS: &[&str] = &[
    "pre_tokens",
    "post_tokens",
    "summary_tokens",
    "tokens_saved",
    "duration_ms",
];

// ---------------------------------------------------------------------------
// Public error & data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectStoreError {
    /// Unsupported Content-Encoding (only `zstd` and `identity` are accepted).
    UnsupportedEncoding(String),
    /// Wire body, decompressed payload, or object exceeds protocol size limits.
    PayloadTooLarge(String),
    /// Malformed zstd stream or invalid JSON payload.
    InvalidEncoding(String),
    /// Contract validation failure (fields, hashes, UUIDs, ranges, ordering).
    Validation(String),
    /// Path traversal, absolute path, symlink escape, or non-canonical key.
    InvalidPath(String),
    /// Target object does not exist on disk.
    NotFound(String),
    /// On-disk bytes failed SHA-256 verification, exceeded bounds, or differed on replay.
    Corrupt(String),
    /// Filesystem I/O failure.
    Io(String),
}

impl fmt::Display for ObjectStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedEncoding(msg)
            | Self::PayloadTooLarge(msg)
            | Self::InvalidEncoding(msg)
            | Self::Validation(msg)
            | Self::InvalidPath(msg)
            | Self::NotFound(msg)
            | Self::Corrupt(msg)
            | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ObjectStoreError {}

pub(crate) struct PreparedObject {
    pub(crate) meta: SealedObject,
    compressed: Vec<u8>,
    max: usize,
}

impl PreparedObject {
    pub(crate) fn persist(
        self,
        store: &ImmutableObjectStore,
    ) -> Result<SealedObject, ObjectStoreError> {
        store.atomic_write_if_absent(
            &self.meta.object_path,
            &self.meta.object_hash,
            &self.compressed,
            self.max,
        )?;
        Ok(self.meta)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedObject {
    /// Relative POSIX path under `objects_root`.
    pub object_path: String,
    /// Lowercase 64-char SHA-256 hex of the stored (compressed for raw/render, raw for media) bytes.
    pub object_hash: String,
    /// Lowercase 64-char SHA-256 hex of the uncompressed payload bytes.
    pub payload_hash: String,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedEnvelopeWire {
    /// Parsed wire envelope JSON object (all envelope metadata, session, render,
    /// media, and optional facts; `records` is extracted into [`Self::records`]).
    pub header: serde_json::Value,
    pub records: Vec<EnvelopeRecord>,
    /// Decompressed JSON wire bytes as received (or decompressed from zstd).
    pub raw_payload_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvelopeRecord {
    pub ordinal: u64,
    pub source_position: u64,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Hashing, identity, and path helpers
// ---------------------------------------------------------------------------

pub fn is_lower_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn is_canonical_uuid(value: &str) -> bool {
    match Uuid::parse_str(value) {
        Ok(parsed) => parsed.hyphenated().to_string() == value,
        Err(_) => false,
    }
}

pub fn is_valid_provider_token(provider: &str) -> bool {
    let bytes = provider.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PROVIDER_BYTES {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn raw_object_relative_path(object_hash: &str) -> Result<String, ObjectStoreError> {
    if !is_lower_sha256(object_hash) {
        return Err(ObjectStoreError::Validation(
            "raw object hash must be lowercase 64-char SHA-256 hex".to_string(),
        ));
    }
    Ok(format!("raw/v2/{}/{object_hash}.zst", &object_hash[..2]))
}

pub fn render_object_relative_path(object_hash: &str) -> Result<String, ObjectStoreError> {
    if !is_lower_sha256(object_hash) {
        return Err(ObjectStoreError::Validation(
            "render object hash must be lowercase 64-char SHA-256 hex".to_string(),
        ));
    }
    Ok(format!("render/v2/{}/{object_hash}.zst", &object_hash[..2]))
}

pub fn media_object_relative_path(sha256: &str) -> Result<String, ObjectStoreError> {
    if !is_lower_sha256(sha256) {
        return Err(ObjectStoreError::Validation(
            "media sha256 must be lowercase 64-char SHA-256 hex".to_string(),
        ));
    }
    Ok(format!(
        "media/v2/sha256/{}/{}/{sha256}.bin",
        &sha256[..2],
        &sha256[2..4]
    ))
}

/// Encode the byte-exact storage-v2 envelope identity preimage matching
/// `server/zerg/provider_contract/storage_envelope_contract.py::encode_envelope_preimage`
/// and `engine/src/storage_v2_contract.rs::encode_envelope_preimage`.
#[allow(clippy::too_many_arguments)]
pub fn encode_envelope_preimage(
    tenant_id: &str,
    machine_id: &str,
    provider: &str,
    opaque_source_id: &str,
    source_epoch: Uuid,
    range_kind: &str,
    range_start: u64,
    range_end: u64,
    record_hashes: &[[u8; 32]],
) -> Result<Vec<u8>, ObjectStoreError> {
    if !is_valid_provider_token(provider) {
        return Err(ObjectStoreError::Validation(
            "provider must be canonical lowercase ASCII".to_string(),
        ));
    }
    let range_kind_tag: u8 = match range_kind {
        "byte_offset" => 1,
        "record_ordinal" => 2,
        _ => {
            return Err(ObjectStoreError::Validation(
                "range_kind must be byte_offset or record_ordinal".to_string(),
            ));
        }
    };
    if range_start > range_end {
        return Err(ObjectStoreError::Validation(
            "range must be an unsigned [start, end) interval".to_string(),
        ));
    }
    if range_start == range_end && !record_hashes.is_empty() {
        return Err(ObjectStoreError::Validation(
            "an empty range cannot contain records".to_string(),
        ));
    }
    if range_start < range_end && record_hashes.is_empty() {
        return Err(ObjectStoreError::Validation(
            "a non-empty range must contain records".to_string(),
        ));
    }
    let record_count = u32::try_from(record_hashes.len())
        .map_err(|_| ObjectStoreError::Validation("record count exceeds u32".to_string()))?;

    let mut preimage = Vec::with_capacity(
        ENVELOPE_DOMAIN.len()
            + 16
            + tenant_id.len()
            + machine_id.len()
            + provider.len()
            + opaque_source_id.len()
            + 16
            + 1
            + 8
            + 8
            + 4
            + record_hashes.len() * 32,
    );
    preimage.extend_from_slice(ENVELOPE_DOMAIN);
    push_u32_bytes(&mut preimage, tenant_id.as_bytes(), "tenant_id")?;
    push_u32_bytes(&mut preimage, machine_id.as_bytes(), "machine_id")?;
    push_u32_bytes(&mut preimage, provider.as_bytes(), "provider")?;
    push_u32_bytes(
        &mut preimage,
        opaque_source_id.as_bytes(),
        "opaque_source_id",
    )?;
    preimage.extend_from_slice(source_epoch.as_bytes());
    preimage.push(range_kind_tag);
    preimage.extend_from_slice(&range_start.to_be_bytes());
    preimage.extend_from_slice(&range_end.to_be_bytes());
    preimage.extend_from_slice(&record_count.to_be_bytes());
    for hash in record_hashes {
        preimage.extend_from_slice(hash);
    }
    Ok(preimage)
}

/// Compute the canonical 64-char lowercase hex `envelope_id` over `records`.
#[allow(clippy::too_many_arguments)]
pub fn compute_envelope_id(
    tenant_id: &str,
    machine_id: &str,
    provider: &str,
    opaque_source_id: &str,
    source_epoch: Uuid,
    range_kind: &str,
    range_start: u64,
    range_end: u64,
    records: &[EnvelopeRecord],
) -> Result<String, ObjectStoreError> {
    let record_hashes: Vec<[u8; 32]> = records
        .iter()
        .map(|rec| Sha256::digest(&rec.data).into())
        .collect();
    let preimage = encode_envelope_preimage(
        tenant_id,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        range_kind,
        range_start,
        range_end,
        &record_hashes,
    )?;
    Ok(sha256_hex(&preimage))
}

fn push_u32_bytes(target: &mut Vec<u8>, bytes: &[u8], field: &str) -> Result<(), ObjectStoreError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| ObjectStoreError::Validation(format!("{field} exceeds u32 byte length")))?;
    target.extend_from_slice(&len.to_be_bytes());
    target.extend_from_slice(bytes);
    Ok(())
}

// ---------------------------------------------------------------------------
// Wire decoding & canonical raw/render payload encoders
// ---------------------------------------------------------------------------

/// Decode and validate one HTTP storage-v2 envelope wire body.
///
/// Mirrors `agents_storage_v2.py::_read_bounded_json` + `_decode_zstd_envelope`
/// and `envelope_wire.py::parse_envelope` / `engine/src/storage_v2_wire.rs`:
/// - Supports `identity` (or absent/empty) and `zstd` `Content-Encoding`.
/// - Bounds both wire input and zstd-decompressed output to [`MAX_WIRE_BODY_BYTES`]
///   (48 MiB) and decoder window memory to 32 MiB (`window_log_max = 25`).
/// - Parses the JSON envelope object, validates the protocol-v2 top-level field
///   set, decodes each record (`data` UTF-8 string or `data_b64` strict standard
///   base64) within [`MAX_RAW_RECORDS`] and [`MAX_RAW_RECORD_BYTES`], validates
///   range contiguity, and verifies `expected_envelope_id` against the exact
///   source record bytes.
pub fn decode_envelope_wire(
    bytes: &[u8],
    content_encoding: Option<&str>,
) -> Result<DecodedEnvelopeWire, ObjectStoreError> {
    if bytes.len() > MAX_WIRE_BODY_BYTES {
        return Err(ObjectStoreError::PayloadTooLarge(format!(
            "storage-v2 wire body exceeds {MAX_WIRE_BODY_BYTES} bytes"
        )));
    }

    let encoding = content_encoding
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "identity".to_string());

    let raw_payload_bytes = match encoding.as_str() {
        "identity" => bytes.to_vec(),
        "zstd" => {
            decompress_zstd_bounded_with_window(bytes, MAX_WIRE_BODY_BYTES, ZSTD_MAX_WINDOW_LOG)?
        }
        _ => {
            return Err(ObjectStoreError::UnsupportedEncoding(
                "storage-v2 accepts zstd or identity envelope bodies".to_string(),
            ));
        }
    };

    let parsed: Value = serde_json::from_slice(&raw_payload_bytes).map_err(|err| {
        ObjectStoreError::InvalidEncoding(format!("storage-v2 body is not valid JSON: {err}"))
    })?;
    let mut obj = match parsed {
        Value::Object(map) => map,
        _ => {
            return Err(ObjectStoreError::Validation(
                "storage-v2 body must be a JSON object".to_string(),
            ));
        }
    };

    // Strict top-level protocol v2 field set (17 required + optional `facts`).
    for &required in EXPECTED_ENVELOPE_FIELDS {
        if !obj.contains_key(required) {
            return Err(ObjectStoreError::Validation(
                "storage-v2 envelope fields do not match protocol v2".to_string(),
            ));
        }
    }
    for key in obj.keys() {
        if !EXPECTED_ENVELOPE_FIELDS.contains(&key.as_str())
            && !OPTIONAL_ENVELOPE_FIELDS.contains(&key.as_str())
        {
            return Err(ObjectStoreError::Validation(
                "storage-v2 envelope fields do not match protocol v2".to_string(),
            ));
        }
    }

    if obj.get("protocol_version").and_then(Value::as_u64) != Some(2) {
        return Err(ObjectStoreError::Validation(
            "protocol_version must be 2".to_string(),
        ));
    }

    let tenant_id = require_nonempty_str(
        obj.get("tenant_id"),
        "tenant_id",
        MAX_TENANT_OR_MACHINE_BYTES,
    )?;
    let machine_id = require_nonempty_str(
        obj.get("machine_id"),
        "machine_id",
        MAX_TENANT_OR_MACHINE_BYTES,
    )?;
    let provider = require_nonempty_str(obj.get("provider"), "provider", MAX_PROVIDER_BYTES)?;
    if !is_valid_provider_token(provider) {
        return Err(ObjectStoreError::Validation(
            "provider must be canonical lowercase ASCII".to_string(),
        ));
    }
    let opaque_source_id = require_nonempty_str(
        obj.get("opaque_source_id"),
        "opaque_source_id",
        MAX_OPAQUE_SOURCE_ID_BYTES,
    )?;
    let _session_id = require_canonical_uuid(obj.get("session_id"), "session_id")?;
    let source_epoch = require_canonical_uuid(obj.get("source_epoch"), "source_epoch")?;
    if let Some(pred) = obj.get("predecessor_source_epoch") {
        if !pred.is_null() {
            let _ = require_canonical_uuid(Some(pred), "predecessor_source_epoch")?;
        }
    }
    let range_kind = obj
        .get("range_kind")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ObjectStoreError::Validation(
                "range_kind must be byte_offset or record_ordinal".to_string(),
            )
        })?;
    if range_kind != "byte_offset" && range_kind != "record_ordinal" {
        return Err(ObjectStoreError::Validation(
            "range_kind must be byte_offset or record_ordinal".to_string(),
        ));
    }
    let range_start = require_strict_u64(obj.get("range_start"), "range_start")?;
    let range_end = require_strict_u64(obj.get("range_end"), "range_end")?;
    let expected_envelope_id = obj
        .get("expected_envelope_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_sha256(s))
        .ok_or_else(|| {
            ObjectStoreError::Validation(
                "expected_envelope_id must be lowercase SHA-256 hex".to_string(),
            )
        })?
        .to_string();

    let wire_records = obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ObjectStoreError::Validation(format!(
                "records must contain at most {MAX_RAW_RECORDS} items"
            ))
        })?;
    if wire_records.len() > MAX_RAW_RECORDS {
        return Err(ObjectStoreError::Validation(format!(
            "records must contain at most {MAX_RAW_RECORDS} items"
        )));
    }

    let mut records = Vec::with_capacity(wire_records.len());
    let mut total_record_bytes: usize = 0;
    for (idx, item) in wire_records.iter().enumerate() {
        let map = item.as_object().ok_or_else(|| {
            ObjectStoreError::Validation(
                "each record must contain source_position and one of data or data_b64".to_string(),
            )
        })?;
        if map.len() != 2 || !map.contains_key("source_position") {
            return Err(ObjectStoreError::Validation(
                "each record must contain source_position and one of data or data_b64".to_string(),
            ));
        }
        let source_position =
            require_strict_u64(map.get("source_position"), "record source_position")?;
        let data = match (map.get("data"), map.get("data_b64")) {
            (Some(Value::String(text)), None) => text.as_bytes().to_vec(),
            (None, Some(Value::String(encoded))) => {
                BASE64_STANDARD.decode(encoded).map_err(|_| {
                    ObjectStoreError::Validation("record data_b64 is invalid base64".to_string())
                })?
            }
            (Some(_), None) => {
                return Err(ObjectStoreError::Validation(
                    "record data must be a string".to_string(),
                ));
            }
            (None, Some(_)) => {
                return Err(ObjectStoreError::Validation(
                    "record data_b64 must be a string".to_string(),
                ));
            }
            _ => {
                return Err(ObjectStoreError::Validation(
                    "each record must contain source_position and one of data or data_b64"
                        .to_string(),
                ));
            }
        };

        total_record_bytes = total_record_bytes.saturating_add(data.len());
        if total_record_bytes > MAX_RAW_RECORD_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(format!(
                "raw record bytes exceed {MAX_RAW_RECORD_BYTES}"
            )));
        }

        records.push(EnvelopeRecord {
            ordinal: idx as u64,
            source_position,
            data,
        });
    }

    validate_raw_record_coverage(range_kind, range_start, range_end, &records)?;

    let computed = compute_envelope_id(
        tenant_id,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        range_kind,
        range_start,
        range_end,
        &records,
    )?;
    if computed != expected_envelope_id {
        return Err(ObjectStoreError::Validation(
            "expected_envelope_id does not match the exact source bytes".to_string(),
        ));
    }

    obj.remove("records");

    Ok(DecodedEnvelopeWire {
        header: Value::Object(obj),
        records,
        raw_payload_bytes,
    })
}

/// Encode a deterministic canonical `LHRAW2\x00\x00` uncompressed raw-object payload
/// matching `server/zerg/storage_v2/raw_objects.py::encode_raw_object` byte-for-byte.
///
/// `spec` may be either a [`DecodedEnvelopeWire::header`] or a manually constructed
/// JSON object with `tenant_id`, `machine_id`, `session_id`, `provider`,
/// `opaque_source_id`, `source_epoch`, `range_kind`, `range_start`, `range_end`,
/// and optional `provenance_kind` (defaults to `"native"`).
pub fn encode_raw_object_payload(
    spec: &serde_json::Value,
    records: &[EnvelopeRecord],
) -> Result<Vec<u8>, ObjectStoreError> {
    let obj = spec.as_object().ok_or_else(|| {
        ObjectStoreError::Validation("raw object spec must be a JSON object".to_string())
    })?;

    let tenant_id = require_nonempty_str(
        obj.get("tenant_id"),
        "tenant_id",
        MAX_TENANT_OR_MACHINE_BYTES,
    )?;
    let machine_id = require_nonempty_str(
        obj.get("machine_id"),
        "machine_id",
        MAX_TENANT_OR_MACHINE_BYTES,
    )?;
    let session_id = require_canonical_uuid(obj.get("session_id"), "session_id")?;
    let provider = require_nonempty_str(obj.get("provider"), "provider", MAX_PROVIDER_BYTES)?;
    if !is_valid_provider_token(provider) {
        return Err(ObjectStoreError::Validation(
            "provider must be canonical lowercase ASCII".to_string(),
        ));
    }
    let opaque_source_id = require_nonempty_str(
        obj.get("opaque_source_id"),
        "opaque_source_id",
        MAX_OPAQUE_SOURCE_ID_BYTES,
    )?;
    let source_epoch = require_canonical_uuid(obj.get("source_epoch"), "source_epoch")?;
    let range_kind = obj
        .get("range_kind")
        .and_then(Value::as_str)
        .ok_or_else(|| ObjectStoreError::Validation("unsupported range_kind".to_string()))?;
    let range_start = require_u64_or_decimal_str(obj.get("range_start"), "range_start")?;
    let range_end = require_u64_or_decimal_str(obj.get("range_end"), "range_end")?;
    let provenance_kind = match obj.get("provenance_kind") {
        None | Some(Value::Null) => "native",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(ObjectStoreError::Validation(
                "unsupported provenance_kind".to_string(),
            ));
        }
    };
    if !VALID_PROVENANCE_KINDS.contains(&provenance_kind) {
        return Err(ObjectStoreError::Validation(
            "unsupported provenance_kind".to_string(),
        ));
    }

    if records.len() > MAX_RAW_RECORDS {
        return Err(ObjectStoreError::Validation(
            "raw object exceeds 10000 records".to_string(),
        ));
    }
    let mut total_record_bytes: usize = 0;
    for rec in records {
        total_record_bytes = total_record_bytes.saturating_add(rec.data.len());
        if total_record_bytes > MAX_RAW_RECORD_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(
                "raw record bytes exceed 32 MiB".to_string(),
            ));
        }
    }
    validate_raw_record_coverage(range_kind, range_start, range_end, records)?;

    let computed_envelope_id = compute_envelope_id(
        tenant_id,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        range_kind,
        range_start,
        range_end,
        records,
    )?;

    if let Some(declared) = obj
        .get("envelope_id")
        .or_else(|| obj.get("expected_envelope_id"))
        .and_then(Value::as_str)
    {
        if declared != computed_envelope_id {
            return Err(ObjectStoreError::Validation(
                "declared envelope_id does not match computed envelope_id".to_string(),
            ));
        }
    }

    let mut header = Map::new();
    header.insert(
        "envelope_id".to_string(),
        Value::String(computed_envelope_id),
    );
    header.insert(
        "format_version".to_string(),
        Value::Number((RAW_FORMAT_VERSION as u64).into()),
    );
    header.insert(
        "machine_id".to_string(),
        Value::String(machine_id.to_string()),
    );
    header.insert(
        "opaque_source_id".to_string(),
        Value::String(opaque_source_id.to_string()),
    );
    header.insert(
        "provenance_kind".to_string(),
        Value::String(provenance_kind.to_string()),
    );
    header.insert("provider".to_string(), Value::String(provider.to_string()));
    header.insert(
        "range_end".to_string(),
        Value::String(range_end.to_string()),
    );
    header.insert(
        "range_kind".to_string(),
        Value::String(range_kind.to_string()),
    );
    header.insert(
        "range_start".to_string(),
        Value::String(range_start.to_string()),
    );
    header.insert(
        "record_count".to_string(),
        Value::Number((records.len() as u64).into()),
    );
    header.insert(
        "session_id".to_string(),
        Value::String(session_id.hyphenated().to_string()),
    );
    header.insert(
        "source_epoch".to_string(),
        Value::String(source_epoch.hyphenated().to_string()),
    );
    header.insert(
        "tenant_id".to_string(),
        Value::String(tenant_id.to_string()),
    );

    let header_bytes = canonical_json_bytes(&Value::Object(header))?;
    if header_bytes.len() > MAX_RAW_HEADER_BYTES {
        return Err(ObjectStoreError::PayloadTooLarge(
            "raw object header exceeds 16 KiB".to_string(),
        ));
    }

    let expected_len =
        RAW_OBJECT_MAGIC.len() + 8 + header_bytes.len() + records.len() * 12 + total_record_bytes;
    if expected_len > MAX_RAW_ENCODED_BYTES {
        return Err(ObjectStoreError::PayloadTooLarge(
            "encoded raw object exceeds its bound".to_string(),
        ));
    }

    let mut encoded = Vec::with_capacity(expected_len);
    encoded.extend_from_slice(RAW_OBJECT_MAGIC);
    encoded.extend_from_slice(&RAW_FORMAT_VERSION.to_be_bytes());
    encoded.extend_from_slice(&0u16.to_be_bytes());
    encoded.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    encoded.extend_from_slice(&header_bytes);
    for rec in records {
        let len = u32::try_from(rec.data.len()).map_err(|_| {
            ObjectStoreError::PayloadTooLarge("raw record length exceeds u32".to_string())
        })?;
        encoded.extend_from_slice(&rec.source_position.to_be_bytes());
        encoded.extend_from_slice(&len.to_be_bytes());
        encoded.extend_from_slice(&rec.data);
    }

    Ok(encoded)
}

/// Encode a deterministic canonical storage-v2 render object JSON payload
/// matching `server/zerg/storage_v2/render_objects.py::encode_render_object` byte-for-byte.
pub fn encode_render_object_payload(spec: &serde_json::Value) -> Result<Vec<u8>, ObjectStoreError> {
    let obj = spec.as_object().ok_or_else(|| {
        ObjectStoreError::Validation("render object spec must be a JSON object".to_string())
    })?;

    if let Some(ver) = obj.get("format_version") {
        if ver.as_u64() != Some(RENDER_FORMAT_VERSION as u64) {
            return Err(ObjectStoreError::Validation(format!(
                "render format_version must be {RENDER_FORMAT_VERSION}"
            )));
        }
    }

    let session_id = require_canonical_uuid(obj.get("session_id"), "session_id")?;
    let render_generation = require_canonical_uuid(
        obj.get("render_generation")
            .or_else(|| obj.get("generation_id")),
        "render_generation",
    )?;
    let parser_revision = require_nonempty_str(obj.get("parser_revision"), "parser_revision", 128)?;
    let ordering_revision =
        require_nonempty_str(obj.get("ordering_revision"), "ordering_revision", 128)?;
    let machine_id = require_nonempty_str(
        obj.get("machine_id"),
        "machine_id",
        MAX_TENANT_OR_MACHINE_BYTES,
    )?;
    let provider = require_nonempty_str(obj.get("provider"), "provider", MAX_PROVIDER_BYTES)?;
    if !is_valid_provider_token(provider) {
        return Err(ObjectStoreError::Validation(
            "provider must be canonical lowercase ASCII".to_string(),
        ));
    }
    let opaque_source_id = require_nonempty_str(
        obj.get("opaque_source_id"),
        "opaque_source_id",
        MAX_OPAQUE_SOURCE_ID_BYTES,
    )?;
    let source_epoch = require_canonical_uuid(obj.get("source_epoch"), "source_epoch")?;
    let source_envelope_id = obj
        .get("source_envelope_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_sha256(s))
        .ok_or_else(|| {
            ObjectStoreError::Validation(
                "source_envelope_id must be lowercase SHA-256 hex".to_string(),
            )
        })?;

    let raw_records = obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ObjectStoreError::Validation("render object records must be an array".to_string())
        })?;
    if raw_records.len() > MAX_RENDER_EVENTS {
        return Err(ObjectStoreError::Validation(
            "render object exceeds 10000 events".to_string(),
        ));
    }

    let mut canonical_records = Vec::with_capacity(raw_records.len());
    let mut previous_order: Option<(i64, u64, u32)> = None;

    for raw_rec in raw_records {
        let rec = raw_rec.as_object().ok_or_else(|| {
            ObjectStoreError::Validation("each render record must be a JSON object".to_string())
        })?;
        for key in rec.keys() {
            if !RENDER_RECORD_FIELDS.contains(&key.as_str()) {
                return Err(ObjectStoreError::Validation(format!(
                    "render record contains unknown field {key}"
                )));
            }
        }

        let event_id = require_nonempty_str(
            rec.get("event_id"),
            "render event_id",
            MAX_RENDER_SHORT_TEXT_BYTES,
        )?;
        let order_time_us = require_strict_i64(rec.get("order_time_us"), "render order_time_us")?;
        if !(MIN_ORDER_TIME_US..=MAX_ORDER_TIME_US).contains(&order_time_us) {
            return Err(ObjectStoreError::Validation(
                "render order_time_us is outside the representable timestamp range".to_string(),
            ));
        }
        let source_position =
            require_strict_u64(rec.get("source_position"), "render source_position")?;
        let event_subordinal_u64 =
            require_strict_u64(rec.get("event_subordinal"), "render event_subordinal")?;
        let event_subordinal = u32::try_from(event_subordinal_u64).map_err(|_| {
            ObjectStoreError::Validation(
                "render source position/subordinal is out of range".to_string(),
            )
        })?;
        let role = rec
            .get("role")
            .and_then(Value::as_str)
            .filter(|r| VALID_RENDER_ROLES.contains(r))
            .ok_or_else(|| {
                ObjectStoreError::Validation("render role or raw locator is invalid".to_string())
            })?;
        let raw_record_ordinal = match rec.get("raw_record_ordinal") {
            None | Some(Value::Null) => 0u64,
            Some(v) => require_strict_u64(Some(v), "render raw_record_ordinal")?,
        };
        if raw_record_ordinal >= MAX_RENDER_EVENTS as u64 {
            return Err(ObjectStoreError::Validation(
                "render role or raw locator is invalid".to_string(),
            ));
        }

        // Within one render object, (machine_id, provider, opaque_source_id, source_epoch)
        // are constant, so strict order on the 7-tuple reduces to (order_time_us,
        // source_position, event_subordinal).
        let current_order = (order_time_us, source_position, event_subordinal);
        if let Some(prev) = previous_order {
            if current_order <= prev {
                return Err(ObjectStoreError::Validation(
                    "render events must be strictly ordered".to_string(),
                ));
            }
        }
        previous_order = Some(current_order);

        let mut out_rec = Map::new();
        out_rec.insert("event_id".to_string(), Value::String(event_id.to_string()));
        out_rec.insert(
            "order_time_us".to_string(),
            Value::Number(order_time_us.into()),
        );
        out_rec.insert(
            "source_position".to_string(),
            Value::Number(source_position.into()),
        );
        out_rec.insert(
            "event_subordinal".to_string(),
            Value::Number((event_subordinal as u64).into()),
        );
        out_rec.insert("role".to_string(), Value::String(role.to_string()));
        out_rec.insert(
            "raw_record_ordinal".to_string(),
            Value::Number(raw_record_ordinal.into()),
        );

        for &(field, max_bytes) in &[
            ("content_text", MAX_RENDER_TEXT_BYTES),
            ("tool_name", MAX_RENDER_SHORT_TEXT_BYTES),
            ("tool_output_text", MAX_RENDER_TEXT_BYTES),
            ("tool_call_id", MAX_RENDER_SHORT_TEXT_BYTES),
            ("thread_id", MAX_RENDER_SHORT_TEXT_BYTES),
            ("branch_kind", MAX_RENDER_KIND_BYTES),
            ("parent_uuid", MAX_RENDER_SHORT_TEXT_BYTES),
            ("interaction_kind", MAX_RENDER_KIND_BYTES),
        ] {
            if let Some(val) = rec.get(field) {
                if !val.is_null() {
                    let s = val.as_str().ok_or_else(|| {
                        ObjectStoreError::Validation(format!(
                            "render {field} is invalid or exceeds its bound"
                        ))
                    })?;
                    if s.len() > max_bytes {
                        return Err(ObjectStoreError::Validation(format!(
                            "render {field} is invalid or exceeds its bound"
                        )));
                    }
                    if field == "interaction_kind" && !VALID_INTERACTION_KINDS.contains(&s) {
                        return Err(ObjectStoreError::Validation(
                            "render interaction_kind is not a known semantic fact".to_string(),
                        ));
                    }
                    out_rec.insert(field.to_string(), Value::String(s.to_string()));
                }
            }
        }

        if let Some(tool_input) = rec.get("tool_input_json") {
            if !tool_input.is_null() {
                let encoded_tool = canonical_json_bytes(tool_input)?;
                if encoded_tool.len() > MAX_RENDER_TEXT_BYTES {
                    return Err(ObjectStoreError::Validation(
                        "render tool_input_json exceeds its bound".to_string(),
                    ));
                }
                out_rec.insert("tool_input_json".to_string(), tool_input.clone());
            }
        }

        if let Some(item) = rec.get("item") {
            if !item.is_null() {
                validate_render_item(item)?;
                out_rec.insert("item".to_string(), item.clone());
            }
        }

        canonical_records.push(Value::Object(out_rec));
    }

    let mut payload = Map::new();
    payload.insert(
        "format_version".to_string(),
        Value::Number((RENDER_FORMAT_VERSION as u64).into()),
    );
    payload.insert(
        "machine_id".to_string(),
        Value::String(machine_id.to_string()),
    );
    payload.insert(
        "opaque_source_id".to_string(),
        Value::String(opaque_source_id.to_string()),
    );
    payload.insert(
        "ordering_revision".to_string(),
        Value::String(ordering_revision.to_string()),
    );
    payload.insert(
        "parser_revision".to_string(),
        Value::String(parser_revision.to_string()),
    );
    payload.insert("provider".to_string(), Value::String(provider.to_string()));
    payload.insert("records".to_string(), Value::Array(canonical_records));
    payload.insert(
        "render_generation".to_string(),
        Value::String(render_generation.hyphenated().to_string()),
    );
    payload.insert(
        "session_id".to_string(),
        Value::String(session_id.hyphenated().to_string()),
    );
    payload.insert(
        "source_envelope_id".to_string(),
        Value::String(source_envelope_id.to_string()),
    );
    payload.insert(
        "source_epoch".to_string(),
        Value::String(source_epoch.hyphenated().to_string()),
    );

    let encoded = canonical_json_bytes(&Value::Object(payload))?;
    if encoded.len() > MAX_RENDER_BYTES {
        return Err(ObjectStoreError::PayloadTooLarge(
            "render object exceeds 4 MiB".to_string(),
        ));
    }
    Ok(encoded)
}

// ---------------------------------------------------------------------------
// Per-tenant ImmutableObjectStore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ImmutableObjectStore {
    objects_root: PathBuf,
}

impl ImmutableObjectStore {
    pub fn new(objects_root: PathBuf) -> Self {
        Self { objects_root }
    }

    pub fn root(&self) -> &Path {
        &self.objects_root
    }

    /// Compress and atomically seal a canonical `LHRAW2\x00\x00` raw payload
    /// under `raw/v2/{object_hash[..2]}/{object_hash}.zst`.
    pub fn seal_raw_object(
        &self,
        tenant_id: &str,
        envelope_id: &str,
        canonical_payload: &[u8],
    ) -> Result<SealedObject, ObjectStoreError> {
        self.prepare_raw_object(tenant_id, envelope_id, canonical_payload)?
            .persist(self)
    }

    pub(crate) fn prepare_raw_object(
        &self,
        tenant_id: &str,
        envelope_id: &str,
        canonical_payload: &[u8],
    ) -> Result<PreparedObject, ObjectStoreError> {
        validate_tenant_id(tenant_id)?;
        if !is_lower_sha256(envelope_id) {
            return Err(ObjectStoreError::Validation(
                "envelope_id must be lowercase 64-char SHA-256 hex".to_string(),
            ));
        }
        if canonical_payload.len() > MAX_RAW_ENCODED_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(format!(
                "raw object payload exceeds {MAX_RAW_ENCODED_BYTES} bytes"
            )));
        }
        verify_raw_payload_header_matches(canonical_payload, tenant_id, envelope_id)?;

        let payload_hash = sha256_hex(canonical_payload);
        // Match raw_objects.py: level 5 for >= 64 KiB, else level 3, with checksum & content size.
        let level = if canonical_payload.len() >= 64 * 1024 {
            5
        } else {
            3
        };
        let compressed = compress_zstd_framed(canonical_payload, level)?;
        if compressed.len() > MAX_RAW_COMPRESSED_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(
                "compressed raw object exceeds 40 MiB".to_string(),
            ));
        }

        let object_hash = sha256_hex(&compressed);
        let object_path = raw_object_relative_path(&object_hash)?;
        Ok(PreparedObject {
            meta: SealedObject {
                object_path,
                object_hash,
                payload_hash,
                compressed_bytes: compressed.len() as u64,
                uncompressed_bytes: canonical_payload.len() as u64,
            },
            compressed,
            max: MAX_RAW_COMPRESSED_BYTES,
        })
    }

    /// Compress and atomically seal a canonical storage-v2 render JSON payload
    /// under `render/v2/{object_hash[..2]}/{object_hash}.zst`.
    pub fn seal_render_object(
        &self,
        tenant_id: &str,
        render_object_id: &str,
        canonical_payload: &[u8],
    ) -> Result<SealedObject, ObjectStoreError> {
        self.prepare_render_object(tenant_id, render_object_id, canonical_payload)?
            .persist(self)
    }

    pub(crate) fn prepare_render_object(
        &self,
        tenant_id: &str,
        render_object_id: &str,
        canonical_payload: &[u8],
    ) -> Result<PreparedObject, ObjectStoreError> {
        validate_tenant_id(tenant_id)?;
        if render_object_id.len() > MAX_RENDER_SHORT_TEXT_BYTES
            || render_object_id.contains('\0')
            || render_object_id.contains('/')
            || render_object_id.contains('\\')
            || render_object_id.contains("..")
        {
            return Err(ObjectStoreError::Validation(
                "render_object_id contains disallowed characters".to_string(),
            ));
        }
        if canonical_payload.is_empty() {
            return Err(ObjectStoreError::Validation(
                "render object payload cannot be empty".to_string(),
            ));
        }
        if canonical_payload.len() > MAX_RENDER_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(
                "render object exceeds 4 MiB".to_string(),
            ));
        }

        let payload_hash = sha256_hex(canonical_payload);
        // Match render_objects.py: level 7 for >= 64 KiB, else level 3, with checksum & content size.
        let level = if canonical_payload.len() >= 64 * 1024 {
            7
        } else {
            3
        };
        let compressed = compress_zstd_framed(canonical_payload, level)?;
        if compressed.len() > MAX_RENDER_COMPRESSED_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(
                "compressed render object exceeds 8 MiB".to_string(),
            ));
        }

        let object_hash = sha256_hex(&compressed);
        let object_path = render_object_relative_path(&object_hash)?;
        Ok(PreparedObject {
            meta: SealedObject {
                object_path,
                object_hash,
                payload_hash,
                compressed_bytes: compressed.len() as u64,
                uncompressed_bytes: canonical_payload.len() as u64,
            },
            compressed,
            max: MAX_RENDER_COMPRESSED_BYTES,
        })
    }

    /// Hash-verify and atomically seal one immutable media blob under
    /// `media/v2/sha256/{sha256[..2]}/{sha256[2..4]}/{sha256}.bin`.
    pub fn put_media_blob(
        &self,
        expected_sha256: &str,
        bytes: &[u8],
    ) -> Result<SealedObject, ObjectStoreError> {
        if !is_lower_sha256(expected_sha256) {
            return Err(ObjectStoreError::Validation(
                "expected_sha256 must be lowercase 64-char SHA-256 hex".to_string(),
            ));
        }
        if bytes.is_empty() {
            return Err(ObjectStoreError::Validation(
                "media object cannot be empty".to_string(),
            ));
        }
        if bytes.len() > MAX_MEDIA_BYTES {
            return Err(ObjectStoreError::PayloadTooLarge(format!(
                "media object exceeds {MAX_MEDIA_BYTES} bytes"
            )));
        }

        let actual_sha256 = sha256_hex(bytes);
        if actual_sha256 != expected_sha256 {
            return Err(ObjectStoreError::Validation(
                "media object SHA-256 mismatch".to_string(),
            ));
        }

        let object_path = media_object_relative_path(expected_sha256)?;
        self.atomic_write_if_absent(&object_path, expected_sha256, bytes, MAX_MEDIA_BYTES)?;

        Ok(SealedObject {
            object_path,
            object_hash: actual_sha256.clone(),
            payload_hash: actual_sha256,
            compressed_bytes: bytes.len() as u64,
            uncompressed_bytes: bytes.len() as u64,
        })
    }

    /// Return `Ok(Some(byte_len))` if the content-addressed media blob exists on disk,
    /// or `Ok(None)` if absent.
    pub fn head_media_blob(&self, sha256: &str) -> Result<Option<u64>, ObjectStoreError> {
        let rel_path = media_object_relative_path(sha256)?;
        let path = match self.resolve_existing_path(&rel_path, sha256) {
            Ok(p) => p,
            Err(ObjectStoreError::NotFound(_)) => {
                return match self.read_media_blob(sha256, MAX_MEDIA_BYTES) {
                    Ok(bytes) => Ok(Some(bytes.len() as u64)),
                    Err(ObjectStoreError::NotFound(_)) => Ok(None),
                    Err(err) => Err(err),
                };
            }
            Err(err) => return Err(err),
        };
        let meta = fs::metadata(&path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ObjectStoreError::NotFound(format!("media object not found: {rel_path}"))
            } else {
                ObjectStoreError::Io(format!("stat media object {rel_path} failed: {err}"))
            }
        });
        let meta = match meta {
            Ok(m) => m,
            Err(ObjectStoreError::NotFound(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MEDIA_BYTES as u64 {
            return Err(ObjectStoreError::Corrupt(format!(
                "media object size is invalid: {rel_path}"
            )));
        }
        Ok(Some(meta.len()))
    }

    /// Read and SHA-256 verify a stored media blob, bounded by `min(max_bytes, MAX_MEDIA_BYTES)`.
    pub fn read_media_blob(
        &self,
        sha256: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        let rel_path = media_object_relative_path(sha256)?;
        let bound = max_bytes.min(MAX_MEDIA_BYTES);
        let data = self.read_verified_bytes(&rel_path, sha256, bound)?;
        if data.is_empty() {
            return Err(ObjectStoreError::Corrupt(format!(
                "media object is empty: {rel_path}"
            )));
        }
        Ok(data)
    }

    /// Read a bounded object at `rel_path` under `objects_root`, enforcing
    /// path-traversal protection and canonical lowercase 64-char SHA-256 verification.
    pub fn read_verified_bytes(
        &self,
        rel_path: &str,
        expected_sha256: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        let path = match self.resolve_existing_path(rel_path, expected_sha256) {
            Err(missing @ ObjectStoreError::NotFound(_)) => {
                return longhouse_pack::read_packed(&self.objects_root, rel_path, max_bytes)
                    .map_err(|err| {
                        if longhouse_pack::is_missing(&err) {
                            missing
                        } else {
                            ObjectStoreError::Corrupt(format!(
                                "cannot read packed {rel_path}: {err}"
                            ))
                        }
                    });
            }
            result => result?,
        };
        let file = File::open(&path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ObjectStoreError::NotFound(format!("object not found: {rel_path}"))
            } else {
                ObjectStoreError::Io(format!("failed to open object {rel_path}: {err}"))
            }
        })?;
        let meta = file.metadata().map_err(|err| {
            ObjectStoreError::Io(format!("failed to stat object {rel_path}: {err}"))
        })?;
        if !meta.is_file() {
            return Err(ObjectStoreError::Corrupt(format!(
                "object path is not a regular file: {rel_path}"
            )));
        }

        let mut buf = Vec::new();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| {
                ObjectStoreError::Io(format!("failed reading object {rel_path}: {err}"))
            })?;
        if buf.len() > max_bytes {
            return Err(ObjectStoreError::PayloadTooLarge(format!(
                "object {rel_path} exceeds read bound of {max_bytes} bytes"
            )));
        }
        let actual = sha256_hex(&buf);
        if actual != expected_sha256 {
            return Err(ObjectStoreError::Corrupt(format!(
                "object SHA-256 mismatch for {rel_path}: expected {expected_sha256}, got {actual}"
            )));
        }
        Ok(buf)
    }

    /// Verify `rel_path` hashes to `expected_sha256`, then unlink it and fsync the parent dir.
    /// Returns `Ok(false)` if the object does not exist.
    pub fn delete_verified_object(
        &self,
        rel_path: &str,
        expected_sha256: &str,
        max_bytes: usize,
    ) -> Result<bool, ObjectStoreError> {
        let path = match self.resolve_existing_path(rel_path, expected_sha256) {
            Ok(p) => p,
            Err(ObjectStoreError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        };
        let _verified = self.read_verified_bytes(rel_path, expected_sha256, max_bytes)?;
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(ObjectStoreError::Io(format!(
                    "failed deleting object {rel_path}: {err}"
                )));
            }
        }
        if let Some(parent) = path.parent() {
            fsync_directory(parent)?;
        }
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // Internal path safety & atomic durable write
    // -----------------------------------------------------------------------

    fn resolve_existing_path(
        &self,
        rel_path: &str,
        expected_sha256: &str,
    ) -> Result<PathBuf, ObjectStoreError> {
        if !is_lower_sha256(expected_sha256) {
            return Err(ObjectStoreError::Validation(
                "expected_sha256 must be lowercase 64-char SHA-256 hex".to_string(),
            ));
        }
        let normalized = validate_relative_key(rel_path, expected_sha256)?;
        let canonical_root = fs::canonicalize(&self.objects_root).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ObjectStoreError::NotFound(format!("object not found: {rel_path}"))
            } else {
                ObjectStoreError::InvalidPath(format!(
                    "objects_root {} is inaccessible: {err}",
                    self.objects_root.display()
                ))
            }
        })?;
        let candidate = canonical_root.join(&normalized);
        let canonical_target = fs::canonicalize(&candidate).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ObjectStoreError::NotFound(format!("object not found: {rel_path}"))
            } else {
                ObjectStoreError::InvalidPath(format!("object unreadable ({rel_path}): {err}"))
            }
        })?;
        if !canonical_target.starts_with(&canonical_root) || canonical_target == canonical_root {
            return Err(ObjectStoreError::InvalidPath(
                "object path escapes objects_root".to_string(),
            ));
        }
        Ok(canonical_target)
    }

    /// Atomically write `bytes` to `rel_path` if absent, verifying content-addressing.
    /// Returns `Ok(true)` if an identical verified file already existed, `Ok(false)` if newly written.
    fn atomic_write_if_absent(
        &self,
        rel_path: &str,
        expected_sha256: &str,
        bytes: &[u8],
        max_bytes: usize,
    ) -> Result<bool, ObjectStoreError> {
        if !is_lower_sha256(expected_sha256) {
            return Err(ObjectStoreError::Validation(
                "expected_sha256 must be lowercase 64-char SHA-256 hex".to_string(),
            ));
        }
        if bytes.len() > max_bytes {
            return Err(ObjectStoreError::PayloadTooLarge(format!(
                "object exceeds {max_bytes} bytes"
            )));
        }
        if sha256_hex(bytes) != expected_sha256 {
            return Err(ObjectStoreError::Corrupt(
                "object payload hash does not match declared SHA-256".to_string(),
            ));
        }

        let normalized = validate_relative_key(rel_path, expected_sha256)?;
        ensure_dir_0700(&self.objects_root)?;
        let canonical_root = fs::canonicalize(&self.objects_root).map_err(|err| {
            ObjectStoreError::Io(format!(
                "cannot canonicalize objects_root {}: {err}",
                self.objects_root.display()
            ))
        })?;

        let rel_parent = normalized.parent().unwrap_or_else(|| Path::new(""));
        let file_name = normalized.file_name().ok_or_else(|| {
            ObjectStoreError::InvalidPath("object path is missing a file name".to_string())
        })?;

        // Walk parent components one at a time, creating 0700 dirs and ensuring no
        // symlink escapes `canonical_root`.
        let mut current = canonical_root.clone();
        for comp in rel_parent.components() {
            match comp {
                Component::Normal(part) => {
                    current.push(part);
                    match fs::symlink_metadata(&current) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() || !meta.is_dir() {
                                return Err(ObjectStoreError::InvalidPath(format!(
                                    "unsafe parent directory component in {rel_path}"
                                )));
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            create_single_dir_0700(&current)?;
                        }
                        Err(err) => {
                            return Err(ObjectStoreError::Io(format!(
                                "failed checking directory {}: {err}",
                                current.display()
                            )));
                        }
                    }
                }
                _ => {
                    return Err(ObjectStoreError::InvalidPath(
                        "object path contains disallowed component".to_string(),
                    ));
                }
            }
        }

        let canonical_parent = fs::canonicalize(&current).map_err(|err| {
            ObjectStoreError::Io(format!(
                "failed canonicalizing parent {}: {err}",
                current.display()
            ))
        })?;
        if canonical_parent != canonical_root && !canonical_parent.starts_with(&canonical_root) {
            return Err(ObjectStoreError::InvalidPath(
                "object parent path escapes objects_root".to_string(),
            ));
        }

        let final_path = canonical_parent.join(file_name);

        // Idempotency check: if destination already exists, verify exact bytes & hash.
        match fs::symlink_metadata(&final_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(ObjectStoreError::Corrupt(format!(
                        "existing object path is not a regular file: {rel_path}"
                    )));
                }
                let file = File::open(&final_path).map_err(|err| {
                    ObjectStoreError::Corrupt(format!(
                        "existing content-addressed object is unreadable ({rel_path}): {err}"
                    ))
                })?;
                let mut existing = Vec::new();
                file.take((max_bytes as u64).saturating_add(1))
                    .read_to_end(&mut existing)
                    .map_err(|err| {
                        ObjectStoreError::Corrupt(format!(
                            "existing content-addressed object is unreadable ({rel_path}): {err}"
                        ))
                    })?;
                if existing.len() > max_bytes
                    || existing != bytes
                    || sha256_hex(&existing) != expected_sha256
                {
                    return Err(ObjectStoreError::Corrupt(format!(
                        "existing content-addressed object is corrupt: {rel_path}"
                    )));
                }
                return Ok(true);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ObjectStoreError::Io(format!(
                    "failed inspecting destination {rel_path}: {err}"
                )));
            }
        }

        // Write to private 0600 temp file in the target parent dir -> sync_all -> rename -> fsync parent.
        let temp_name = format!(".{expected_sha256}.tmp-{}", Uuid::new_v4());
        let temp_path = canonical_parent.join(temp_name);
        let mut temp_guard = TempFileGuard::new(temp_path.clone());

        {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts.open(&temp_path).map_err(|err| {
                ObjectStoreError::Io(format!("failed creating temp file for {rel_path}: {err}"))
            })?;
            #[cfg(unix)]
            {
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            file.write_all(bytes).map_err(|err| {
                ObjectStoreError::Io(format!("failed writing temp file for {rel_path}: {err}"))
            })?;
            file.sync_all().map_err(|err| {
                ObjectStoreError::Io(format!("failed fsyncing temp file for {rel_path}: {err}"))
            })?;
        }

        fs::rename(&temp_path, &final_path).map_err(|err| {
            ObjectStoreError::Io(format!(
                "failed atomically renaming object {rel_path}: {err}"
            ))
        })?;
        temp_guard.disarm();
        fsync_directory(&canonical_parent)?;

        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn ensure_dir_0700(path: &Path) -> Result<(), ObjectStoreError> {
    if path.exists() {
        if !path.is_dir() {
            return Err(ObjectStoreError::InvalidPath(format!(
                "objects_root {} is not a directory",
                path.display()
            )));
        }
        return Ok(());
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).map_err(|err| {
        ObjectStoreError::Io(format!(
            "failed creating directory {}: {err}",
            path.display()
        ))
    })
}

fn create_single_dir_0700(path: &Path) -> Result<(), ObjectStoreError> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if path.is_dir() {
                Ok(())
            } else {
                Err(ObjectStoreError::InvalidPath(format!(
                    "path exists and is not a directory: {}",
                    path.display()
                )))
            }
        }
        Err(err) => Err(ObjectStoreError::Io(format!(
            "failed creating directory {}: {err}",
            path.display()
        ))),
    }
}

fn fsync_directory(dir: &Path) -> Result<(), ObjectStoreError> {
    #[cfg(unix)]
    {
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(libc::O_DIRECTORY);
        let file = opts.open(dir).map_err(|err| {
            ObjectStoreError::Io(format!(
                "failed opening directory {} for fsync: {err}",
                dir.display()
            ))
        })?;
        file.sync_all().map_err(|err| {
            ObjectStoreError::Io(format!(
                "failed fsyncing directory {}: {err}",
                dir.display()
            ))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn validate_relative_key(
    rel_path: &str,
    expected_sha256: &str,
) -> Result<PathBuf, ObjectStoreError> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
    {
        return Err(ObjectStoreError::InvalidPath(
            "object path must be a non-empty relative POSIX path".to_string(),
        ));
    }

    // Check raw slash-delimited segments directly because `Path::components()`
    // silently normalizes away interior `.` and duplicate `/` segments.
    for segment in rel_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ObjectStoreError::InvalidPath(
                "object path contains empty, dot, or traversal segment".to_string(),
            ));
        }
    }

    let mut normalized = PathBuf::new();
    let mut component_count = 0usize;
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    return Err(ObjectStoreError::InvalidPath(
                        "object path contains invalid component".to_string(),
                    ));
                }
                normalized.push(part);
                component_count += 1;
            }
            _ => {
                return Err(ObjectStoreError::InvalidPath(
                    "object path contains disallowed traversal or root component".to_string(),
                ));
            }
        }
    }
    if component_count == 0 {
        return Err(ObjectStoreError::InvalidPath(
            "object path has no components".to_string(),
        ));
    }

    let file_name = normalized
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !file_name.contains(expected_sha256) {
        return Err(ObjectStoreError::InvalidPath(
            "object path is not content-addressed by expected SHA-256".to_string(),
        ));
    }
    Ok(normalized)
}

fn validate_tenant_id(tenant_id: &str) -> Result<(), ObjectStoreError> {
    if tenant_id.is_empty()
        || tenant_id.len() > MAX_TENANT_OR_MACHINE_BYTES
        || tenant_id.contains('\0')
    {
        return Err(ObjectStoreError::Validation(
            "tenant_id must be a bounded non-empty string".to_string(),
        ));
    }
    Ok(())
}

fn verify_raw_payload_header_matches(
    payload: &[u8],
    expected_tenant_id: &str,
    expected_envelope_id: &str,
) -> Result<(), ObjectStoreError> {
    let prefix_size = RAW_OBJECT_MAGIC.len() + 8;
    if payload.len() < prefix_size || &payload[..RAW_OBJECT_MAGIC.len()] != RAW_OBJECT_MAGIC {
        return Err(ObjectStoreError::Validation(
            "raw object payload has invalid LHRAW2 magic".to_string(),
        ));
    }
    let version = u16::from_be_bytes([payload[8], payload[9]]);
    let reserved = u16::from_be_bytes([payload[10], payload[11]]);
    let header_len =
        u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]) as usize;
    if version != RAW_FORMAT_VERSION
        || reserved != 0
        || header_len > MAX_RAW_HEADER_BYTES
        || prefix_size + header_len > payload.len()
    {
        return Err(ObjectStoreError::Validation(
            "raw object payload has invalid version or header length".to_string(),
        ));
    }
    let header: Value = serde_json::from_slice(&payload[prefix_size..prefix_size + header_len])
        .map_err(|err| {
            ObjectStoreError::Validation(format!("raw object header JSON is invalid: {err}"))
        })?;
    let Some(obj) = header.as_object() else {
        return Err(ObjectStoreError::Validation(
            "raw object header is not a JSON object".to_string(),
        ));
    };
    if obj.get("tenant_id").and_then(Value::as_str) != Some(expected_tenant_id) {
        return Err(ObjectStoreError::Validation(
            "raw object payload tenant_id does not match seal tenant_id".to_string(),
        ));
    }
    if obj.get("envelope_id").and_then(Value::as_str) != Some(expected_envelope_id) {
        return Err(ObjectStoreError::Validation(
            "raw object payload envelope_id does not match seal envelope_id".to_string(),
        ));
    }
    Ok(())
}

fn compress_zstd_framed(payload: &[u8], level: i32) -> Result<Vec<u8>, ObjectStoreError> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), level)
        .map_err(|err| ObjectStoreError::Io(format!("zstd encoder init failed: {err}")))?;
    encoder
        .include_checksum(true)
        .map_err(|err| ObjectStoreError::Io(format!("zstd checksum setup failed: {err}")))?;
    encoder
        .set_pledged_src_size(Some(payload.len() as u64))
        .map_err(|err| {
            ObjectStoreError::Io(format!("zstd pledged src size setup failed: {err}"))
        })?;
    encoder
        .include_contentsize(true)
        .map_err(|err| ObjectStoreError::Io(format!("zstd content size setup failed: {err}")))?;
    encoder
        .write_all(payload)
        .map_err(|err| ObjectStoreError::Io(format!("zstd compress write failed: {err}")))?;
    encoder
        .finish()
        .map_err(|err| ObjectStoreError::Io(format!("zstd compress finish failed: {err}")))
}

fn decompress_zstd_bounded_with_window(
    compressed: &[u8],
    max_output_bytes: usize,
    window_log_max: u32,
) -> Result<Vec<u8>, ObjectStoreError> {
    if compressed.is_empty() {
        return Err(ObjectStoreError::InvalidEncoding(
            "storage-v2 body is not valid zstd: empty input".to_string(),
        ));
    }
    let mut decoder = zstd::stream::read::Decoder::new(compressed).map_err(|err| {
        ObjectStoreError::InvalidEncoding(format!("storage-v2 body is not valid zstd: {err}"))
    })?;
    decoder.window_log_max(window_log_max).map_err(|err| {
        ObjectStoreError::InvalidEncoding(format!("zstd decoder window limit failed: {err}"))
    })?;
    let mut out = Vec::new();
    decoder
        .take((max_output_bytes as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|err| {
            ObjectStoreError::InvalidEncoding(format!("storage-v2 body is not valid zstd: {err}"))
        })?;
    if out.len() > max_output_bytes {
        return Err(ObjectStoreError::PayloadTooLarge(format!(
            "storage-v2 envelope decodes past {max_output_bytes} bytes"
        )));
    }
    Ok(out)
}

fn validate_raw_record_coverage(
    range_kind: &str,
    range_start: u64,
    range_end: u64,
    records: &[EnvelopeRecord],
) -> Result<(), ObjectStoreError> {
    if range_start > range_end {
        return Err(ObjectStoreError::Validation(
            "raw source range must satisfy range_start <= range_end".to_string(),
        ));
    }
    if range_start == range_end && !records.is_empty() {
        return Err(ObjectStoreError::Validation(
            "empty range cannot contain records".to_string(),
        ));
    }
    if range_start < range_end && records.is_empty() {
        return Err(ObjectStoreError::Validation(
            "non-empty range must contain records".to_string(),
        ));
    }
    match range_kind {
        "byte_offset" => {
            let mut pos = range_start;
            for rec in records {
                if rec.source_position != pos || rec.data.is_empty() {
                    return Err(ObjectStoreError::Validation(
                        "byte-offset records must be non-empty and contiguous".to_string(),
                    ));
                }
                pos = pos.checked_add(rec.data.len() as u64).ok_or_else(|| {
                    ObjectStoreError::Validation(
                        "byte-offset record range overflows u64".to_string(),
                    )
                })?;
            }
            if pos != range_end {
                return Err(ObjectStoreError::Validation(
                    "byte-offset records do not cover the declared range".to_string(),
                ));
            }
        }
        "record_ordinal" => {
            if range_end - range_start != records.len() as u64 {
                return Err(ObjectStoreError::Validation(
                    "record-ordinal records must cover the declared range".to_string(),
                ));
            }
            for (offset, rec) in records.iter().enumerate() {
                let expected = range_start.checked_add(offset as u64).ok_or_else(|| {
                    ObjectStoreError::Validation("record-ordinal overflows u64".to_string())
                })?;
                if rec.source_position != expected {
                    return Err(ObjectStoreError::Validation(
                        "record-ordinal records must cover the declared range".to_string(),
                    ));
                }
            }
        }
        _ => {
            return Err(ObjectStoreError::Validation(
                "unsupported range_kind".to_string(),
            ));
        }
    }
    Ok(())
}

fn require_nonempty_str<'a>(
    value: Option<&'a Value>,
    field: &str,
    max_bytes: usize,
) -> Result<&'a str, ObjectStoreError> {
    let text = value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ObjectStoreError::Validation(format!("{field} must be a non-empty string"))
        })?;
    if text.len() > max_bytes || text.contains('\0') {
        return Err(ObjectStoreError::Validation(format!(
            "{field} exceeds {max_bytes} UTF-8 bytes or contains NUL"
        )));
    }
    Ok(text)
}

fn require_canonical_uuid(value: Option<&Value>, field: &str) -> Result<Uuid, ObjectStoreError> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| ObjectStoreError::Validation(format!("{field} must be a canonical UUID")))?;
    let parsed = Uuid::parse_str(text)
        .map_err(|_| ObjectStoreError::Validation(format!("{field} must be a canonical UUID")))?;
    if parsed.hyphenated().to_string() != text {
        return Err(ObjectStoreError::Validation(format!(
            "{field} must be a canonical UUID"
        )));
    }
    Ok(parsed)
}

fn require_strict_u64(value: Option<&Value>, field: &str) -> Result<u64, ObjectStoreError> {
    value.and_then(Value::as_u64).ok_or_else(|| {
        ObjectStoreError::Validation(format!("{field} must be an unsigned 64-bit integer"))
    })
}

fn require_strict_i64(value: Option<&Value>, field: &str) -> Result<i64, ObjectStoreError> {
    value.and_then(Value::as_i64).ok_or_else(|| {
        ObjectStoreError::Validation(format!("{field} must be a signed 64-bit integer"))
    })
}

fn require_u64_or_decimal_str(value: Option<&Value>, field: &str) -> Result<u64, ObjectStoreError> {
    match value {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse::<u64>().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        ObjectStoreError::Validation(format!("{field} must be an unsigned 64-bit integer"))
    })
}

fn validate_render_item(item: &Value) -> Result<(), ObjectStoreError> {
    let map = item.as_object().filter(|m| !m.is_empty()).ok_or_else(|| {
        ObjectStoreError::Validation("render item facts are not a known shape".to_string())
    })?;
    for (field, val) in map {
        match field.as_str() {
            "compaction" => validate_compaction(val)?,
            "command" => validate_command(val)?,
            "goal_end" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item goal_end is not a known value".into())
                })?;
                if !matches!(s, "complete" | "cancelled") {
                    return Err(ObjectStoreError::Validation(
                        "render item goal_end is not a known value".into(),
                    ));
                }
            }
            "kind" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item kind is not a known value".into())
                })?;
                if !matches!(s, "reasoning" | "turn_end" | "tool_start" | "compaction") {
                    return Err(ObjectStoreError::Validation(
                        "render item kind is not a known value".into(),
                    ));
                }
            }
            "phase" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item phase is not a known value".into())
                })?;
                if !matches!(s, "commentary" | "final") {
                    return Err(ObjectStoreError::Validation(
                        "render item phase is not a known value".into(),
                    ));
                }
            }
            "phase_source" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation(
                        "render item phase_source is not a known value".into(),
                    )
                })?;
                if !matches!(s, "native" | "derived") {
                    return Err(ObjectStoreError::Validation(
                        "render item phase_source is not a known value".into(),
                    ));
                }
            }
            "visibility" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation(
                        "render item visibility is not a known value".into(),
                    )
                })?;
                if !matches!(s, "full" | "summary" | "withheld") {
                    return Err(ObjectStoreError::Validation(
                        "render item visibility is not a known value".into(),
                    ));
                }
            }
            "end_reason" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation(
                        "render item end_reason is not a known value".into(),
                    )
                })?;
                if !matches!(
                    s,
                    "completed"
                        | "interrupted"
                        | "aborted"
                        | "error"
                        | "length"
                        | "hook_continued"
                        | "unknown"
                ) {
                    return Err(ObjectStoreError::Validation(
                        "render item end_reason is not a known value".into(),
                    ));
                }
            }
            "outcome" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item outcome is not a known value".into())
                })?;
                if !matches!(s, "failed" | "background") {
                    return Err(ObjectStoreError::Validation(
                        "render item outcome is not a known value".into(),
                    ));
                }
            }
            "intent" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item intent is not a known value".into())
                })?;
                if s.trim().is_empty() || s.len() > MAX_INTENT_BYTES {
                    return Err(ObjectStoreError::Validation(
                        "render item intent is blank or exceeds its bound".into(),
                    ));
                }
            }
            "input_id" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation("render item input_id is not a known value".into())
                })?;
                if !is_valid_input_id(s) {
                    return Err(ObjectStoreError::Validation(
                        "render item input_id is not a client request id".into(),
                    ));
                }
            }
            "provider_time" => {
                let s = val.as_str().ok_or_else(|| {
                    ObjectStoreError::Validation(
                        "render item provider_time is not a known value".into(),
                    )
                })?;
                if s.len() > 40 || !s.ends_with('Z') || DateTime::parse_from_rfc3339(s).is_err() {
                    return Err(ObjectStoreError::Validation(
                        "render item provider_time is not an RFC 3339 UTC time".into(),
                    ));
                }
            }
            _ => {
                return Err(ObjectStoreError::Validation(
                    "render item facts are not a known shape".to_string(),
                ));
            }
        }
    }
    if map.contains_key("phase") != map.contains_key("phase_source") {
        return Err(ObjectStoreError::Validation(
            "render item phase needs its source".to_string(),
        ));
    }
    Ok(())
}

fn validate_command(value: &Value) -> Result<(), ObjectStoreError> {
    let map = value.as_object().ok_or_else(|| {
        ObjectStoreError::Validation("render item command is not a known shape".to_string())
    })?;
    for key in map.keys() {
        if !matches!(key.as_str(), "name" | "description" | "recognized") {
            return Err(ObjectStoreError::Validation(
                "render item command is not a known shape".to_string(),
            ));
        }
    }
    let name = map.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty()
        || name.len() > MAX_COMMAND_NAME_BYTES
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
    {
        return Err(ObjectStoreError::Validation(
            "render item command name is not a command name".to_string(),
        ));
    }
    if let Some(description) = map.get("description") {
        if !description.is_null() {
            let s = description.as_str().ok_or_else(|| {
                ObjectStoreError::Validation(
                    "render item command description is blank or exceeds its bound".to_string(),
                )
            })?;
            if s.trim().is_empty() || s.chars().count() > MAX_COMMAND_DESCRIPTION_CHARS {
                return Err(ObjectStoreError::Validation(
                    "render item command description is blank or exceeds its bound".to_string(),
                ));
            }
        }
    }
    if let Some(recognized) = map.get("recognized") {
        if !recognized.is_null() && !recognized.is_boolean() {
            return Err(ObjectStoreError::Validation(
                "render item command recognized must be a boolean".to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_compaction(value: &Value) -> Result<(), ObjectStoreError> {
    let map = value.as_object().ok_or_else(|| {
        ObjectStoreError::Validation("render item compaction is not a known shape".to_string())
    })?;
    for key in map.keys() {
        let known = matches!(
            key.as_str(),
            "key" | "part" | "kind" | "trigger" | "summary" | "derived" | "covers"
        ) || COMPACTION_COUNTS.contains(&key.as_str());
        if !known {
            return Err(ObjectStoreError::Validation(
                "render item compaction is not a known shape".to_string(),
            ));
        }
    }
    let key = map.get("key").and_then(Value::as_str).unwrap_or("");
    if key.trim().is_empty() || key.len() > MAX_COMPACTION_ID_BYTES {
        return Err(ObjectStoreError::Validation(
            "render item compaction needs a key".to_string(),
        ));
    }
    let part = map.get("part").and_then(Value::as_str).unwrap_or("");
    let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
    if !COMPACTION_PARTS.contains(&part) || !COMPACTION_KINDS.contains(&kind) {
        return Err(ObjectStoreError::Validation(
            "render item compaction part or kind is not a known value".to_string(),
        ));
    }
    if let Some(summary) = map.get("summary") {
        if !summary
            .as_str()
            .is_some_and(|s| COMPACTION_SUMMARIES.contains(&s))
        {
            return Err(ObjectStoreError::Validation(
                "render item compaction summary is not a known value".to_string(),
            ));
        }
    }
    if let Some(trigger) = map.get("trigger") {
        if !trigger
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 32)
        {
            return Err(ObjectStoreError::Validation(
                "render item compaction trigger is not a short string".to_string(),
            ));
        }
    }
    for &count_field in COMPACTION_COUNTS {
        if let Some(val) = map.get(count_field) {
            if val.as_u64().is_none() {
                return Err(ObjectStoreError::Validation(format!(
                    "render item compaction {count_field} is not a count"
                )));
            }
        }
    }
    if let Some(derived) = map.get("derived") {
        let arr = derived.as_array().ok_or_else(|| {
            ObjectStoreError::Validation(
                "render item compaction derived names an unknown count".to_string(),
            )
        })?;
        if !arr
            .iter()
            .all(|v| v.as_str().is_some_and(|s| COMPACTION_COUNTS.contains(&s)))
        {
            return Err(ObjectStoreError::Validation(
                "render item compaction derived names an unknown count".to_string(),
            ));
        }
    }
    if let Some(covers) = map.get("covers") {
        let arr = covers.as_array().ok_or_else(|| {
            ObjectStoreError::Validation(
                "render item compaction covers is not a bounded id list".to_string(),
            )
        })?;
        if arr.len() > MAX_COMPACTION_COVERS
            || !arr.iter().all(|v| {
                v.as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.len() <= MAX_COMPACTION_ID_BYTES)
            })
        {
            return Err(ObjectStoreError::Validation(
                "render item compaction covers is not a bounded id list".to_string(),
            ));
        }
    }
    Ok(())
}

fn is_valid_input_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Serialize `value` as compact UTF-8 JSON with recursively sorted object keys,
/// matching Python `json.dumps(..., ensure_ascii=False, separators=(",", ":"), sort_keys=True)`.
fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>, ObjectStoreError> {
    let mut out = Vec::new();
    write_canonical_json(value, &mut out)
        .map_err(|err| ObjectStoreError::Validation(format!("JSON serialization failed: {err}")))?;
    Ok(out)
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) -> Result<(), serde_json::Error> {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push(b'{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k)?;
                out.push(b':');
                write_canonical_json(v, out)?;
            }
            out.push(b'}');
            Ok(())
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out)?;
            }
            out.push(b']');
            Ok(())
        }
        scalar => serde_json::to_writer(&mut *out, scalar),
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript_render::{read_raw_object, read_render_object};
    use serde_json::json;

    fn temp_objects_root(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("longhouse-object-store-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn decode_hex(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0);
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn sample_envelope_json(
        tenant_id: &str,
        machine_id: &str,
        provider: &str,
        opaque_source_id: &str,
        source_epoch: &str,
        range_kind: &str,
        range_start: u64,
        range_end: u64,
        records_wire: Value,
        expected_envelope_id: &str,
    ) -> Value {
        json!({
            "protocol_version": 2,
            "tenant_id": tenant_id,
            "machine_id": machine_id,
            "session_id": "729be19a-17e3-47e7-a483-7ac48196f063",
            "provider": provider,
            "opaque_source_id": opaque_source_id,
            "source_epoch": source_epoch,
            "predecessor_source_epoch": null,
            "epoch_opened_at": "2026-12-14T17:00:00Z",
            "range_kind": range_kind,
            "range_start": range_start,
            "range_end": range_end,
            "render": null,
            "media": [],
            "session": {
                "environment": "local",
                "project": "longhouse",
                "cwd": "/tmp/longhouse",
                "git_repo": null,
                "git_branch": null,
                "started_at": "2026-12-14T17:00:00Z",
                "last_activity_at": "2026-12-14T17:00:01Z",
                "ended_at": null,
                "origin_kind": null,
                "hidden_from_default_timeline": false,
                "launch_actor": null,
                "launch_surface": null
            },
            "records": records_wire,
            "expected_envelope_id": expected_envelope_id
        })
    }

    #[test]
    fn envelope_identity_matches_shared_contract_vectors() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../schemas/storage-v2-contract-vectors.json"
        ))
        .unwrap();
        let vectors = fixture["envelope_identity"]["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 3);

        for vec_item in vectors {
            let name = vec_item["name"].as_str().unwrap();
            let tenant_id = vec_item["tenant_id"].as_str().unwrap();
            let machine_id = vec_item["machine_id"].as_str().unwrap();
            let provider = vec_item["provider"].as_str().unwrap();
            let opaque_source_id = vec_item["opaque_source_id"].as_str().unwrap();
            let source_epoch = Uuid::parse_str(vec_item["source_epoch"].as_str().unwrap()).unwrap();
            let range_kind = vec_item["range_kind"].as_str().unwrap();
            let range_start = vec_item["range_start"].as_u64().unwrap();
            let range_end = vec_item["range_end"].as_u64().unwrap();

            let mut records = Vec::new();
            let mut pos = range_start;
            for (idx, hex_val) in vec_item["record_bytes_hex"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
            {
                let data = decode_hex(hex_val.as_str().unwrap());
                let rec_pos = if range_kind == "byte_offset" {
                    let cur = pos;
                    pos += data.len() as u64;
                    cur
                } else {
                    range_start + idx as u64
                };
                records.push(EnvelopeRecord {
                    ordinal: idx as u64,
                    source_position: rec_pos,
                    data,
                });
            }

            let record_hashes: Vec<[u8; 32]> = records
                .iter()
                .map(|r| Sha256::digest(&r.data).into())
                .collect();
            let preimage = encode_envelope_preimage(
                tenant_id,
                machine_id,
                provider,
                opaque_source_id,
                source_epoch,
                range_kind,
                range_start,
                range_end,
                &record_hashes,
            )
            .unwrap();
            assert_eq!(
                preimage,
                decode_hex(vec_item["preimage_hex"].as_str().unwrap()),
                "preimage mismatch for {name}"
            );

            let computed = compute_envelope_id(
                tenant_id,
                machine_id,
                provider,
                opaque_source_id,
                source_epoch,
                range_kind,
                range_start,
                range_end,
                &records,
            )
            .unwrap();
            assert_eq!(
                computed,
                vec_item["envelope_id"].as_str().unwrap(),
                "envelope_id mismatch for {name}"
            );
        }
    }

    #[test]
    fn decode_envelope_wire_handles_identity_zstd_utf8_and_base64_records() {
        // Vector 1 from shared contract: "hello\n" at byte offset [0, 6)
        let envelope_utf8 = sample_envelope_json(
            "42",
            "cinder",
            "codex",
            "/Users/david/.codex/sessions/a.jsonl",
            "018f0c3a-7b2d-7f10-8a11-123456789abc",
            "byte_offset",
            0,
            6,
            json!([{"source_position": 0, "data": "hello\n"}]),
            "801d193966fb353837857774d7d7040491b0efa694a43e123fcd5c1a5f709a5c",
        );
        let wire_bytes = serde_json::to_vec(&envelope_utf8).unwrap();

        // Identity decoding
        let decoded_id = decode_envelope_wire(&wire_bytes, None).unwrap();
        assert_eq!(decoded_id.records.len(), 1);
        assert_eq!(decoded_id.records[0].ordinal, 0);
        assert_eq!(decoded_id.records[0].source_position, 0);
        assert_eq!(decoded_id.records[0].data, b"hello\n");
        assert_eq!(decoded_id.raw_payload_bytes, wire_bytes);
        assert_eq!(decoded_id.header["tenant_id"], "42");
        assert!(decoded_id.header.get("records").is_none());

        // Zstd single-frame decoding (same exact envelope as Machine Agent ships)
        let compressed = compress_zstd_framed(&wire_bytes, 3).unwrap();
        let decoded_zstd = decode_envelope_wire(&compressed, Some("zstd")).unwrap();
        assert_eq!(decoded_zstd.records, decoded_id.records);
        assert_eq!(decoded_zstd.raw_payload_bytes, wire_bytes);

        // Multi-frame concatenated zstd stream (read_across_frames parity)
        let split = wire_bytes.len() / 2;
        let mut multi_frame = compress_zstd_framed(&wire_bytes[..split], 1).unwrap();
        multi_frame.extend_from_slice(&compress_zstd_framed(&wire_bytes[split..], 1).unwrap());
        let decoded_multi = decode_envelope_wire(&multi_frame, Some("ZSTD")).unwrap();
        assert_eq!(decoded_multi.records, decoded_id.records);

        // Base64 record encoding (for non-UTF-8 or legacy engine compatibility)
        let non_utf8 = vec![0x7b, 0xff, 0xfe, 0x7d, b'\n'];
        let epoch = Uuid::parse_str("018f0c3a-7b2d-7f10-8a11-123456789abc").unwrap();
        let expected_b64_id = compute_envelope_id(
            "42",
            "cinder",
            "codex",
            "/tmp/raw.bin",
            epoch,
            "byte_offset",
            0,
            non_utf8.len() as u64,
            &[EnvelopeRecord {
                ordinal: 0,
                source_position: 0,
                data: non_utf8.clone(),
            }],
        )
        .unwrap();
        let envelope_b64 = sample_envelope_json(
            "42",
            "cinder",
            "codex",
            "/tmp/raw.bin",
            "018f0c3a-7b2d-7f10-8a11-123456789abc",
            "byte_offset",
            0,
            non_utf8.len() as u64,
            json!([{"source_position": 0, "data_b64": BASE64_STANDARD.encode(&non_utf8)}]),
            &expected_b64_id,
        );
        let decoded_b64 = decode_envelope_wire(
            &serde_json::to_vec(&envelope_b64).unwrap(),
            Some("identity"),
        )
        .unwrap();
        assert_eq!(decoded_b64.records[0].data, non_utf8);
    }

    #[test]
    fn decode_envelope_wire_rejects_bad_encoding_tampered_id_and_invalid_records() {
        let envelope = sample_envelope_json(
            "42",
            "cinder",
            "codex",
            "/Users/david/.codex/sessions/a.jsonl",
            "018f0c3a-7b2d-7f10-8a11-123456789abc",
            "byte_offset",
            0,
            6,
            json!([{"source_position": 0, "data": "hello\n"}]),
            "801d193966fb353837857774d7d7040491b0efa694a43e123fcd5c1a5f709a5c",
        );
        let wire = serde_json::to_vec(&envelope).unwrap();

        // Unsupported Content-Encoding
        assert!(matches!(
            decode_envelope_wire(&wire, Some("gzip")),
            Err(ObjectStoreError::UnsupportedEncoding(_))
        ));

        // Corrupt zstd bytes
        assert!(matches!(
            decode_envelope_wire(b"not-valid-zstd", Some("zstd")),
            Err(ObjectStoreError::InvalidEncoding(_))
        ));

        // Zip-bomb / decompressed size bound rejection
        let large = vec![b'a'; 1024];
        let compressed_large = compress_zstd_framed(&large, 3).unwrap();
        assert!(matches!(
            decompress_zstd_bounded_with_window(&compressed_large, 512, ZSTD_MAX_WINDOW_LOG),
            Err(ObjectStoreError::PayloadTooLarge(_))
        ));

        // Tampered expected_envelope_id
        let mut tampered = envelope.clone();
        tampered["expected_envelope_id"] = json!("0".repeat(64));
        assert!(matches!(
            decode_envelope_wire(&serde_json::to_vec(&tampered).unwrap(), None),
            Err(ObjectStoreError::Validation(_))
        ));

        // Record carrying both data and data_b64
        let mut dual = envelope.clone();
        dual["records"] =
            json!([{"source_position": 0, "data": "hello\n", "data_b64": "aGVsbG8K"}]);
        assert!(matches!(
            decode_envelope_wire(&serde_json::to_vec(&dual).unwrap(), None),
            Err(ObjectStoreError::Validation(_))
        ));
    }

    #[test]
    fn raw_object_seal_roundtrips_through_transcript_render_read_raw_object() {
        let root = temp_objects_root("raw-roundtrip");
        let _cleanup = DirCleanup(root.clone());
        let store = ImmutableObjectStore::new(root.clone());

        let envelope = sample_envelope_json(
            "42",
            "cinder",
            "codex",
            "/Users/david/.codex/sessions/a.jsonl",
            "018f0c3a-7b2d-7f10-8a11-123456789abc",
            "byte_offset",
            0,
            6,
            json!([{"source_position": 0, "data": "hello\n"}]),
            "801d193966fb353837857774d7d7040491b0efa694a43e123fcd5c1a5f709a5c",
        );
        let decoded = decode_envelope_wire(&serde_json::to_vec(&envelope).unwrap(), None).unwrap();
        let raw_payload = encode_raw_object_payload(&decoded.header, &decoded.records).unwrap();

        // Verify exact LHRAW2 binary framing & byte-for-byte parity with Python raw_objects.py
        assert_eq!(&raw_payload[..8], b"LHRAW2\x00\x00");
        assert_eq!(u16::from_be_bytes([raw_payload[8], raw_payload[9]]), 2);
        assert_eq!(u16::from_be_bytes([raw_payload[10], raw_payload[11]]), 0);
        assert_eq!(raw_payload.len(), 462);
        assert_eq!(
            sha256_hex(&raw_payload),
            "4165da0cb1a3b9054db7b687fa7f24937c24527084c0d48a7a94ae7967304e3f"
        );

        let env_id = decoded.header["expected_envelope_id"].as_str().unwrap();
        let sealed = store.seal_raw_object("42", env_id, &raw_payload).unwrap();
        assert_eq!(
            sealed.object_path,
            format!(
                "raw/v2/{}/{}.zst",
                &sealed.object_hash[..2],
                sealed.object_hash
            )
        );
        assert_eq!(sealed.payload_hash, sha256_hex(&raw_payload));
        assert_eq!(sealed.uncompressed_bytes, raw_payload.len() as u64);
        assert!(sealed.compressed_bytes > 0);

        // Idempotent second seal returns identical descriptor
        let sealed_again = store.seal_raw_object("42", env_id, &raw_payload).unwrap();
        assert_eq!(sealed_again, sealed);

        // Roundtrip directly through transcript_render::read_raw_object!
        let read_back = read_raw_object(
            store.root(),
            &sealed.object_path,
            &sealed.object_hash,
            Some("42"),
        )
        .unwrap();
        assert_eq!(read_back.envelope_id, env_id);
        assert_eq!(read_back.object_hash, sealed.object_hash);
        assert_eq!(read_back.payload_hash, sealed.payload_hash);
        assert_eq!(read_back.spec.tenant_id, "42");
        assert_eq!(read_back.spec.machine_id, "cinder");
        assert_eq!(read_back.spec.provider, "codex");
        assert_eq!(read_back.spec.range_start, 0);
        assert_eq!(read_back.spec.range_end, 6);
        assert_eq!(read_back.spec.records.len(), 1);
        assert_eq!(read_back.spec.records[0].source_position, 0);
        assert_eq!(read_back.spec.records[0].data, b"hello\n");

        // Cross-tenant read must fail closed
        assert!(read_raw_object(
            store.root(),
            &sealed.object_path,
            &sealed.object_hash,
            Some("other-tenant"),
        )
        .is_err());

        // Cross-tenant seal with mismatched payload tenant_id must fail
        assert!(matches!(
            store.seal_raw_object("other-tenant", env_id, &raw_payload),
            Err(ObjectStoreError::Validation(_))
        ));

        // File permissions on Unix are private 0600
        #[cfg(unix)]
        {
            let mode = fs::metadata(store.root().join(&sealed.object_path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn render_object_seal_roundtrips_through_transcript_render_read_render_object() {
        let root = temp_objects_root("render-roundtrip");
        let _cleanup = DirCleanup(root.clone());
        let store = ImmutableObjectStore::new(root);

        let source_env_id = "801d193966fb353837857774d7d7040491b0efa694a43e123fcd5c1a5f709a5c";
        let render_spec = json!({
            "session_id": "729be19a-17e3-47e7-a483-7ac48196f063",
            "render_generation": "019f51d0-861d-77b2-860d-1478077f723b",
            "parser_revision": "claude-v5",
            "ordering_revision": "order-v2",
            "machine_id": "cinder",
            "provider": "claude",
            "opaque_source_id": "/Users/david/.claude/projects/p/s.jsonl",
            "source_epoch": "018f0c3a-7b2d-7f10-8a11-123456789abc",
            "source_envelope_id": source_env_id,
            "records": [
                {
                    "event_id": "evt-1",
                    "order_time_us": 1783824000123456i64,
                    "source_position": 0u64,
                    "event_subordinal": 0u32,
                    "role": "user",
                    "content_text": "hello world",
                    "tool_name": null,
                    "raw_record_ordinal": 0u32,
                    "interaction_kind": "durable_user_message"
                },
                {
                    "event_id": "evt-2",
                    "order_time_us": 1783824001123456i64,
                    "source_position": 42u64,
                    "event_subordinal": 0u32,
                    "role": "assistant",
                    "content_text": "done",
                    "tool_name": "Bash",
                    "tool_input_json": {"z": 1, "a": null},
                    "raw_record_ordinal": 1u32,
                    "item": {"phase": "final", "phase_source": "native"}
                }
            ]
        });

        let payload = encode_render_object_payload(&render_spec).unwrap();
        let payload_text = std::str::from_utf8(&payload).unwrap();
        // Top-level null record fields are omitted; nested null in tool_input_json is preserved with sorted keys.
        assert!(!payload_text.contains("\"tool_name\":null"));
        assert!(payload_text.contains("\"tool_input_json\":{\"a\":null,\"z\":1}"));
        // Exact byte-for-byte parity with Python render_objects.py::encode_render_object
        assert_eq!(payload.len(), 915);
        assert_eq!(
            sha256_hex(&payload),
            "55386cc48cfa169fc0aa18bcc6f64c7d578c0ec3b1e8c3a7bfaf3fa46a8305c1"
        );

        let sealed = store
            .seal_render_object("tenant-a", source_env_id, &payload)
            .unwrap();
        assert_eq!(
            sealed.object_path,
            format!(
                "render/v2/{}/{}.zst",
                &sealed.object_hash[..2],
                sealed.object_hash
            )
        );
        assert_eq!(sealed.payload_hash, sha256_hex(&payload));

        // Idempotent second seal
        assert_eq!(
            store
                .seal_render_object("tenant-a", source_env_id, &payload)
                .unwrap(),
            sealed
        );

        // Roundtrip directly through transcript_render::read_render_object!
        let decoded =
            read_render_object(store.root(), &sealed.object_path, &sealed.object_hash).unwrap();
        assert_eq!(decoded.object_hash, sealed.object_hash);
        assert_eq!(decoded.payload_hash, sealed.payload_hash);
        assert_eq!(decoded.spec.format_version, 3);
        assert_eq!(decoded.spec.source_envelope_id, source_env_id);
        assert_eq!(decoded.spec.records.len(), 2);
        assert_eq!(decoded.spec.records[0].event_id, "evt-1");
        assert_eq!(
            decoded.spec.records[0].content_text.as_deref(),
            Some("hello world")
        );
        assert_eq!(decoded.spec.records[1].tool_name.as_deref(), Some("Bash"));

        // Non-strictly-ordered render records must be rejected
        let mut bad_order = render_spec.clone();
        bad_order["records"][1]["order_time_us"] = json!(1783824000123456i64);
        bad_order["records"][1]["source_position"] = json!(0u64);
        assert!(matches!(
            encode_render_object_payload(&bad_order),
            Err(ObjectStoreError::Validation(_))
        ));
    }

    #[test]
    fn packed_history_reads_through_all_object_paths_and_loose_corruption_is_not_masked() {
        let root = temp_objects_root("pack");
        let _cleanup = DirCleanup(root.clone());
        let store = ImmutableObjectStore::new(root.clone());
        let media = b"fixture";
        let hash = sha256_hex(media);
        let packed = root.join("pack-v1");
        fs::create_dir_all(&packed).unwrap();
        let mut record = (media.len() as u32).to_le_bytes().to_vec();
        record.extend_from_slice(media);
        let frame = zstd::bulk::compress(&record, 3).unwrap();
        for name in ["source.db", "render.db"] {
            let db = rusqlite::Connection::open(packed.join(name)).unwrap();
            db.execute_batch("CREATE TABLE blocks(id INTEGER PRIMARY KEY, data BLOB);
                CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER);").unwrap();
            db.execute("INSERT INTO blocks VALUES(1,?)", [&frame])
                .unwrap();
            for kind in ["media", "raw", "render"] {
                db.execute(
                    "INSERT INTO files VALUES(?,?,7,0,4294967296)",
                    (kind, Sha256::digest(media).to_vec()),
                )
                .unwrap();
            }
        }
        assert_eq!(store.head_media_blob(&hash).unwrap(), Some(7));
        assert_eq!(store.read_media_blob(&hash, 7).unwrap(), media);
        assert!(store.read_media_blob(&hash, 6).is_err());
        for key in [
            raw_object_relative_path(&hash).unwrap(),
            render_object_relative_path(&hash).unwrap(),
        ] {
            let read = || crate::transcript_render::read_verified_compressed(&root, &key, &hash, 7);
            assert_eq!(read().unwrap(), media);
            fs::create_dir_all(root.join(&key).parent().unwrap()).unwrap();
            fs::write(root.join(&key), b"corrupt").unwrap();
            assert!(read().is_err());
        }
        let written = store.put_media_blob(&hash, media).unwrap();
        fs::write(root.join(written.object_path), b"corrupt").unwrap();
        assert!(store.read_media_blob(&hash, 7).is_err());
    }

    #[test]
    fn media_blob_put_head_get_idempotency_and_corruption_checks() {
        let root = temp_objects_root("media");
        let _cleanup = DirCleanup(root.clone());
        let store = ImmutableObjectStore::new(root);

        let png_bytes = b"\x89PNG\r\n\x1a\nfake-image-payload".to_vec();
        let digest = sha256_hex(&png_bytes);

        // HEAD before PUT returns None
        assert_eq!(store.head_media_blob(&digest).unwrap(), None);

        // SHA-256 mismatch is rejected without writing
        let wrong_hash = "0".repeat(64);
        assert!(matches!(
            store.put_media_blob(&wrong_hash, &png_bytes),
            Err(ObjectStoreError::Validation(_))
        ));
        assert_eq!(store.head_media_blob(&wrong_hash).unwrap(), None);

        // Empty media is rejected
        assert!(matches!(
            store.put_media_blob(&sha256_hex(b""), b""),
            Err(ObjectStoreError::Validation(_))
        ));

        // Valid PUT succeeds with exact canonical path
        let sealed = store.put_media_blob(&digest, &png_bytes).unwrap();
        assert_eq!(
            sealed.object_path,
            format!(
                "media/v2/sha256/{}/{}/{digest}.bin",
                &digest[..2],
                &digest[2..4]
            )
        );
        assert_eq!(sealed.object_hash, digest);
        assert_eq!(sealed.payload_hash, digest);
        assert_eq!(sealed.compressed_bytes, png_bytes.len() as u64);
        assert_eq!(sealed.uncompressed_bytes, png_bytes.len() as u64);

        // HEAD returns exact size
        assert_eq!(
            store.head_media_blob(&digest).unwrap(),
            Some(png_bytes.len() as u64)
        );

        // GET verifies hash & returns exact bytes
        assert_eq!(
            store.read_media_blob(&digest, MAX_MEDIA_BYTES).unwrap(),
            png_bytes
        );

        // GET respects tight max_bytes bound
        assert!(matches!(
            store.read_media_blob(&digest, 4),
            Err(ObjectStoreError::PayloadTooLarge(_))
        ));

        // Idempotent duplicate PUT succeeds cleanly
        let duplicate = store.put_media_blob(&digest, &png_bytes).unwrap();
        assert_eq!(duplicate, sealed);

        // Tampered on-disk file is caught by both read and duplicate PUT
        let on_disk = store.root().join(&sealed.object_path);
        fs::write(&on_disk, b"tampered-bytes").unwrap();
        assert!(matches!(
            store.read_media_blob(&digest, MAX_MEDIA_BYTES),
            Err(ObjectStoreError::Corrupt(_))
        ));
        assert!(matches!(
            store.put_media_blob(&digest, &png_bytes),
            Err(ObjectStoreError::Corrupt(_))
        ));
    }

    #[test]
    fn path_traversal_uppercase_hashes_and_symlink_escapes_are_rejected() {
        let root = temp_objects_root("security");
        let outside = temp_objects_root("outside");
        let _cleanup1 = DirCleanup(root.clone());
        let _cleanup2 = DirCleanup(outside.clone());
        let store = ImmutableObjectStore::new(root.clone());

        let data = b"secret-outside";
        let hash = sha256_hex(data);
        let upper = hash.to_ascii_uppercase();

        // Uppercase / malformed SHA-256 rejected everywhere
        assert!(matches!(
            store.head_media_blob(&upper),
            Err(ObjectStoreError::Validation(_))
        ));
        assert!(matches!(
            store.read_media_blob("not-a-hash", 1024),
            Err(ObjectStoreError::Validation(_))
        ));
        assert!(matches!(
            store.read_verified_bytes(&format!("raw/v2/{}/{upper}.zst", &upper[..2]), &upper, 1024),
            Err(ObjectStoreError::Validation(_))
        ));

        // Path traversal variants rejected
        for bad_path in [
            "",
            "/etc/passwd",
            &format!("../{hash}.bin"),
            &format!("raw/v2/../../{hash}.zst"),
            &format!("raw/v2/./{hash}.zst"),
            &format!("raw//v2/{hash}.zst"),
            &format!("raw/v2/{hash}.zst/"),
            &format!("raw\\v2\\{hash}.zst"),
            &format!("raw/v2/\0{hash}.zst"),
            "raw/v2/aa/unrelated-name.zst",
        ] {
            assert!(
                matches!(
                    store.read_verified_bytes(bad_path, &hash, 1024),
                    Err(ObjectStoreError::InvalidPath(_))
                ),
                "expected InvalidPath for {bad_path:?}"
            );
        }

        // Symlink escaping objects_root is rejected on read
        #[cfg(unix)]
        {
            let outside_file = outside.join(format!("{hash}.bin"));
            fs::write(&outside_file, data).unwrap();
            let link_dir = root
                .join("media/v2/sha256")
                .join(&hash[..2])
                .join(&hash[2..4]);
            fs::create_dir_all(&link_dir).unwrap();
            let link_path = link_dir.join(format!("{hash}.bin"));
            std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();

            assert!(matches!(
                store.read_media_blob(&hash, 1024),
                Err(ObjectStoreError::InvalidPath(_))
            ));
            assert!(matches!(
                store.head_media_blob(&hash),
                Err(ObjectStoreError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn record_ordinal_and_empty_range_envelopes_roundtrip_and_tenants_stay_isolated() {
        let root_a = temp_objects_root("tenant-a");
        let root_b = temp_objects_root("tenant-b");
        let _cleanup_a = DirCleanup(root_a.clone());
        let _cleanup_b = DirCleanup(root_b.clone());
        let store_a = ImmutableObjectStore::new(root_a);
        let store_b = ImmutableObjectStore::new(root_b);

        // Contract vector 3: record_ordinal [5, 7)
        let ordinal_env = sample_envelope_json(
            "tenant-a",
            "mac-01",
            "claude",
            "history.jsonl",
            "550e8400-e29b-41d4-a716-446655440000",
            "record_ordinal",
            5,
            7,
            json!([
                {"source_position": 5, "data": "{\"a\":1}\n"},
                {"source_position": 6, "data": "{\"b\":2}\n"}
            ]),
            "1e87f841296cae4482b3749c41285c4656331c7012f68e420eef18865a85ed81",
        );
        let decoded =
            decode_envelope_wire(&serde_json::to_vec(&ordinal_env).unwrap(), None).unwrap();
        assert_eq!(decoded.records.len(), 2);
        assert_eq!(decoded.records[0].ordinal, 0);
        assert_eq!(decoded.records[0].source_position, 5);
        assert_eq!(decoded.records[1].ordinal, 1);
        assert_eq!(decoded.records[1].source_position, 6);

        let payload = encode_raw_object_payload(&decoded.header, &decoded.records).unwrap();
        let sealed = store_a
            .seal_raw_object(
                "tenant-a",
                "1e87f841296cae4482b3749c41285c4656331c7012f68e420eef18865a85ed81",
                &payload,
            )
            .unwrap();
        let read_a = read_raw_object(
            store_a.root(),
            &sealed.object_path,
            &sealed.object_hash,
            Some("tenant-a"),
        )
        .unwrap();
        assert_eq!(read_a.spec.range_kind, "record_ordinal");
        assert_eq!(read_a.spec.range_start, 5);
        assert_eq!(read_a.spec.range_end, 7);
        assert_eq!(read_a.spec.records.len(), 2);
        assert_eq!(read_a.spec.records[1].data, b"{\"b\":2}\n");

        // Tenant B's store cannot see Tenant A's object
        assert!(matches!(
            store_b.read_verified_bytes(
                &sealed.object_path,
                &sealed.object_hash,
                MAX_RAW_COMPRESSED_BYTES
            ),
            Err(ObjectStoreError::NotFound(_))
        ));

        // Contract vector 2: empty byte range [0, 0)
        let empty_env = sample_envelope_json(
            "tenant-a",
            "mac-01",
            "claude",
            "history.jsonl",
            "550e8400-e29b-41d4-a716-446655440000",
            "byte_offset",
            0,
            0,
            json!([]),
            "a0c42fe0fe6fac9777eddaca0ccc606c8f1200c9b0adfa9bf4bf5c93e1e5b5a4",
        );
        let decoded_empty =
            decode_envelope_wire(&serde_json::to_vec(&empty_env).unwrap(), None).unwrap();
        assert!(decoded_empty.records.is_empty());
        let empty_payload =
            encode_raw_object_payload(&decoded_empty.header, &decoded_empty.records).unwrap();
        let sealed_empty = store_a
            .seal_raw_object(
                "tenant-a",
                "a0c42fe0fe6fac9777eddaca0ccc606c8f1200c9b0adfa9bf4bf5c93e1e5b5a4",
                &empty_payload,
            )
            .unwrap();
        let read_empty = read_raw_object(
            store_a.root(),
            &sealed_empty.object_path,
            &sealed_empty.object_hash,
            Some("tenant-a"),
        )
        .unwrap();
        assert!(read_empty.spec.records.is_empty());

        // Verified delete removes object cleanly and is idempotent on repeat
        assert!(store_a
            .delete_verified_object(
                &sealed_empty.object_path,
                &sealed_empty.object_hash,
                MAX_RAW_COMPRESSED_BYTES
            )
            .unwrap());
        assert!(!store_a
            .delete_verified_object(
                &sealed_empty.object_path,
                &sealed_empty.object_hash,
                MAX_RAW_COMPRESSED_BYTES
            )
            .unwrap());
    }

    #[test]
    fn validate_render_item_accepts_and_checks_command_and_goal_end() {
        let max_desc = "a".repeat(MAX_COMMAND_DESCRIPTION_CHARS);
        validate_render_item(&json!({
            "command": {
                "name": "goal",
                "description": max_desc,
            }
        }))
        .unwrap();
        validate_render_item(&json!({
            "command": {
                "name": "gaol",
                "recognized": false,
            }
        }))
        .unwrap();
        validate_render_item(&json!({"goal_end": "complete"})).unwrap();
        validate_render_item(&json!({"goal_end": "cancelled"})).unwrap();

        assert!(validate_render_item(&json!({
            "command": {"name": "goal", "extra": 1}
        }))
        .is_err());
        assert!(validate_render_item(&json!({
            "command": {"name": "/goal"}
        }))
        .is_err());
        assert!(validate_render_item(&json!({
            "command": {"name": "goal", "description": "   "}
        }))
        .is_err());
        assert!(validate_render_item(&json!({
            "command": {"name": "goal", "description": "a".repeat(MAX_COMMAND_DESCRIPTION_CHARS + 1)}
        }))
        .is_err());
        assert!(validate_render_item(&json!({
            "command": {"name": "goal", "recognized": "no"}
        }))
        .is_err());
        assert!(validate_render_item(&json!({"goal_end": "paused"})).is_err());
    }
}
