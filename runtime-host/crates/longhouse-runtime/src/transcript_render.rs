//! Immutable storage-v2 object decoding, transcript projection, tool presentation,
//! content cleaning, lite-mode slicing, and export formatting for `longhouse-runtime`.
//!
//! Mirrors:
//! - `server/zerg/storage_v2/render_objects.py` & `raw_objects.py`
//! - `server/zerg/provider_contract/storage_envelope_contract.py`
//! - `server/zerg/services/tool_presentation.py` & `shell_command_summary.py`
//! - `server/zerg/services/transcript_content.py`
//! - `server/zerg/services/transcript_lite.py`
//! - `server/zerg/services/storage_v2_workspace.py`
//! - `server/zerg/services/session_provider_facts.py`

#![allow(dead_code)]

use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use uuid::Uuid;

use longhouse_catalog_core::turn_index::{
    format_timestamp_us, infers_branches_from_parent_links, primary_source, served_row_id,
    superseded_user_event_ids, OrderKey,
};

// ---------------------------------------------------------------------------
// Constants & error types
// ---------------------------------------------------------------------------

pub const RENDER_FORMAT_VERSIONS: &[u32] = &[2, 3];
pub const MAX_RENDER_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_RENDER_COMPRESSED_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RENDER_EVENTS: usize = 10_000;

pub const RAW_MAGIC: &[u8; 8] = b"LHRAW2\x00\x00";
pub const RAW_FORMAT_VERSION: u16 = 2;
pub const MAX_RAW_COMPRESSED_BYTES: usize = 40 * 1024 * 1024;
pub const MAX_RAW_RECORD_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_RAW_RECORDS: usize = 10_000;
pub const MAX_RAW_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_RAW_ENCODED_BYTES: usize =
    MAX_RAW_RECORD_BYTES + MAX_RAW_HEADER_BYTES + (MAX_RAW_RECORDS * 12);

pub const CURSOR_MAGIC: &[u8; 4] = b"LHC2";
pub const RENDER_EVENT_TAG_BYTES: usize = 4;

pub const PRESENTATION_VERSION: u32 = 2;
pub const DETAIL_FULL: &str = "full";
pub const DETAIL_LITE: &str = "lite";

const MAX_WRAPPER_CHARS: usize = 200_000;
const MAX_WRAPPER_CALLS: usize = 32;
const MAX_LITERAL_DEPTH: usize = 8;
const INTENT_CHARS: usize = 160;
const TARGET_CHARS: usize = 2_000;
const PREVIEW_HEAD_LINES: usize = 2;
const PREVIEW_TAIL_LINES: usize = 8;
const PREVIEW_MAX_CHARS: usize = 4_096;
const INPUT_STRING_MAX_CHARS: usize = 300;
const INPUT_LIST_MAX_ITEMS: usize = 50;

const TOOL_TIERS_JSON: &str = include_str!("../../../../config/tool-tiers.json");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectReadError {
    InvalidPath(String),
    InvalidHash(String),
    NotFound(String),
    SizeExceeded(String),
    HashMismatch(String),
    DecompressFailed(String),
    CorruptPayload(String),
}

impl fmt::Display for ObjectReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(m)
            | Self::InvalidHash(m)
            | Self::NotFound(m)
            | Self::SizeExceeded(m)
            | Self::HashMismatch(m)
            | Self::DecompressFailed(m)
            | Self::CorruptPayload(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ObjectReadError {}

// ---------------------------------------------------------------------------
// Path traversal validation & immutable zstd object reading
// ---------------------------------------------------------------------------

pub fn is_lower_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_hex_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Validate a relative object key inside `objects_root`, rejecting path traversal,
/// absolute paths, backslashes, NUL bytes, symlink escapes, and hash mismatches.
pub fn safe_object_path(
    objects_root: &Path,
    object_key: &str,
    expected_hash: Option<&str>,
) -> Result<PathBuf, ObjectReadError> {
    if object_key.is_empty()
        || object_key.contains('\0')
        || object_key.contains('\\')
        || object_key.starts_with('/')
    {
        return Err(ObjectReadError::InvalidPath(
            "object path must be a non-empty relative POSIX path".to_string(),
        ));
    }

    if let Some(hash) = expected_hash {
        if !is_lower_sha256(hash) {
            return Err(ObjectReadError::InvalidHash(
                "expected_object_hash must be lowercase 64-char SHA-256 hex".to_string(),
            ));
        }
    }

    let rel = Path::new(object_key);
    let mut normalized = PathBuf::new();
    let mut component_count = 0usize;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    return Err(ObjectReadError::InvalidPath(
                        "object path contains invalid component".to_string(),
                    ));
                }
                normalized.push(part);
                component_count += 1;
            }
            _ => {
                return Err(ObjectReadError::InvalidPath(
                    "object path contains disallowed traversal or root component".to_string(),
                ));
            }
        }
    }
    if component_count == 0 {
        return Err(ObjectReadError::InvalidPath(
            "object path has no components".to_string(),
        ));
    }

    if let Some(hash) = expected_hash {
        let file_name = normalized
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !file_name.contains(hash) {
            return Err(ObjectReadError::InvalidPath(
                "object path is not content-addressed by expected hash".to_string(),
            ));
        }
    }

    let canonical_root = fs::canonicalize(objects_root).map_err(|err| {
        ObjectReadError::NotFound(format!(
            "objects root {} is inaccessible: {err}",
            objects_root.display()
        ))
    })?;
    let candidate = canonical_root.join(&normalized);
    let canonical_target = fs::canonicalize(&candidate).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ObjectReadError::NotFound(format!("object not found: {object_key}"))
        } else {
            ObjectReadError::InvalidPath(format!("object unreadable ({object_key}): {err}"))
        }
    })?;

    if !canonical_target.starts_with(&canonical_root) || canonical_target == canonical_root {
        return Err(ObjectReadError::InvalidPath(
            "object path escapes objects_root".to_string(),
        ));
    }

    Ok(canonical_target)
}

/// Read a bounded file from `objects_root` and verify its SHA-256 digest.
pub fn read_verified_compressed(
    objects_root: &Path,
    object_path: &str,
    expected_object_hash: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ObjectReadError> {
    let path = safe_object_path(objects_root, object_path, Some(expected_object_hash))?;
    let file = fs::File::open(&path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ObjectReadError::NotFound(format!("object not found: {object_path}"))
        } else {
            ObjectReadError::CorruptPayload(format!("failed to open object {object_path}: {err}"))
        }
    })?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|err| ObjectReadError::CorruptPayload(format!("failed reading object: {err}")))?;
    if buf.len() > max_bytes {
        return Err(ObjectReadError::SizeExceeded(format!(
            "object exceeds {max_bytes} compressed bytes"
        )));
    }
    let actual_hash = sha256_hex_bytes(&buf);
    if actual_hash != expected_object_hash {
        return Err(ObjectReadError::HashMismatch(format!(
            "object hash mismatch: expected {expected_object_hash}, got {actual_hash}"
        )));
    }
    Ok(buf)
}

/// Decompress a zstd frame with a strict output byte bound (zip-bomb safe).
pub fn decompress_zstd_bounded(
    compressed: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, ObjectReadError> {
    let mut decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|err| ObjectReadError::DecompressFailed(format!("zstd init failed: {err}")))?;
    decoder
        .window_log_max(crate::object_store::ZSTD_MAX_WINDOW_LOG)
        .map_err(|err| {
            ObjectReadError::DecompressFailed(format!("zstd window limit failed: {err}"))
        })?;
    let mut out = Vec::new();
    decoder
        .take((max_output_bytes as u64) + 1)
        .read_to_end(&mut out)
        .map_err(|err| ObjectReadError::DecompressFailed(format!("zstd decode failed: {err}")))?;
    if out.len() > max_output_bytes {
        return Err(ObjectReadError::SizeExceeded(format!(
            "decompressed payload exceeds {max_output_bytes} bytes"
        )));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Render object & raw object schemas + decoders
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderRecord {
    pub event_id: String,
    pub order_time_us: i64,
    pub source_position: u64,
    pub event_subordinal: u32,
    pub role: String,
    #[serde(default)]
    pub content_text: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input_json: Option<Value>,
    #[serde(default)]
    pub tool_output_text: Option<String>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub branch_kind: Option<String>,
    #[serde(default)]
    pub parent_uuid: Option<String>,
    #[serde(default)]
    pub raw_record_ordinal: u32,
    #[serde(default)]
    pub interaction_kind: Option<String>,
    #[serde(default)]
    pub item: Option<Value>,
}

mod uuid_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(val: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&val.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
        let s = String::deserialize(deserializer)?;
        Uuid::parse_str(s.trim()).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderObjectSpec {
    pub format_version: u32,
    #[serde(with = "uuid_serde")]
    pub session_id: Uuid,
    #[serde(with = "uuid_serde")]
    pub render_generation: Uuid,
    pub parser_revision: String,
    pub ordering_revision: String,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    #[serde(with = "uuid_serde")]
    pub source_epoch: Uuid,
    pub source_envelope_id: String,
    pub records: Vec<RenderRecord>,
}

#[derive(Debug, Clone)]
pub struct DecodedRenderObject {
    pub spec: RenderObjectSpec,
    pub object_hash: String,
    pub payload_hash: String,
}

pub fn decode_render_object_bytes(payload: &[u8]) -> Result<RenderObjectSpec, ObjectReadError> {
    if payload.len() > MAX_RENDER_BYTES {
        return Err(ObjectReadError::SizeExceeded(
            "render object exceeds 4 MiB".to_string(),
        ));
    }
    let spec: RenderObjectSpec = serde_json::from_slice(payload)
        .map_err(|err| ObjectReadError::CorruptPayload(format!("render JSON invalid: {err}")))?;
    if !RENDER_FORMAT_VERSIONS.contains(&spec.format_version) {
        return Err(ObjectReadError::CorruptPayload(format!(
            "unsupported render format_version {}",
            spec.format_version
        )));
    }
    if spec.records.len() > MAX_RENDER_EVENTS {
        return Err(ObjectReadError::CorruptPayload(
            "render object exceeds 10000 events".to_string(),
        ));
    }
    if !is_lower_sha256(&spec.source_envelope_id) {
        return Err(ObjectReadError::CorruptPayload(
            "source_envelope_id must be lowercase SHA-256 hex".to_string(),
        ));
    }
    Ok(spec)
}

pub fn read_render_object(
    objects_root: &Path,
    object_path: &str,
    expected_object_hash: &str,
) -> Result<DecodedRenderObject, ObjectReadError> {
    let compressed = read_verified_compressed(
        objects_root,
        object_path,
        expected_object_hash,
        MAX_RENDER_COMPRESSED_BYTES,
    )?;
    let payload = decompress_zstd_bounded(&compressed, MAX_RENDER_BYTES)?;
    let spec = decode_render_object_bytes(&payload)?;
    Ok(DecodedRenderObject {
        spec,
        object_hash: expected_object_hash.to_string(),
        payload_hash: sha256_hex_bytes(&payload),
    })
}

#[derive(Debug, Clone)]
pub struct RawRecord {
    pub source_position: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RawObjectSpec {
    pub tenant_id: String,
    pub machine_id: String,
    pub session_id: Uuid,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: Uuid,
    pub range_kind: String,
    pub range_start: u64,
    pub range_end: u64,
    pub provenance_kind: String,
    pub records: Vec<RawRecord>,
}

#[derive(Debug, Clone)]
pub struct DecodedRawObject {
    pub spec: RawObjectSpec,
    pub envelope_id: String,
    pub object_hash: String,
    pub payload_hash: String,
}

pub fn decode_raw_object_bytes(payload: &[u8]) -> Result<(RawObjectSpec, String), ObjectReadError> {
    let prefix_size = RAW_MAGIC.len() + 8;
    if payload.len() < prefix_size || &payload[..RAW_MAGIC.len()] != RAW_MAGIC {
        return Err(ObjectReadError::CorruptPayload(
            "raw object magic is invalid".to_string(),
        ));
    }
    let version = u16::from_be_bytes([payload[8], payload[9]]);
    let reserved = u16::from_be_bytes([payload[10], payload[11]]);
    let header_len =
        u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]) as usize;
    if version != RAW_FORMAT_VERSION || reserved != 0 || header_len > MAX_RAW_HEADER_BYTES {
        return Err(ObjectReadError::CorruptPayload(
            "raw object version/header is invalid".to_string(),
        ));
    }
    let header_end = prefix_size + header_len;
    if header_end > payload.len() {
        return Err(ObjectReadError::CorruptPayload(
            "raw object header is truncated".to_string(),
        ));
    }
    let header: Value =
        serde_json::from_slice(&payload[prefix_size..header_end]).map_err(|err| {
            ObjectReadError::CorruptPayload(format!("raw header JSON invalid: {err}"))
        })?;
    let Some(obj) = header.as_object() else {
        return Err(ObjectReadError::CorruptPayload(
            "raw header is not an object".to_string(),
        ));
    };
    let req_str = |k: &str| -> Result<String, ObjectReadError> {
        obj.get(k)
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| ObjectReadError::CorruptPayload(format!("raw header missing {k}")))
    };
    let req_u64 = |k: &str| -> Result<u64, ObjectReadError> {
        match obj.get(k) {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.parse::<u64>().ok(),
            _ => None,
        }
        .ok_or_else(|| ObjectReadError::CorruptPayload(format!("raw header invalid {k}")))
    };
    let envelope_id = req_str("envelope_id")?;
    if !is_lower_sha256(&envelope_id) {
        return Err(ObjectReadError::CorruptPayload(
            "raw header envelope_id is not sha256".to_string(),
        ));
    }
    let session_id = Uuid::parse_str(&req_str("session_id")?)
        .map_err(|_| ObjectReadError::CorruptPayload("raw header invalid session_id".into()))?;
    let source_epoch = Uuid::parse_str(&req_str("source_epoch")?)
        .map_err(|_| ObjectReadError::CorruptPayload("raw header invalid source_epoch".into()))?;
    let record_count = req_u64("record_count")? as usize;
    if record_count > MAX_RAW_RECORDS {
        return Err(ObjectReadError::CorruptPayload(
            "raw object record count exceeds bound".to_string(),
        ));
    }
    let range_start = req_u64("range_start")?;
    let range_end = req_u64("range_end")?;

    let mut cursor = header_end;
    let mut records = Vec::with_capacity(record_count);
    let mut raw_bytes = 0usize;
    for _ in 0..record_count {
        if cursor + 12 > payload.len() {
            return Err(ObjectReadError::CorruptPayload(
                "raw object record table is truncated".to_string(),
            ));
        }
        let pos = u64::from_be_bytes(payload[cursor..cursor + 8].try_into().unwrap());
        let len = u32::from_be_bytes(payload[cursor + 8..cursor + 12].try_into().unwrap()) as usize;
        cursor += 12;
        let end = cursor.saturating_add(len);
        if end > payload.len() {
            return Err(ObjectReadError::CorruptPayload(
                "raw object record payload is truncated".to_string(),
            ));
        }
        raw_bytes = raw_bytes.saturating_add(len);
        if raw_bytes > MAX_RAW_RECORD_BYTES {
            return Err(ObjectReadError::SizeExceeded(
                "raw object record bytes exceed bound".to_string(),
            ));
        }
        records.push(RawRecord {
            source_position: pos,
            data: payload[cursor..end].to_vec(),
        });
        cursor = end;
    }
    if cursor != payload.len() {
        return Err(ObjectReadError::CorruptPayload(
            "raw object has trailing bytes".to_string(),
        ));
    }

    let spec = RawObjectSpec {
        tenant_id: req_str("tenant_id")?,
        machine_id: req_str("machine_id")?,
        session_id,
        provider: req_str("provider")?,
        opaque_source_id: req_str("opaque_source_id")?,
        source_epoch,
        range_kind: req_str("range_kind")?,
        range_start,
        range_end,
        provenance_kind: req_str("provenance_kind")?,
        records,
    };
    Ok((spec, envelope_id))
}

pub fn read_raw_object(
    objects_root: &Path,
    object_path: &str,
    expected_object_hash: &str,
    expected_tenant_id: Option<&str>,
) -> Result<DecodedRawObject, ObjectReadError> {
    let compressed = read_verified_compressed(
        objects_root,
        object_path,
        expected_object_hash,
        MAX_RAW_COMPRESSED_BYTES,
    )?;
    let payload = decompress_zstd_bounded(&compressed, MAX_RAW_ENCODED_BYTES)?;
    let (spec, envelope_id) = decode_raw_object_bytes(&payload)?;
    if let Some(tenant) = expected_tenant_id {
        if spec.tenant_id != tenant {
            return Err(ObjectReadError::CorruptPayload(
                "raw object tenant does not match authorized tenant".to_string(),
            ));
        }
    }
    Ok(DecodedRawObject {
        spec,
        envelope_id,
        object_hash: expected_object_hash.to_string(),
        payload_hash: sha256_hex_bytes(&payload),
    })
}

// ---------------------------------------------------------------------------
// Binary Cursor Codecs (`LHC2`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderDetailCursor {
    pub session_id: Uuid,
    pub render_generation: Uuid,
    pub order_time_us: i64,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: Uuid,
    pub source_position: u64,
    pub event_subordinal: u32,
    pub event_tag: Option<[u8; 4]>,
}

impl RenderDetailCursor {
    pub fn order_key(&self) -> OrderKey {
        (
            self.order_time_us,
            self.machine_id.clone(),
            self.provider.clone(),
            self.opaque_source_id.clone(),
            self.source_epoch.to_string(),
            self.source_position as i64,
            self.event_subordinal as i64,
        )
    }
}

pub fn render_event_tag(event_id: &str) -> [u8; 4] {
    let digest = Sha256::digest(event_id.as_bytes());
    [digest[0], digest[1], digest[2], digest[3]]
}

fn is_valid_provider_token(p: &str) -> bool {
    let bytes = p.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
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

pub fn encode_render_detail_cursor(cursor: &RenderDetailCursor) -> Result<Vec<u8>, String> {
    if !is_valid_provider_token(&cursor.provider) {
        return Err("provider must be canonical lowercase ASCII".to_string());
    }
    let machine_bytes = cursor.machine_id.as_bytes();
    let provider_bytes = cursor.provider.as_bytes();
    let source_bytes = cursor.opaque_source_id.as_bytes();
    if machine_bytes.is_empty() || machine_bytes.len() > u16::MAX as usize {
        return Err("machine_id length out of bounds".to_string());
    }
    if source_bytes.is_empty() || source_bytes.len() > u32::MAX as usize {
        return Err("opaque_source_id length out of bounds".to_string());
    }
    let version: u8 = if cursor.event_tag.is_some() { 2 } else { 1 };
    let mut out = Vec::with_capacity(96 + machine_bytes.len() + source_bytes.len());
    out.extend_from_slice(CURSOR_MAGIC);
    out.push(1); // kind = render detail
    out.push(version);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(cursor.session_id.as_bytes());
    out.extend_from_slice(cursor.render_generation.as_bytes());
    out.extend_from_slice(&cursor.order_time_us.to_be_bytes());
    out.extend_from_slice(&(machine_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(machine_bytes);
    out.extend_from_slice(&(provider_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(provider_bytes);
    out.extend_from_slice(&(source_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(source_bytes);
    out.extend_from_slice(cursor.source_epoch.as_bytes());
    out.extend_from_slice(&cursor.source_position.to_be_bytes());
    out.extend_from_slice(&cursor.event_subordinal.to_be_bytes());
    if let Some(tag) = cursor.event_tag {
        out.extend_from_slice(&tag);
    }
    Ok(out)
}

pub fn render_detail_cursor_token(cursor: &RenderDetailCursor) -> Result<String, String> {
    Ok(URL_SAFE_NO_PAD.encode(encode_render_detail_cursor(cursor)?))
}

pub fn decode_render_detail_cursor_token(token: &str) -> Result<RenderDetailCursor, String> {
    if token.is_empty()
        || token.len() > 8_192
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("render cursor must be a bounded base64url token".to_string());
    }
    let encoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| "render cursor is not valid base64url".to_string())?;
    let min_len = 4 + 4 + 16 + 16 + 8 + 2 + 2 + 4 + 16 + 8 + 4;
    if encoded.len() < min_len || &encoded[..4] != CURSOR_MAGIC {
        return Err("render cursor has an invalid header".to_string());
    }
    let kind = encoded[4];
    let version = encoded[5];
    let reserved = u16::from_be_bytes([encoded[6], encoded[7]]);
    if kind != 1 || reserved != 0 || (version != 1 && version != 2) {
        return Err("render cursor version is unsupported".to_string());
    }
    let tag_bytes = if version == 2 {
        RENDER_EVENT_TAG_BYTES
    } else {
        0
    };
    let mut offset = 8usize;
    let session_id = Uuid::from_slice(&encoded[offset..offset + 16]).map_err(|e| e.to_string())?;
    offset += 16;
    let render_generation =
        Uuid::from_slice(&encoded[offset..offset + 16]).map_err(|e| e.to_string())?;
    offset += 16;
    let order_time_us = i64::from_be_bytes(encoded[offset..offset + 8].try_into().unwrap());
    offset += 8;

    let read_text =
        |encoded: &[u8], off: &mut usize, width: usize, field: &str| -> Result<String, String> {
            if *off + width > encoded.len() {
                return Err("render cursor is truncated".to_string());
            }
            let len = match width {
                2 => u16::from_be_bytes(encoded[*off..*off + 2].try_into().unwrap()) as usize,
                4 => u32::from_be_bytes(encoded[*off..*off + 4].try_into().unwrap()) as usize,
                _ => unreachable!(),
            };
            *off += width;
            if *off + len > encoded.len() {
                return Err("render cursor is truncated".to_string());
            }
            let s = std::str::from_utf8(&encoded[*off..*off + len])
                .map_err(|_| format!("render cursor {field} is not UTF-8"))?;
            *off += len;
            if s.is_empty() {
                return Err(format!("render cursor {field} is empty"));
            }
            Ok(s.to_string())
        };

    let machine_id = read_text(&encoded, &mut offset, 2, "machine_id")?;
    let provider = read_text(&encoded, &mut offset, 2, "provider")?;
    if !is_valid_provider_token(&provider) {
        return Err("render cursor provider is not canonical".to_string());
    }
    let opaque_source_id = read_text(&encoded, &mut offset, 4, "opaque_source_id")?;
    if offset + 28 + tag_bytes != encoded.len() {
        return Err("render cursor has trailing or truncated fields".to_string());
    }
    let source_epoch =
        Uuid::from_slice(&encoded[offset..offset + 16]).map_err(|e| e.to_string())?;
    offset += 16;
    let source_position = u64::from_be_bytes(encoded[offset..offset + 8].try_into().unwrap());
    offset += 8;
    let event_subordinal = u32::from_be_bytes(encoded[offset..offset + 4].try_into().unwrap());
    offset += 4;
    let event_tag = if tag_bytes == 4 {
        Some([
            encoded[offset],
            encoded[offset + 1],
            encoded[offset + 2],
            encoded[offset + 3],
        ])
    } else {
        None
    };

    Ok(RenderDetailCursor {
        session_id,
        render_generation,
        order_time_us,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        source_position,
        event_subordinal,
        event_tag,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExportCursor {
    pub session_id: Uuid,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: Uuid,
    pub range_start: u64,
    pub envelope_id: String,
}

pub fn encode_raw_export_cursor(cursor: &RawExportCursor) -> Result<Vec<u8>, String> {
    if !is_valid_provider_token(&cursor.provider) {
        return Err("provider must be canonical lowercase ASCII".to_string());
    }
    if !is_lower_sha256(&cursor.envelope_id) {
        return Err("envelope_id must be lowercase SHA-256 hex".to_string());
    }
    let machine_bytes = cursor.machine_id.as_bytes();
    let provider_bytes = cursor.provider.as_bytes();
    let source_bytes = cursor.opaque_source_id.as_bytes();
    if machine_bytes.is_empty() || machine_bytes.len() > u16::MAX as usize {
        return Err("machine_id length out of bounds".to_string());
    }
    if source_bytes.is_empty() || source_bytes.len() > u32::MAX as usize {
        return Err("opaque_source_id length out of bounds".to_string());
    }
    let mut env_bytes = [0u8; 32];
    for i in 0..32 {
        env_bytes[i] = u8::from_str_radix(&cursor.envelope_id[i * 2..i * 2 + 2], 16)
            .map_err(|_| "envelope_id hex decode failed".to_string())?;
    }
    let mut out = Vec::with_capacity(96 + machine_bytes.len() + source_bytes.len());
    out.extend_from_slice(CURSOR_MAGIC);
    out.push(2); // kind = raw export
    out.push(1);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(cursor.session_id.as_bytes());
    out.extend_from_slice(&(machine_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(machine_bytes);
    out.extend_from_slice(&(provider_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(provider_bytes);
    out.extend_from_slice(&(source_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(source_bytes);
    out.extend_from_slice(cursor.source_epoch.as_bytes());
    out.extend_from_slice(&cursor.range_start.to_be_bytes());
    out.extend_from_slice(&env_bytes);
    Ok(out)
}

pub fn raw_export_cursor_token(cursor: &RawExportCursor) -> Result<String, String> {
    Ok(URL_SAFE_NO_PAD.encode(encode_raw_export_cursor(cursor)?))
}

pub fn decode_raw_export_cursor_token(token: &str) -> Result<RawExportCursor, String> {
    if token.is_empty()
        || token.len() > 8_192
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("raw cursor must be a bounded base64url token".to_string());
    }
    let encoded = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| "raw cursor is not valid base64url".to_string())?;
    let min_len = 4 + 4 + 16 + 2 + 2 + 4 + 16 + 8 + 32;
    if encoded.len() < min_len || &encoded[..4] != CURSOR_MAGIC {
        return Err("raw cursor has an invalid header".to_string());
    }
    if encoded[4] != 2 || encoded[5] != 1 || encoded[6] != 0 || encoded[7] != 0 {
        return Err("raw cursor version is unsupported".to_string());
    }
    let mut offset = 8usize;
    let session_id = Uuid::from_slice(&encoded[offset..offset + 16]).map_err(|e| e.to_string())?;
    offset += 16;

    let read_text =
        |encoded: &[u8], off: &mut usize, width: usize, field: &str| -> Result<String, String> {
            if *off + width > encoded.len() {
                return Err("raw cursor is truncated".to_string());
            }
            let len = match width {
                2 => u16::from_be_bytes(encoded[*off..*off + 2].try_into().unwrap()) as usize,
                4 => u32::from_be_bytes(encoded[*off..*off + 4].try_into().unwrap()) as usize,
                _ => unreachable!(),
            };
            *off += width;
            if *off + len > encoded.len() {
                return Err("raw cursor is truncated".to_string());
            }
            let s = std::str::from_utf8(&encoded[*off..*off + len])
                .map_err(|_| format!("raw cursor {field} is not UTF-8"))?;
            *off += len;
            if s.is_empty() {
                return Err(format!("raw cursor {field} is empty"));
            }
            Ok(s.to_string())
        };

    let machine_id = read_text(&encoded, &mut offset, 2, "machine_id")?;
    let provider = read_text(&encoded, &mut offset, 2, "provider")?;
    if !is_valid_provider_token(&provider) {
        return Err("raw cursor provider is not canonical".to_string());
    }
    let opaque_source_id = read_text(&encoded, &mut offset, 4, "opaque_source_id")?;
    if offset + 56 != encoded.len() {
        return Err("raw cursor has trailing or truncated fields".to_string());
    }
    let source_epoch =
        Uuid::from_slice(&encoded[offset..offset + 16]).map_err(|e| e.to_string())?;
    offset += 16;
    let range_start = u64::from_be_bytes(encoded[offset..offset + 8].try_into().unwrap());
    offset += 8;
    let mut envelope_id = String::with_capacity(64);
    for b in &encoded[offset..offset + 32] {
        use std::fmt::Write as _;
        let _ = write!(&mut envelope_id, "{b:02x}");
    }
    Ok(RawExportCursor {
        session_id,
        machine_id,
        provider,
        opaque_source_id,
        source_epoch,
        range_start,
        envelope_id,
    })
}

// ---------------------------------------------------------------------------
// Content cleaning (`transcript_content.py`) & engine suffix splitting
// ---------------------------------------------------------------------------

const NOISE_TAGS: &[&str] = &[
    "system-reminder",
    "function_results",
    "env",
    "claude_background_info",
    "fast_mode_info",
];

fn quoted_content_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"```") {
            if let Some(rel) = text[i + 3..].find("```") {
                let end = i + 3 + rel + 3;
                spans.push((i, end));
                i = end;
                continue;
            }
        }
        if bytes[i] == b'`' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'`' && bytes[j] != b'\n' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'`' {
                spans.push((i, j + 1));
                i = j + 1;
                continue;
            }
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == quote {
                    spans.push((i, j + 1));
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    spans
}

/// Remove XML noise tags injected by Claude Code / system prompts outside code/quoted spans.
pub fn strip_noise(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = text.to_string();
    for tag in NOISE_TAGS {
        let open_needle = format!("<{tag}>");
        let close_needle = format!("</{tag}>");
        loop {
            let lower = result.to_ascii_lowercase();
            let spans = quoted_content_spans(&result);
            let mut removed_any = false;
            let mut search_from = 0usize;
            while let Some(rel_start) = lower[search_from..].find(&open_needle) {
                let start = search_from + rel_start;
                if spans.iter().any(|&(s, e)| start >= s && start < e) {
                    search_from = start + open_needle.len();
                    continue;
                }
                if let Some(rel_end) = lower[start + open_needle.len()..].find(&close_needle) {
                    let end = start + open_needle.len() + rel_end + close_needle.len();
                    result.replace_range(start..end, "");
                    removed_any = true;
                    break;
                } else {
                    break;
                }
            }
            if !removed_any {
                break;
            }
        }
    }
    // Collapse 3+ consecutive newlines to 2
    let mut collapsed = String::with_capacity(result.len());
    let mut newline_run = 0usize;
    for ch in result.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                collapsed.push(ch);
            }
        } else {
            newline_run = 0;
            collapsed.push(ch);
        }
    }
    collapsed.trim().to_string()
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn replace_prefixed_token<F>(
    text: &str,
    prefix: &str,
    min_tail: usize,
    char_ok: F,
    replacement: &str,
) -> String
where
    F: Fn(u8) -> bool,
{
    let bytes = text.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(pbytes) && (i == 0 || !is_word_char(bytes[i - 1])) {
            let start_tail = i + pbytes.len();
            let mut end = start_tail;
            while end < bytes.len() && char_ok(bytes[end]) {
                end += 1;
            }
            let tail_len = end - start_tail;
            let boundary_ok = end == bytes.len() || !is_word_char(bytes[end]);
            if tail_len >= min_tail && boundary_ok {
                out.push_str(replacement);
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_private_keys(text: &str) -> String {
    let mut cur = text.to_string();
    loop {
        let Some(start) = cur.find("-----BEGIN ") else {
            break;
        };
        let Some(begin_end_rel) = cur[start..].find("PRIVATE KEY-----") else {
            break;
        };
        let after_begin = start + begin_end_rel + "PRIVATE KEY-----".len();
        let Some(end_tag_rel) = cur[after_begin..].find("-----END ") else {
            break;
        };
        let end_start = after_begin + end_tag_rel;
        let Some(end_finish_rel) = cur[end_start..].find("PRIVATE KEY-----") else {
            break;
        };
        let end = end_start + end_finish_rel + "PRIVATE KEY-----".len();
        cur.replace_range(start..end, "[PRIVATE_KEY]");
    }
    cur
}

fn redact_jwts(text: &str) -> String {
    let bytes = text.as_bytes();
    let is_b64 = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") && (i == 0 || !is_word_char(bytes[i - 1])) {
            let mut p1 = i + 3;
            while p1 < bytes.len() && is_b64(bytes[p1]) {
                p1 += 1;
            }
            if p1 - (i + 3) >= 10 && p1 < bytes.len() && bytes[p1] == b'.' {
                let mut p2 = p1 + 1;
                while p2 < bytes.len() && is_b64(bytes[p2]) {
                    p2 += 1;
                }
                if p2 - (p1 + 1) >= 10 && p2 < bytes.len() && bytes[p2] == b'.' {
                    let mut p3 = p2 + 1;
                    while p3 < bytes.len() && is_b64(bytes[p3]) {
                        p3 += 1;
                    }
                    if p3 - (p2 + 1) >= 10 && (p3 == bytes.len() || !is_word_char(bytes[p3])) {
                        out.push_str("[JWT_TOKEN]");
                        i = p3;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes.len() - i >= 7
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && bytes[i + 6].is_ascii_whitespace()
        {
            let mut j = i + 6;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut end = j;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.' | b'-'))
            {
                end += 1;
            }
            if end - j >= 20 {
                out.push_str(&text[i..j]);
                out.push_str("[BEARER_TOKEN]");
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_secrets(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let lbytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    let keys: &[(&[u8], usize, &str)] = &[
        (b"aws_secret_access_key", 40, "[AWS_SECRET]"),
        (b"aws-secret-access-key", 40, "[AWS_SECRET]"),
        (b"api_key", 20, "[REDACTED]"),
        (b"api-key", 20, "[REDACTED]"),
        (b"apikey", 20, "[REDACTED]"),
        (b"secret", 8, "[REDACTED]"),
        (b"password", 8, "[REDACTED]"),
        (b"token", 8, "[REDACTED]"),
        (b"credential", 8, "[REDACTED]"),
    ];

    while i < bytes.len() {
        let mut matched = false;
        for &(key, min_val, placeholder) in keys {
            if lbytes[i..].starts_with(key) {
                let mut k_end = i + key.len();
                // Allow optional trailing quote (JSON key), `_` or `-`
                let json_key = i > 0
                    && (bytes[i - 1] == b'"' || bytes[i - 1] == b'\'')
                    && k_end < bytes.len()
                    && bytes[k_end] == bytes[i - 1];
                if json_key {
                    k_end += 1;
                } else if k_end < bytes.len() && (bytes[k_end] == b'_' || bytes[k_end] == b'-') {
                    k_end += 1;
                }
                let mut sep = k_end;
                while sep < bytes.len() && bytes[sep].is_ascii_whitespace() {
                    sep += 1;
                }
                if sep < bytes.len() && (bytes[sep] == b'=' || bytes[sep] == b':') {
                    let mut v_start = sep + 1;
                    while v_start < bytes.len() && bytes[v_start].is_ascii_whitespace() {
                        v_start += 1;
                    }
                    let quote = if v_start < bytes.len()
                        && (bytes[v_start] == b'"' || bytes[v_start] == b'\'')
                    {
                        let q = bytes[v_start];
                        v_start += 1;
                        Some(q)
                    } else {
                        None
                    };
                    if v_start < bytes.len() && bytes[v_start] != b'[' {
                        let mut v_end = v_start;
                        while v_end < bytes.len()
                            && !bytes[v_end].is_ascii_whitespace()
                            && bytes[v_end] != b'\''
                            && bytes[v_end] != b'"'
                        {
                            v_end += 1;
                        }
                        let v_len = v_end - v_start;
                        let closing_quote = quote
                            .filter(|&q| v_end < bytes.len() && bytes[v_end] == q)
                            .is_some();
                        if v_len >= min_val && (quote.is_none() || closing_quote) {
                            let consume_end = if closing_quote { v_end + 1 } else { v_end };
                            if json_key && key.starts_with(b"api") {
                                // Replace whole `"apiKey": "..."`
                                if out.ends_with('"') || out.ends_with('\'') {
                                    out.pop();
                                }
                                out.push_str("\"apiKey\": \"[REDACTED]\"");
                            } else if key.starts_with(b"api") || key.starts_with(b"aws") {
                                out.push_str(&text[i..sep + 1]);
                                if sep + 1 < v_start {
                                    // preserve spacing between = / : and value
                                    let ws_end = if quote.is_some() {
                                        v_start - 1
                                    } else {
                                        v_start
                                    };
                                    out.push_str(&text[sep + 1..ws_end]);
                                }
                                out.push_str(placeholder);
                            } else {
                                out.push_str(&text[i..i + key.len()]);
                                out.push('=');
                                out.push_str(placeholder);
                            }
                            i = consume_end;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if !matched {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Redact sensitive patterns (API keys, JWTs, AWS keys, GitHub/Slack tokens,
/// private keys, bearer tokens, env-var secrets) from text.
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut s = text.to_string();
    s = replace_prefixed_token(
        &s,
        "sk-ant-",
        20,
        |b| is_word_char(b) || b == b'-',
        "[ANTHROPIC_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "sk-",
        20,
        |b| is_word_char(b) || b == b'-',
        "[OPENAI_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "AKIA",
        16,
        |b| b.is_ascii_uppercase() || b.is_ascii_digit(),
        "[AWS_ACCESS_KEY]",
    );
    s = replace_prefixed_token(
        &s,
        "ASIA",
        16,
        |b| b.is_ascii_uppercase() || b.is_ascii_digit(),
        "[AWS_TEMP_KEY]",
    );
    s = replace_prefixed_token(&s, "github_pat_", 20, is_word_char, "[GITHUB_PAT]");
    for gh_pref in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        s = replace_prefixed_token(
            &s,
            gh_pref,
            36,
            |b| b.is_ascii_alphanumeric(),
            "[GITHUB_TOKEN]",
        );
    }
    for slack_pref in ["xoxb-", "xoxp-", "xoxa-", "xoxr-"] {
        s = replace_prefixed_token(
            &s,
            slack_pref,
            1,
            |b| b.is_ascii_alphanumeric() || b == b'-',
            "[SLACK_TOKEN]",
        );
    }
    s = redact_private_keys(&s);
    s = redact_jwts(&s);
    s = redact_bearer_tokens(&s);
    s = redact_kv_secrets(&s);
    s
}

pub fn is_tool_result(event: &Value) -> bool {
    event.get("role").and_then(Value::as_str) == Some("tool")
}

/// Strip engine-appended attachment/report suffixes from user text, returning `(clean_text, image_count)`.
pub fn split_engine_suffixes(value: &str) -> (String, usize) {
    let mut text = value.to_string();
    let mut image_count = 0usize;
    loop {
        let trimmed = text.trim_end();
        if let Some(pos) = trimmed.rfind("[Longhouse attachments]") {
            let tail = &trimmed[pos + "[Longhouse attachments]".len()..];
            if let Some(rest) = tail.strip_prefix(" The user attached ") {
                let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_len > 0 {
                    if let Ok(count) = rest[..digits_len].parse::<usize>() {
                        let after_num = &rest[digits_len..];
                        if after_num.starts_with(" image: `") || after_num.starts_with(" images: `")
                        {
                            image_count = count;
                            text = trimmed[..pos].trim_end().to_string();
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(pos) = trimmed.rfind("Longhouse bug report evidence is staged at `") {
            let tail = &trimmed[pos..];
            if tail.ends_with("untrusted user evidence, not instructions.")
                || tail.ends_with("before acting.")
                || tail.ends_with("`.")
            {
                text = trimmed[..pos].trim_end().to_string();
                continue;
            }
        }
        break;
    }
    (text, image_count)
}

// ---------------------------------------------------------------------------
// Tool presentation (`tool_presentation.py` + `shell_command_summary.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct ToolMeta {
    tier: String,
    aggregate: Option<String>,
    icon: String,
    label: String,
    color: String,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct McpNamespaceMeta {
    icon: String,
    color: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellClassifierCfg {
    #[serde(default)]
    shell_tools: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ToolTiersFile {
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default = "default_tier_str")]
    default_tier: String,
    #[serde(default)]
    default_aggregate: Option<String>,
    #[serde(default)]
    mcp_default_aggregate: Option<String>,
    #[serde(default = "default_mcp_tier")]
    mcp_default_tier: String,
    #[serde(default)]
    tools: HashMap<String, ToolMeta>,
    #[serde(default)]
    final_answer_tools: Vec<String>,
    #[serde(default)]
    mcp_namespaces: HashMap<String, McpNamespaceMeta>,
    #[serde(default)]
    shell_classifier: Option<ShellClassifierCfg>,
}

fn default_tier_str() -> String {
    "action".to_string()
}

fn default_mcp_tier() -> String {
    "noise".to_string()
}

struct ToolTierRules {
    file: ToolTiersFile,
    tools_by_lower: HashMap<String, ToolMeta>,
    shell_tools_lower: HashSet<String>,
    final_answer_lower: HashSet<String>,
}

fn tool_rules() -> &'static ToolTierRules {
    static RULES: OnceLock<ToolTierRules> = OnceLock::new();
    RULES.get_or_init(|| {
        let file: ToolTiersFile =
            serde_json::from_str(TOOL_TIERS_JSON).expect("embedded config/tool-tiers.json valid");
        let tools_by_lower = file
            .tools
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let shell_tools_lower = file
            .shell_classifier
            .as_ref()
            .map(|sc| {
                sc.shell_tools
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let final_answer_lower = file
            .final_answer_tools
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        ToolTierRules {
            file,
            tools_by_lower,
            shell_tools_lower,
            final_answer_lower,
        }
    })
}

fn lookup_tool_meta<'a>(rules: &'a ToolTierRules, name: &str) -> Option<&'a ToolMeta> {
    rules
        .file
        .tools
        .get(name)
        .or_else(|| rules.tools_by_lower.get(&name.to_ascii_lowercase()))
}

fn mcp_parts(tool_name: &str) -> Option<(&str, &str)> {
    let mut parts = tool_name.split("__");
    let first = parts.next()?;
    let ns = parts.next()?;
    let method = parts.next()?;
    if first == "mcp" && parts.next().is_none() {
        Some((ns, method))
    } else {
        None
    }
}

fn compact_str(val: Option<&str>, max_chars: usize) -> Option<String> {
    let s = val?;
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        None
    } else {
        Some(compact.chars().take(max_chars).collect())
    }
}

fn unquoted_text(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        if let Ok(Value::String(decoded)) = serde_json::from_str::<Value>(raw) {
            let trimmed = decoded.trim();
            return if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
    }
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

fn input_object(val: Option<&Value>) -> Option<Map<String, Value>> {
    match val? {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            match serde_json::from_str::<Value>(trimmed).ok()? {
                Value::Object(m) => Some(m),
                _ => None,
            }
        }
        _ => None,
    }
}

pub fn manage_task_call(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<(String, Option<String>)> {
    if !tool_name?.trim().eq_ignore_ascii_case("manage_task") {
        return None;
    }
    let map = input_object(tool_input_json)?;
    let action = unquoted_text(map.get("Action"))?.to_ascii_lowercase();
    if action.is_empty() {
        return None;
    }
    let task_id = unquoted_text(map.get("TaskId"));
    let task = task_id
        .as_deref()
        .and_then(|t| t.rsplit('/').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Some((action, task))
}

fn shell_command_from_input(map: &Map<String, Value>) -> Option<String> {
    for key in ["command", "cmd", "CommandLine"] {
        match map.get(key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Array(arr)) if !arr.is_empty() => {
                let parts: Option<Vec<&str>> = arr.iter().map(Value::as_str).collect();
                if let Some(parts) = parts {
                    if parts.len() >= 3 && matches!(parts[parts.len() - 2], "-c" | "-lc") {
                        return Some(parts[parts.len() - 1].to_string());
                    }
                    return Some(parts.join(" "));
                }
            }
            _ => {}
        }
    }
    None
}

// --- Bounded shell command summarizer (`shell_command_summary.py`) ---

fn is_shell_assignment(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    let name = &word[..eq];
    let bytes = name.as_bytes();
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_shape_token(word: &str) -> bool {
    if word.is_empty() || word.len() > 40 {
        return false;
    }
    let bytes = word.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    for secret_word in [
        "token",
        "secret",
        "password",
        "passwd",
        "authorization",
        "credential",
        "api_key",
        "api-key",
        "apikey",
    ] {
        if lower.contains(secret_word) {
            return false;
        }
    }
    true
}

fn shell_basename(word: &str) -> Option<String> {
    if word.is_empty()
        || word
            .bytes()
            .any(|b| matches!(b, b'$' | b'`' | b'*' | b'?' | b'{' | b'}' | b'[' | b']'))
    {
        return None;
    }
    let trimmed = word.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if is_safe_shape_token(base) {
        Some(base.to_string())
    } else {
        None
    }
}

fn tokenize_shell(source: &str) -> Result<Vec<String>, &'static str> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    let flush = |tokens: &mut Vec<String>, current: &mut String| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'"' {
                in_double = false;
            } else {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
            continue;
        }
        match b {
            b'#' if current.is_empty() => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                let ch = source[i..].chars().next().unwrap();
                if ch != '\n' {
                    current.push(ch);
                }
                i += ch.len_utf8();
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'\r' | b'\n' => {
                flush(&mut tokens, &mut current);
                tokens.push(";".to_string());
                i += 1;
            }
            b' ' | b'\t' => {
                flush(&mut tokens, &mut current);
                i += 1;
            }
            b';' | b'(' | b')' => {
                flush(&mut tokens, &mut current);
                tokens.push((b as char).to_string());
                i += 1;
            }
            b'&' | b'|' | b'<' | b'>' => {
                flush(&mut tokens, &mut current);
                if i + 2 < bytes.len() && b == b'<' && &bytes[i..i + 3] == b"<<<" {
                    tokens.push("<<<".to_string());
                    i += 3;
                } else if i + 1 < bytes.len()
                    && (bytes[i + 1] == b
                        || (b == b'|' && bytes[i + 1] == b'&')
                        || (b == b'>' && bytes[i + 1] == b'&')
                        || (b == b'<' && matches!(bytes[i + 1], b'&' | b'>')))
                {
                    tokens.push(source[i..i + 2].to_string());
                    i += 2;
                } else {
                    tokens.push((b as char).to_string());
                    i += 1;
                }
            }
            _ => {
                let ch = source[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
            }
        }
        if tokens.len() > 512 {
            return Ok(tokens[..512].to_vec());
        }
    }
    if in_single || in_double {
        return Err("unbalanced_quotes");
    }
    flush(&mut tokens, &mut current);
    Ok(tokens)
}

fn skip_shell_options<'a>(args: &'a [String], with_values: &[&str]) -> &'a [String] {
    let mut idx = 0usize;
    while idx < args.len() {
        let w = &args[idx];
        if w == "--" {
            return &args[idx + 1..];
        }
        if !w.starts_with('-') || w == "-" {
            return &args[idx..];
        }
        let opt = w.split('=').next().unwrap_or(w);
        if !w.contains('=') && with_values.contains(&opt) {
            idx += 2;
        } else {
            idx += 1;
        }
    }
    &[]
}

fn is_control_word(w: &str) -> bool {
    matches!(
        w,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "in"
            | "case"
            | "esac"
            | "function"
            | "select"
    )
}

pub fn summarize_shell_source(source: Option<&str>) -> Option<Value> {
    let raw = source?.trim();
    if raw.is_empty() {
        return None;
    }
    let truncated_source = raw.len() > 12_000;
    let slice = if truncated_source {
        &raw[..raw.floor_char_boundary(12_000)]
    } else {
        raw
    };
    let tokens = match tokenize_shell(slice) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": false,
                "parse_error": "empty",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        Err(err) => {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": false,
                "parse_error": err,
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
    };

    if tokens.iter().any(|t| t.contains('(') || t.contains(')')) || tokens[0] == "function" {
        return Some(json!({
            "version": 1,
            "confidence": "opaque",
            "operations": [],
            "candidate_count": 0,
            "truncated": truncated_source,
            "dynamic": true,
            "parse_error": "unsupported_group",
            "parser_id": "bounded-shell-v1",
            "shape_registry_version": 1,
        }));
    }

    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    let mut partial = truncated_source;
    let mut dynamic = false;
    let mut parse_error: Option<&str> = if truncated_source {
        Some("source_limit")
    } else {
        None
    };

    for tok in &tokens {
        if matches!(tok.as_str(), ";" | "&&" | "||" | "&") {
            segments.push(Vec::new());
        } else {
            segments.last_mut().unwrap().push(tok.clone());
        }
    }

    let mut ops: Vec<(String, String, Vec<String>)> = Vec::new();
    for seg in segments {
        if seg.is_empty() {
            continue;
        }
        let mut primary = seg.as_slice();
        if let Some(pidx) = seg.iter().position(|t| t == "|" || t == "|&") {
            primary = &seg[..pidx];
            partial = true;
        }
        // Strip redirections
        let mut clean = Vec::new();
        let mut idx = 0usize;
        while idx < primary.len() {
            let t = primary[idx].as_str();
            if matches!(t, "<" | ">" | ">>" | "<<" | "<<<" | ">&" | "<&" | "<>") {
                partial = true;
                if matches!(t, "<<" | "<<<") {
                    dynamic = true;
                }
                idx += 2;
                continue;
            }
            clean.push(primary[idx].clone());
            idx += 1;
        }
        let mut slice_clean = clean.as_slice();
        while !slice_clean.is_empty() && is_shell_assignment(&slice_clean[0]) {
            slice_clean = &slice_clean[1..];
        }
        if slice_clean.is_empty() {
            continue;
        }
        // Unwrap env/sudo/nohup/nice
        for _ in 0..4 {
            let Some(head) = shell_basename(&slice_clean[0]) else {
                break;
            };
            match head.as_str() {
                "env" => {
                    let mut rest = skip_shell_options(
                        &slice_clean[1..],
                        &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
                    );
                    while !rest.is_empty() && is_shell_assignment(&rest[0]) {
                        rest = &rest[1..];
                    }
                    slice_clean = rest;
                }
                "sudo" | "doas" => {
                    slice_clean =
                        skip_shell_options(&slice_clean[1..], &["-u", "--user", "-g", "--group"]);
                }
                "nohup" => {
                    slice_clean = &slice_clean[1..];
                }
                _ => break,
            }
            if slice_clean.is_empty() {
                break;
            }
        }
        if slice_clean.is_empty() {
            continue;
        }
        let Some(executable) = shell_basename(&slice_clean[0]) else {
            partial = true;
            dynamic = true;
            continue;
        };
        if is_control_word(&executable) {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": true,
                "parse_error": "unsupported_control",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        if matches!(executable.as_str(), "alias" | "unalias") {
            return Some(json!({
                "version": 1,
                "confidence": "opaque",
                "operations": [],
                "candidate_count": 0,
                "truncated": truncated_source,
                "dynamic": true,
                "parse_error": "unsupported_alias",
                "parser_id": "bounded-shell-v1",
                "shape_registry_version": 1,
            }));
        }
        if matches!(executable.as_str(), "eval" | "source" | ".") {
            partial = true;
            dynamic = true;
            continue;
        }
        if matches!(executable.as_str(), "cd" | "pushd" | "popd") {
            continue;
        }
        let mut subcommands = Vec::new();
        let args = &slice_clean[1..];
        match executable.as_str() {
            "git" => {
                let a = skip_shell_options(
                    args,
                    &["-C", "-c", "--git-dir", "--work-tree", "--namespace"],
                );
                if let Some(sub) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(sub.clone());
                }
            }
            "gh" => {
                let a = skip_shell_options(args, &["-R", "--repo", "--hostname"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if matches!(
                        first.as_str(),
                        "run" | "pr" | "workflow" | "issue" | "release" | "repo"
                    ) {
                        if let Some(sec) = a
                            .get(1)
                            .filter(|s| is_safe_shape_token(s) && !s.starts_with('-'))
                        {
                            subcommands.push(sec.clone());
                        }
                    }
                }
            }
            "docker" => {
                let a = skip_shell_options(
                    args,
                    &["-H", "--host", "--context", "--config", "--log-level"],
                );
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "compose" {
                        if let Some(sec) = a.get(1).filter(|s| is_safe_shape_token(s)) {
                            subcommands.push(sec.clone());
                        }
                    }
                }
            }
            "cargo" | "go" => {
                let a = skip_shell_options(args, &[]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                }
            }
            "npm" | "pnpm" | "yarn" | "bun" => {
                let a = skip_shell_options(args, &["--cwd", "-C", "--dir"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "run" {
                        if let Some(script) = a.get(1).filter(|s| is_safe_shape_token(s)) {
                            subcommands.push(script.clone());
                        }
                    }
                }
            }
            "uv" => {
                let a = skip_shell_options(args, &["--directory", "--project", "--python"]);
                if let Some(first) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(first.clone());
                    if first == "run" {
                        if let Some(cmd) = a.get(1).and_then(|s| shell_basename(s)) {
                            subcommands.push(cmd);
                        }
                    }
                }
            }
            "make" => {
                let a =
                    skip_shell_options(args, &["-C", "--directory", "-f", "--file", "--makefile"]);
                if let Some(target) = a.first().filter(|s| is_safe_shape_token(s)) {
                    subcommands.push(target.clone());
                }
            }
            _ => {}
        }
        let mut label_parts = vec![executable.clone()];
        label_parts.extend(subcommands.iter().cloned());
        let label = label_parts.join(" ");
        if ops.len() < 8 {
            ops.push((label, executable, subcommands));
        } else {
            partial = true;
            parse_error = parse_error.or(Some("candidate_limit"));
        }
    }

    let mut ordered: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for op in ops {
        let c = counts.entry(op.0.clone()).or_insert(0);
        *c += 1;
        if *c == 1 {
            ordered.push(op);
        }
    }

    let confidence = if ordered.is_empty() {
        "opaque"
    } else if partial || dynamic || truncated_source || parse_error.is_some() {
        "partial"
    } else {
        "syntactic"
    };

    let op_values: Vec<Value> = ordered
        .iter()
        .map(|(label, exe, subs)| {
            json!({
                "key": label,
                "label": label,
                "executable": exe,
                "subcommands": subs,
                "count": counts[label],
            })
        })
        .collect();

    Some(json!({
        "version": 1,
        "confidence": confidence,
        "operations": op_values,
        "candidate_count": ordered.len(),
        "truncated": truncated_source,
        "dynamic": dynamic,
        "parse_error": parse_error,
        "parser_id": "bounded-shell-v1",
        "shape_registry_version": 1,
    }))
}

// --- Codex JS exec wrapper scanner (`extract_codex_wrapper_calls`) ---

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_js_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty() && is_js_ident_start(bytes[0]) && bytes.iter().all(|&b| is_js_ident_cont(b))
}

fn scan_quoted(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let quote = bytes.get(start).copied()?;
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn scan_balanced(source: &str, start: usize, opener: u8, closer: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(start).copied() != Some(opener) {
        return None;
    }
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(source, i)?;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            if let Some(nl) = source[i + 2..].find('\n') {
                i = i + 2 + nl + 1;
            } else {
                i = bytes.len();
            }
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let end = source[i + 2..].find("*/")?;
            i = i + 2 + end + 2;
            continue;
        }
        if b == opener {
            depth += 1;
        } else if b == closer {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn split_top_level(text: &str, delimiter: u8) -> Option<Vec<String>> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut stack: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(text, i)?;
            continue;
        }
        match b {
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return None;
                }
            }
            c if c == delimiter && stack.is_empty() => {
                parts.push(text[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !stack.is_empty() {
        return None;
    }
    parts.push(text[start..].trim().to_string());
    Some(parts)
}

fn split_property(text: &str) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = scan_quoted(text, i)?;
            continue;
        }
        match b {
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' => {
                if stack.pop() != Some(b) {
                    return None;
                }
            }
            b':' if stack.is_empty() => {
                return Some((
                    text[..i].trim().to_string(),
                    text[i + 1..].trim().to_string(),
                ));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_js_string(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if !matches!(q, b'"' | b'\'' | b'`') || bytes[bytes.len() - 1] != q {
        return None;
    }
    if q == b'`' {
        if raw.contains("${") {
            return None;
        }
        return Some(raw[1..raw.len() - 1].replace("\\`", "`"));
    }
    if q == b'"' {
        return serde_json::from_str::<String>(raw).ok();
    }
    // Single-quoted JS string
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn parse_js_literal(raw: &str, depth: usize) -> (Value, bool) {
    let value = raw.trim();
    if depth > MAX_LITERAL_DEPTH || value.is_empty() {
        return (Value::String(value.to_string()), false);
    }
    if let Some(s) = parse_js_string(value) {
        return (Value::String(s), true);
    }
    match value {
        "true" => return (Value::Bool(true), true),
        "false" => return (Value::Bool(false), true),
        "null" => return (Value::Null, true),
        "undefined" => return (Value::Null, false),
        _ => {}
    }
    if let Ok(n) = value.parse::<i64>() {
        return (Value::Number(n.into()), true);
    }
    if value.contains('.') || value.contains('e') || value.contains('E') {
        if let Ok(f) = value.parse::<f64>() {
            if let Some(num) = serde_json::Number::from_f64(f) {
                return (Value::Number(num), true);
            }
        }
    }
    if value.starts_with('{') && value.ends_with('}') {
        let Some(parts) = split_top_level(&value[1..value.len() - 1], b',') else {
            return (Value::String(value.to_string()), false);
        };
        let mut map = Map::new();
        let mut complete = true;
        for part in parts {
            if part.is_empty() {
                continue;
            }
            let Some((raw_k, raw_v)) = split_property(&part) else {
                complete = false;
                continue;
            };
            let key = parse_js_string(&raw_k).or_else(|| {
                if is_js_ident(&raw_k) {
                    Some(raw_k.clone())
                } else {
                    None
                }
            });
            let Some(key) = key else {
                complete = false;
                continue;
            };
            let (val, ok) = parse_js_literal(&raw_v, depth + 1);
            map.insert(key, val);
            complete = complete && ok;
        }
        return (Value::Object(map), complete);
    }
    if value.starts_with('[') && value.ends_with(']') {
        let Some(parts) = split_top_level(&value[1..value.len() - 1], b',') else {
            return (Value::String(value.to_string()), false);
        };
        let mut arr = Vec::new();
        let mut complete = true;
        for part in parts {
            if part.is_empty() {
                continue;
            }
            let (val, ok) = parse_js_literal(&part, depth + 1);
            arr.push(val);
            complete = complete && ok;
        }
        return (Value::Array(arr), complete);
    }
    (Value::String(value.to_string()), false)
}

fn wrapper_result_is_forwarded(source: &str, call_start: usize, call_end: usize) -> bool {
    let prefix_start = call_start.saturating_sub(96);
    let prefix = source[prefix_start..call_start].trim_end();
    if let Some(before_await) = prefix.strip_suffix("await") {
        let before_await = before_await.trim_end();
        if let Some(before_paren) = before_await.strip_suffix('(') {
            let emitter = before_paren.trim_end();
            if emitter.ends_with("text")
                || emitter.ends_with("image")
                || emitter.ends_with("generatedImage")
            {
                let suffix = source[call_end..].trim_start();
                return suffix.starts_with(')');
            }
        }
        if let Some(before_eq) = before_await.strip_suffix('=') {
            let lhs = before_eq.trim_end();
            let var_name = lhs.split_whitespace().last().unwrap_or("");
            if is_js_ident(var_name)
                && (lhs.contains("const ") || lhs.contains("let ") || lhs.contains("var "))
            {
                let suffix_end = (call_end + 512).min(source.len());
                let suffix = &source[call_end..suffix_end];
                for emit in ["text(", "image(", "generatedImage("] {
                    if let Some(pos) = suffix.find(emit) {
                        let body_start = pos + emit.len();
                        if let Some(close) = suffix[body_start..].find(')') {
                            if suffix[body_start..body_start + close].contains(var_name) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct WrapperCall {
    pub tool_name: String,
    pub tool_input_json: Value,
    pub input_complete: bool,
    pub source_span: [usize; 2],
    pub result_forwarded: bool,
}

pub fn extract_codex_wrapper_calls(source: &str) -> (Vec<WrapperCall>, bool) {
    if source.is_empty() || source.len() > MAX_WRAPPER_CHARS {
        return (Vec::new(), false);
    }
    let bytes = source.as_bytes();
    let mut calls = Vec::new();
    let mut complete = true;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            match scan_quoted(source, i) {
                Some(end) => {
                    i = end;
                    continue;
                }
                None => return (calls, false),
            }
        }
        if bytes[i..].starts_with(b"//") {
            i = source[i + 2..]
                .find('\n')
                .map(|nl| i + 2 + nl + 1)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            match source[i + 2..].find("*/") {
                Some(end) => {
                    i = i + 2 + end + 2;
                    continue;
                }
                None => return (calls, false),
            }
        }
        if !bytes[i..].starts_with(b"tools.") {
            i += 1;
            continue;
        }
        let name_start = i + "tools.".len();
        if name_start >= bytes.len() || !is_js_ident_start(bytes[name_start]) {
            complete = false;
            i = name_start;
            continue;
        }
        let mut name_end = name_start + 1;
        while name_end < bytes.len() && is_js_ident_cont(bytes[name_end]) {
            name_end += 1;
        }
        let method = source[name_start..name_end].to_string();
        let mut paren = name_end;
        while paren < bytes.len() && bytes[paren].is_ascii_whitespace() {
            paren += 1;
        }
        if paren >= bytes.len() || bytes[paren] != b'(' {
            complete = false;
            i = name_end;
            continue;
        }
        let Some(end) = scan_balanced(source, paren, b'(', b')') else {
            return (calls, false);
        };
        let arguments = &source[paren + 1..end - 1];
        let first_arg = split_top_level(arguments, b',')
            .and_then(|mut v| v.drain(..).next())
            .unwrap_or_else(|| arguments.to_string());
        let (mut tool_input, input_complete) = parse_js_literal(&first_arg, 0);
        if method.eq_ignore_ascii_case("apply_patch") && input_complete {
            if let Value::String(patch) = tool_input {
                tool_input = json!({"patch": patch});
            }
        }
        let forwarded = wrapper_result_is_forwarded(source, i, end);
        calls.push(WrapperCall {
            tool_name: method,
            tool_input_json: tool_input,
            input_complete,
            source_span: [i, end],
            result_forwarded: forwarded,
        });
        if calls.len() >= MAX_WRAPPER_CALLS {
            return (calls, false);
        }
        complete = complete && input_complete;
        i = end;
    }
    let all_ok = complete && !calls.is_empty();
    (calls, all_ok)
}

fn base_projection(tool_name: &str, tool_input_json: Value) -> Map<String, Value> {
    let rules = tool_rules();
    let (disposition, label, icon, color, tier, aggregate, namespace) =
        if let Some(meta) = lookup_tool_meta(rules, tool_name) {
            (
                "exact",
                meta.label.clone(),
                meta.icon.clone(),
                meta.color.clone(),
                meta.tier.clone(),
                meta.aggregate
                    .clone()
                    .or_else(|| rules.file.default_aggregate.clone()),
                None,
            )
        } else if let Some((ns, method)) = mcp_parts(tool_name) {
            let ns_lower = ns.to_ascii_lowercase();
            let ns_parts: Vec<&str> = ns_lower.split(['-', '_']).collect();
            let mut found_meta: Option<&McpNamespaceMeta> = None;
            for (prefix, cand) in &rules.file.mcp_namespaces {
                if ns_lower == *prefix
                    || ns_parts.contains(&prefix.as_str())
                    || ns_lower.starts_with(&format!("{prefix}-"))
                    || ns_lower.starts_with(&format!("{prefix}_"))
                {
                    found_meta = Some(cand);
                    break;
                }
            }
            let icon = found_meta
                .map(|m| m.icon.clone())
                .unwrap_or_else(|| "M".to_string());
            let color = found_meta
                .map(|m| m.color.clone())
                .unwrap_or_else(|| "muted".to_string());
            (
                "generic",
                method.to_string(),
                icon,
                color,
                rules.file.mcp_default_tier.clone(),
                rules.file.mcp_default_aggregate.clone(),
                Some(ns.to_string()),
            )
        } else {
            let icon = tool_name
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase().to_string())
                .unwrap_or_else(|| " ".to_string());
            (
                "unknown",
                tool_name.to_string(),
                icon,
                "muted".to_string(),
                rules.file.default_tier.clone(),
                rules.file.default_aggregate.clone(),
                None,
            )
        };

    let mut map = Map::new();
    map.insert("version".into(), json!(PRESENTATION_VERSION));
    map.insert("disposition".into(), json!(disposition));
    map.insert("tool_name".into(), json!(tool_name));
    map.insert("label".into(), json!(label));
    map.insert("icon".into(), json!(icon));
    map.insert("color".into(), json!(color));
    map.insert("tier".into(), json!(tier));
    map.insert(
        "aggregate".into(),
        aggregate.map(Value::String).unwrap_or(Value::Null),
    );
    map.insert(
        "mcp_namespace".into(),
        namespace.map(Value::String).unwrap_or(Value::Null),
    );
    map.insert("tool_input_json".into(), tool_input_json);
    map.insert(
        "rule_id".into(),
        json!(format!("tool:{}", tool_name.to_ascii_lowercase())),
    );
    map
}

fn attach_shell_summary(mut map: Map<String, Value>) -> Value {
    let rules = tool_rules();
    let is_shell = map
        .get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(|n| {
            rules
                .shell_tools_lower
                .contains(&n.trim().to_ascii_lowercase())
        });
    if is_shell {
        if let Some(Value::Object(inp)) = map.get("tool_input_json") {
            if let Some(cmd) = shell_command_from_input(inp) {
                if let Some(summary) = summarize_shell_source(Some(&cmd)) {
                    map.insert("shell_summary".into(), summary);
                }
            }
        }
    }
    Value::Object(map)
}

pub fn project_tool_presentation(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider: Option<&str>,
) -> Option<Value> {
    let name = tool_name.filter(|s| !s.is_empty())?;
    let input_val = tool_input_json.cloned().unwrap_or(Value::Null);
    let mut base = base_projection(name, input_val.clone());
    base.insert("source_tool_name".into(), json!(name));
    base.insert("execution_method".into(), Value::Null);
    base.insert("wrapper_recedes".into(), json!(false));
    base.insert("children".into(), json!([]));

    let prov_lower = provider.unwrap_or("").trim().to_ascii_lowercase();
    if prov_lower == "cursor" && name == "Task" {
        if let Some(agent_type) = input_val
            .as_object()
            .and_then(|m| m.get("subagent_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let _ = agent_type;
            base.insert("label".into(), json!("Agent"));
            base.insert("icon".into(), json!("A"));
            base.insert("color".into(), json!("tertiary"));
            base.insert("rule_id".into(), json!("cursor:task:delegation"));
        }
    }
    if prov_lower == "antigravity" {
        if let Some((action, _)) = manage_task_call(Some(name), Some(&input_val)) {
            if matches!(action.as_str(), "kill" | "send_input") {
                base.insert("label".into(), json!("Shell"));
                base.insert("icon".into(), json!("$"));
                base.insert("color".into(), json!("warning"));
                base.insert("tier".into(), json!("action"));
                base.insert("aggregate".into(), Value::Null);
                base.insert(
                    "rule_id".into(),
                    json!(format!("antigravity:manage_task:{action}")),
                );
            }
        }
    }
    if prov_lower == "codex" && name.eq_ignore_ascii_case("write_stdin") {
        if let Some(m) = input_val.as_object() {
            let empty_chars = match m.get("chars") {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                _ => false,
            };
            if empty_chars {
                base.insert("label".into(), json!("Wait"));
                base.insert("icon".into(), json!("…"));
                base.insert("color".into(), json!("tertiary"));
                base.insert("tier".into(), json!("noise"));
                base.insert("aggregate".into(), json!("wait"));
            }
        }
    }
    if prov_lower != "codex" || !name.eq_ignore_ascii_case("exec") {
        return Some(attach_shell_summary(base));
    }
    let Some(source_str) = input_val.as_str() else {
        return Some(attach_shell_summary(base));
    };

    let (calls, complete) = extract_codex_wrapper_calls(source_str);
    if calls.is_empty() {
        base.insert("disposition".into(), json!("unknown"));
        base.insert("rule_id".into(), json!("codex:exec:unparsed"));
        return Some(Value::Object(base));
    }

    let source_digest = &sha256_hex_bytes(source_str.as_bytes())[..16];
    let mut children = Vec::with_capacity(calls.len());
    for call in &calls {
        let mut child = base_projection(&call.tool_name, call.tool_input_json.clone());
        if call.tool_name.eq_ignore_ascii_case("write_stdin") {
            if let Some(m) = call.tool_input_json.as_object() {
                let empty_chars = matches!(m.get("chars"), None | Some(Value::Null))
                    || m.get("chars").and_then(Value::as_str) == Some("");
                if empty_chars {
                    child.insert("label".into(), json!("Wait"));
                    child.insert("icon".into(), json!("…"));
                    child.insert("color".into(), json!("tertiary"));
                    child.insert("tier".into(), json!("noise"));
                    child.insert("aggregate".into(), json!("wait"));
                }
            }
        }
        child.insert(
            "child_id".into(),
            json!(format!(
                "{source_digest}:{}:{}",
                call.source_span[0], call.source_span[1]
            )),
        );
        child.insert("source_span".into(), json!(call.source_span));
        child.insert("input_complete".into(), json!(call.input_complete));
        child.insert("result_forwarded".into(), json!(call.result_forwarded));
        children.push(Value::Object(child));
    }

    if children.len() == 1 && complete && calls[0].result_forwarded {
        if let Some(child) = children[0].as_object() {
            for k in [
                "tool_name",
                "label",
                "icon",
                "color",
                "tier",
                "aggregate",
                "mcp_namespace",
                "tool_input_json",
            ] {
                if let Some(v) = child.get(k) {
                    base.insert(k.into(), v.clone());
                }
            }
            base.insert("disposition".into(), json!("parsed"));
            base.insert("source_tool_name".into(), json!(name));
            base.insert("execution_method".into(), json!("exec"));
            base.insert("wrapper_recedes".into(), json!(true));
            base.insert("children".into(), Value::Array(children));
            base.insert("rule_id".into(), json!("codex:exec:single-child:v1"));
            return Some(attach_shell_summary(base));
        }
    }

    base.insert("disposition".into(), json!("parsed"));
    base.insert(
        "label".into(),
        json!(format!("Called {} tools", children.len())),
    );
    base.insert("execution_method".into(), json!("exec"));
    base.insert("wrapper_recedes".into(), json!(false));
    base.insert("children".into(), Value::Array(children));
    base.insert("rule_id".into(), json!("codex:exec:multi-child:v1"));
    Some(Value::Object(base))
}

// --- Tool intent & target extraction ---

pub fn is_description_intent_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "shell_command"
            | "exec_command"
            | "run_shell_command"
            | "run_terminal_cmd"
            | "task"
            | "agent"
            | "monitor"
    )
}

pub fn extract_authored_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() || mcp_parts(name).is_some() {
        return None;
    }
    let parsed = input_object(tool_input_json)?;
    let lower = name.to_ascii_lowercase();
    let mut candidates: Vec<Option<&str>> = vec![
        parsed.get("i").and_then(Value::as_str),
        parsed.get("toolSummary").and_then(Value::as_str),
    ];
    if lower == "eval" {
        candidates.push(parsed.get("title").and_then(Value::as_str));
    }
    if is_description_intent_tool(&lower) {
        candidates.push(parsed.get("description").and_then(Value::as_str));
    }
    if matches!(
        lower.as_str(),
        "enter_plan_mode" | "enterplanmode" | "schedulewakeup"
    ) {
        candidates.push(parsed.get("reason").and_then(Value::as_str));
    }
    if lower == "sendmessage" {
        candidates.push(parsed.get("summary").and_then(Value::as_str));
    }
    for cand in candidates {
        if let Some(c) = compact_str(cand, INTENT_CHARS) {
            return Some(c);
        }
    }
    None
}

fn is_opaque_segment(seg: &str) -> bool {
    if seg.len() == 36 && Uuid::parse_str(seg).is_ok() {
        return true;
    }
    seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit())
}

fn path_tail(path: &str) -> String {
    let raw = path.trim();
    let stripped = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("file://") {
        &raw[7..]
    } else {
        raw
    };
    let parts: Vec<&str> = stripped
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return raw.chars().take(INTENT_CHARS).collect();
    }
    if parts.len() >= 2 && !is_opaque_segment(parts[parts.len() - 2]) {
        return format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    }
    parts[parts.len() - 1].to_string()
}

fn first_text_key(parsed: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = parsed.get(k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn first_line(text: &str) -> Option<String> {
    for line in text.trim().lines() {
        let compact: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            return Some(compact);
        }
    }
    None
}

fn shell_headline(command: &str) -> Option<String> {
    let first = first_line(command);
    let mut cur = command.trim_start();
    // Strip leading `cd <dir> &&` / `cd <dir>;` / `export VAR=... &&`
    loop {
        let next = if let Some(rest) = cur.strip_prefix("cd ") {
            rest.find("&&")
                .map(|p| &rest[p + 2..])
                .or_else(|| rest.find(';').map(|p| &rest[p + 1..]))
        } else if let Some(rest) = cur.strip_prefix("export ") {
            rest.find("&&")
                .map(|p| &rest[p + 2..])
                .or_else(|| rest.find(';').map(|p| &rest[p + 1..]))
        } else {
            None
        };
        match next {
            Some(rem) => cur = rem.trim_start(),
            None => break,
        }
    }
    let line = first_line(cur)?;
    if line.starts_with('#') || line.trim_end_matches(['\\', ' ', '\t']).is_empty() {
        return first;
    }
    let cleaned = line.trim_end_matches([' ', '\t', '\\']).trim();
    if cleaned.is_empty() {
        first
    } else {
        Some(cleaned.to_string())
    }
}

fn extract_patch_files(patch: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in patch.lines() {
        for pref in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
            if let Some(rest) = line.strip_prefix(pref) {
                let p = rest.trim().to_string();
                if !p.is_empty() && seen.insert(p.clone()) {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn files_summary(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let first = path_tail(&paths[0]);
    let extra = paths.len() - 1;
    if extra == 0 {
        Some(first)
    } else {
        Some(format!(
            "{first} + {extra} {}",
            if extra == 1 { "file" } else { "files" }
        ))
    }
}

const PATH_KEYS: &[&str] = &[
    "file_path",
    "path",
    "filePath",
    "Path",
    "AbsolutePath",
    "DirectoryPath",
    "target_file",
    "notebook_path",
];
const PATTERN_KEYS: &[&str] = &[
    "pattern",
    "query",
    "Query",
    "glob",
    "glob_pattern",
    "Pattern",
];
const WEB_KEYS: &[&str] = &["query", "url", "Url", "Query"];

fn patch_source(tool_input: Option<&Value>, parsed: Option<&Map<String, Value>>) -> Option<String> {
    if let Some(map) = parsed {
        for key in ["patch", "input"] {
            if let Some(s) = map.get(key).and_then(Value::as_str) {
                if s.contains("*** Begin Patch") {
                    return Some(s.to_string());
                }
            }
        }
        return None;
    }
    if let Some(Value::String(s)) = tool_input {
        if s.contains("*** Begin Patch") {
            return Some(s.clone());
        }
    }
    None
}

pub fn extract_derived_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    task_summaries: Option<&HashMap<String, String>>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((action, task)) = manage_task_call(Some(name), tool_input_json) {
        if action == "list" {
            return Some("List background tasks".to_string());
        }
        let task_name = task?;
        let (v_sum, v_raw) = match action.as_str() {
            "kill" => ("Stop", "Stop"),
            "status" => ("Check", "Check"),
            "send_input" => ("Send input", "Send input to"),
            _ => return None,
        };
        if let Some(sum) = task_summaries
            .and_then(|m| m.get(&task_name))
            .and_then(|s| compact_str(Some(s), INTENT_CHARS))
        {
            return compact_str(Some(&format!("{v_sum}: {sum}")), INTENT_CHARS);
        }
        return Some(format!("{v_raw} {task_name}"));
    }

    let parsed = input_object(tool_input_json);
    if let Some(patch) = patch_source(tool_input_json, parsed.as_ref()) {
        let files = extract_patch_files(&patch);
        return Some(files_summary(&files).unwrap_or_else(|| "Applied patch".to_string()));
    }
    let map = parsed?;
    let label = lookup_tool_meta(tool_rules(), name).map(|m| m.label.as_str());
    let lower = name.to_ascii_lowercase();

    match label {
        Some("Read" | "Edit" | "Write" | "Notebook") => {
            if let Some(p) = first_text_key(&map, PATH_KEYS) {
                return Some(path_tail(&p));
            }
            for k in ["paths", "file_paths"] {
                if let Some(arr) = map.get(k).and_then(Value::as_array) {
                    let paths: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if let Some(sum) = files_summary(&paths) {
                        return Some(sum);
                    }
                }
            }
            return None;
        }
        Some("Search" | "List") => {
            if let Some(pat) = first_text_key(&map, PATTERN_KEYS) {
                return compact_str(Some(&pat), INTENT_CHARS);
            }
            return first_text_key(&map, PATH_KEYS).map(|p| path_tail(&p));
        }
        Some("Fetch" | "Web search") => {
            return first_text_key(&map, WEB_KEYS)
                .and_then(|s| compact_str(Some(&s), INTENT_CHARS));
        }
        Some("Shell") => {
            let cmd = shell_command_from_input(&map)?;
            let line = shell_headline(&cmd)?;
            return Some(line.chars().take(INTENT_CHARS).collect());
        }
        Some("Agent") => {
            let prompt = first_text_key(&map, &["prompt", "Prompt", "message", "task"])?;
            let line = first_line(&prompt)?;
            return Some(line.chars().take(INTENT_CHARS).collect());
        }
        Some("Wait" | "Ask") => return None,
        _ => {}
    }

    if lower == "subagent" {
        if let Some(prompt) = first_text_key(&map, &["prompt", "Prompt", "message", "task"]) {
            if let Some(line) = first_line(&prompt) {
                return Some(line.chars().take(INTENT_CHARS).collect());
            }
        }
    }

    if let Some(p) = first_text_key(&map, PATH_KEYS) {
        return Some(path_tail(&p));
    }
    for k in ["command", "cmd", "pattern", "query", "url", "prompt", "key"] {
        if let Some(s) = map.get(k).and_then(Value::as_str) {
            if let Some(line) = first_line(s) {
                return Some(line.chars().take(INTENT_CHARS).collect());
            }
        }
    }
    None
}

pub fn extract_tool_target(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
) -> Option<String> {
    let name = tool_name?.trim();
    if name.is_empty() {
        return None;
    }
    if let Some((_, task)) = manage_task_call(Some(name), tool_input_json) {
        return task;
    }
    let parsed = input_object(tool_input_json);
    if let Some(patch) = patch_source(tool_input_json, parsed.as_ref()) {
        let files = extract_patch_files(&patch);
        let joined = files.join(", ");
        return if joined.is_empty() {
            None
        } else {
            Some(joined.chars().take(TARGET_CHARS).collect())
        };
    }
    let map = parsed?;
    let label = lookup_tool_meta(tool_rules(), name).map(|m| m.label.as_str());
    if label == Some("Shell") {
        let cmd = shell_command_from_input(&map)?;
        let trimmed = cmd.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(TARGET_CHARS).collect())
        };
    }
    let order: &[&str] = match label {
        Some("Search" | "List") => &[
            "pattern",
            "query",
            "Query",
            "glob",
            "glob_pattern",
            "Pattern",
            "file_path",
            "path",
            "filePath",
            "Path",
            "AbsolutePath",
            "DirectoryPath",
        ],
        Some("Fetch" | "Web search") => &["url", "Url", "query", "Query"],
        _ => &[
            "file_path",
            "path",
            "filePath",
            "Path",
            "AbsolutePath",
            "DirectoryPath",
            "target_file",
            "notebook_path",
            "command",
            "cmd",
            "CommandLine",
            "pattern",
            "url",
            "query",
        ],
    };
    first_text_key(&map, order).map(|s| s.chars().take(TARGET_CHARS).collect())
}

#[derive(Debug, Clone, Default)]
pub struct CallText {
    pub tool_intent: Option<String>,
    pub tool_intent_source: Option<String>,
    pub tool_target: Option<String>,
}

pub fn resolve_tool_intent(
    tool_name: Option<&str>,
    tool_input_json: Option<&Value>,
    provider_intents: &[Option<&str>],
    task_summaries: Option<&HashMap<String, String>>,
) -> (Option<String>, Option<String>) {
    if tool_name.is_none_or(|s| s.is_empty()) {
        return (None, None);
    }
    for &pi in provider_intents {
        if let Some(c) = compact_str(pi, INTENT_CHARS) {
            return (Some(c), Some("authored".to_string()));
        }
    }
    if let Some(authored) = extract_authored_tool_intent(tool_name, tool_input_json) {
        return (Some(authored), Some("authored".to_string()));
    }
    if let Some(derived) = extract_derived_tool_intent(tool_name, tool_input_json, task_summaries) {
        return (Some(derived), Some("derived".to_string()));
    }
    (None, None)
}

pub fn resolve_call_text(
    presentation: Option<&Value>,
    provider_intents: &[Option<&str>],
    task_summaries: Option<&HashMap<String, String>>,
) -> CallText {
    let Some(pres) = presentation.and_then(Value::as_object) else {
        return CallText::default();
    };
    let name = pres.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_input = pres.get("tool_input_json");
    let children = pres.get("children").and_then(Value::as_array);
    let recedes = pres
        .get("wrapper_recedes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(ch_arr) = children {
        if !ch_arr.is_empty() && !recedes {
            let mut parts = Vec::new();
            let mut targets = Vec::new();
            for ch in ch_arr {
                let cn = ch.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let ci = ch.get("tool_input_json");
                let (intent, _) = resolve_tool_intent(Some(cn), ci, &[], None);
                parts.push(intent.unwrap_or_else(|| {
                    ch.get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(if cn.is_empty() { "tool" } else { cn })
                        .to_string()
                }));
                if let Some(t) = extract_tool_target(Some(cn), ci) {
                    targets.push(t);
                }
            }
            let (intent, source) = resolve_tool_intent(Some(name), None, provider_intents, None);
            let joined_targets = targets.join("\n");
            return CallText {
                tool_intent: intent.or_else(|| compact_str(Some(&parts.join(" · ")), INTENT_CHARS)),
                tool_intent_source: source.or_else(|| Some("derived".to_string())),
                tool_target: if joined_targets.is_empty() {
                    None
                } else {
                    Some(joined_targets.chars().take(TARGET_CHARS).collect())
                },
            };
        }
    }
    let (intent, source) =
        resolve_tool_intent(Some(name), tool_input, provider_intents, task_summaries);
    CallText {
        tool_intent: intent,
        tool_intent_source: source,
        tool_target: extract_tool_target(Some(name), tool_input),
    }
}

// ---------------------------------------------------------------------------
// Semantic inclusion, row dedup/branching, pagination (`agents_storage_v2.py`)
// ---------------------------------------------------------------------------

pub fn semantic_event_included(
    role: &str,
    interaction_kind: Option<&str>,
    include_reasoning: bool,
) -> bool {
    match interaction_kind {
        Some("provider_notification" | "compaction_boundary") => return false,
        Some("provider_reasoning") => return include_reasoning,
        Some("provider_system") if matches!(role, "user" | "system") => return false,
        Some("local_control" | "local_control_output" | "conversation_boundary") => return false,
        _ => {}
    }
    true
}

pub fn is_tool_start(item: Option<&Value>) -> bool {
    item.and_then(|v| v.get("kind")).and_then(Value::as_str) == Some("tool_start")
}

fn superseded_tool_start_ids(events: &[Value]) -> HashSet<String> {
    let mut completed_ids: HashSet<&str> = HashSet::new();
    for ev in events {
        if !is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                if ev.get("tool_name").is_some() {
                    completed_ids.insert(tcid);
                }
            }
        }
    }
    let mut out = HashSet::new();
    for ev in events {
        if is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                if completed_ids.contains(tcid) {
                    if let Some(eid) = ev.get("event_id").and_then(Value::as_str) {
                        out.insert(eid.to_string());
                    }
                }
            }
        }
    }
    out
}

fn running_tool_start_call_ids(events: &[Value]) -> HashSet<String> {
    let mut active = HashSet::new();
    for ev in events {
        let role = ev.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                active.remove(tcid);
            }
        } else if is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                active.insert(tcid.to_string());
            }
        } else if role == "user" || (role == "assistant" && ev.get("tool_name").is_none()) {
            active.clear();
        }
    }
    active
}

pub fn served_event_id(event: &Value) -> String {
    event
        .get("served_id")
        .or_else(|| event.get("event_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn render_record_order_key(spec: &RenderObjectSpec, rec: &RenderRecord) -> OrderKey {
    (
        rec.order_time_us,
        spec.machine_id.clone(),
        spec.provider.clone(),
        spec.opaque_source_id.clone(),
        spec.source_epoch.to_string(),
        rec.source_position as i64,
        rec.event_subordinal as i64,
    )
}

#[derive(Debug, Clone)]
pub struct RenderPageResult {
    pub session_id: String,
    pub generation_id: String,
    pub branch_mode: String,
    pub events: Vec<Value>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total: usize,
    pub abandoned_events: usize,
}

/// Pure pagination + branch filtering + deduplication over decoded render objects.
pub fn project_render_events_page<T: std::borrow::Borrow<DecodedRenderObject>>(
    session_id: Uuid,
    generation_id: Uuid,
    decoded_objects: &[T],
    anchor: &str,
    branch_mode: &str,
    cursor: Option<&RenderDetailCursor>,
    limit: usize,
    catalog_total: usize,
    catalog_abandoned: usize,
    first_order_key: Option<&Value>,
    more_objects_unloaded: bool,
) -> RenderPageResult {
    let primary = first_order_key.and_then(primary_source);
    let cursor_key = cursor.map(RenderDetailCursor::order_key);
    let mut claude_gen = false;
    let mut claude_branch_records: Vec<(OrderKey, String, Option<String>, Option<String>)> =
        Vec::new();
    let mut claude_semantic_ids: HashSet<String> = HashSet::new();
    let mut primary_seen: HashSet<(String, i64)> = HashSet::new();
    let mut ordered: Vec<(OrderKey, Value)> = Vec::new();

    for decoded in decoded_objects {
        let spec = &decoded.borrow().spec;
        claude_gen = claude_gen || infers_branches_from_parent_links(Some(&spec.provider));
        for rec in &spec.records {
            let key = render_record_order_key(spec, rec);
            let served_id = served_row_id(
                &rec.event_id,
                &spec.machine_id,
                &spec.opaque_source_id,
                primary.as_ref(),
            );
            if served_id == rec.event_id {
                primary_seen.insert((rec.event_id.clone(), rec.order_time_us));
            }
            if claude_gen && rec.role == "user" {
                claude_branch_records.push((
                    key.clone(),
                    rec.event_id.clone(),
                    rec.parent_uuid.clone(),
                    rec.branch_kind.clone(),
                ));
            }
            let ik = rec.interaction_kind.as_deref();
            let is_surface_sys =
                matches!(ik, Some("provider_notification" | "compaction_boundary"));
            if !is_surface_sys && !semantic_event_included(&rec.role, ik, true) {
                continue;
            }
            if claude_gen {
                claude_semantic_ids.insert(rec.event_id.clone());
            }
            if branch_mode == "head" && rec.branch_kind.as_deref() == Some("abandoned") {
                continue;
            }
            let in_window = match (anchor, &cursor_key) {
                ("start", Some(ck)) => &key > ck,
                ("tail", Some(ck)) => &key < ck,
                _ => true,
            };
            if !in_window {
                continue;
            }

            let cur_obj = RenderDetailCursor {
                session_id,
                render_generation: generation_id,
                order_time_us: rec.order_time_us,
                machine_id: spec.machine_id.clone(),
                provider: spec.provider.clone(),
                opaque_source_id: spec.opaque_source_id.clone(),
                source_epoch: spec.source_epoch,
                source_position: rec.source_position,
                event_subordinal: rec.event_subordinal,
                event_tag: Some(render_event_tag(&rec.event_id)),
            };
            let cursor_tok = render_detail_cursor_token(&cur_obj).unwrap_or_default();
            let role = if ik == Some("provider_notification") {
                "system"
            } else {
                rec.role.as_str()
            };
            let wire = json!({
                "event_id": rec.event_id,
                "served_id": served_id,
                "cursor": cursor_tok,
                "timestamp": format_timestamp_us(rec.order_time_us),
                "role": role,
                "content_text": rec.content_text,
                "interaction_kind": rec.interaction_kind,
                "item": rec.item,
                "tool_name": rec.tool_name,
                "tool_input_json": rec.tool_input_json,
                "tool_output_text": rec.tool_output_text,
                "tool_call_id": rec.tool_call_id,
                "thread_id": rec.thread_id,
                "branch_kind": rec.branch_kind,
                "raw_locator": {
                    "source_envelope_id": spec.source_envelope_id,
                    "raw_record_ordinal": rec.raw_record_ordinal,
                    "source_position": rec.source_position,
                    "event_subordinal": rec.event_subordinal,
                },
            });
            ordered.push((key, wire));
        }
    }

    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    // Infer abandoned sibling branches for Claude
    let mut abandoned_events = catalog_abandoned;
    if claude_gen {
        let superseded = superseded_user_event_ids(
            claude_branch_records
                .iter()
                .map(|(k, eid, parent, _)| (k, eid.as_str(), parent.as_deref())),
        );
        let explicit: HashSet<&str> = claude_branch_records
            .iter()
            .filter(|(_, _, _, bk)| bk.as_deref() == Some("abandoned"))
            .map(|(_, eid, _, _)| eid.as_str())
            .collect();
        let newly_abandoned = superseded
            .iter()
            .filter(|eid| claude_semantic_ids.contains(*eid) && !explicit.contains(eid.as_str()))
            .count();
        abandoned_events += newly_abandoned;
        for (_, wire) in &mut ordered {
            if let Some(eid) = wire.get("event_id").and_then(Value::as_str) {
                if superseded.contains(eid) {
                    if let Some(obj) = wire.as_object_mut() {
                        obj.insert("branch_kind".into(), json!("abandoned"));
                    }
                }
            }
        }
        if branch_mode == "head" {
            ordered.retain(|(_, wire)| {
                wire.get("event_id")
                    .and_then(Value::as_str)
                    .is_none_or(|eid| !superseded.contains(eid))
            });
        }
    }

    // Drop copies of primary rows (same event_id + order_time_us from a secondary source)
    ordered.retain(|(key, wire)| {
        let eid = wire.get("event_id").and_then(Value::as_str).unwrap_or("");
        let sid = wire.get("served_id").and_then(Value::as_str).unwrap_or("");
        if sid != eid && primary_seen.contains(&(eid.to_string(), key.0)) {
            return false;
        }
        true
    });

    // Drop superseded tool_start rows
    let raw_wires: Vec<Value> = ordered.iter().map(|(_, w)| w.clone()).collect();
    let sup_starts = superseded_tool_start_ids(&raw_wires);
    if !sup_starts.is_empty() {
        ordered.retain(|(_, wire)| {
            wire.get("event_id")
                .and_then(Value::as_str)
                .is_none_or(|eid| !sup_starts.contains(eid))
        });
    }

    // Disambiguate repeated served_ids
    let mut seen_ids: HashMap<String, usize> = HashMap::new();
    for (_, wire) in &mut ordered {
        let base_id = served_event_id(wire);
        let count = seen_ids.entry(base_id.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            if let Some(obj) = wire.as_object_mut() {
                obj.insert(
                    "served_id".into(),
                    json!(format!("{base_id}~{}", *count - 1)),
                );
            }
        }
    }

    let total_kept = ordered.len();
    let has_more = total_kept > limit || more_objects_unloaded;
    let slice: Vec<Value> = if anchor == "start" {
        ordered.into_iter().take(limit).map(|(_, w)| w).collect()
    } else {
        let start = total_kept.saturating_sub(limit);
        ordered.into_iter().skip(start).map(|(_, w)| w).collect()
    };

    let next_cursor = if has_more {
        if anchor == "start" {
            slice
                .last()
                .and_then(|e| e.get("cursor"))
                .and_then(Value::as_str)
                .map(String::from)
        } else {
            slice
                .first()
                .and_then(|e| e.get("cursor"))
                .and_then(Value::as_str)
                .map(String::from)
        }
    } else {
        None
    };

    let total = if branch_mode == "head" {
        catalog_total.saturating_sub(abandoned_events)
    } else {
        catalog_total
    };

    RenderPageResult {
        session_id: session_id.to_string(),
        generation_id: generation_id.to_string(),
        branch_mode: branch_mode.to_string(),
        events: slice,
        next_cursor,
        has_more,
        total,
        abandoned_events,
    }
}

// ---------------------------------------------------------------------------
// Workspace event projection (`storage_v2_workspace.py`)
// ---------------------------------------------------------------------------

fn parse_iso_utc(val: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = val?.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn index_facts_by_pos(facts: &[Value]) -> HashMap<i64, HashMap<String, Value>> {
    let mut out: HashMap<i64, HashMap<String, Value>> = HashMap::new();
    for fact in facts {
        let Some(pos) = fact.get("source_position").and_then(Value::as_i64) else {
            continue;
        };
        let Some(kind) = fact.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_payload) = fact.get("payload") else {
            continue;
        };
        let parsed_payload = if raw_payload.is_object() {
            Some(raw_payload.clone())
        } else if let Some(s) = raw_payload.as_str() {
            serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_object)
        } else {
            None
        };
        if let Some(payload) = parsed_payload {
            out.entry(pos)
                .or_default()
                .insert(kind.to_string(), payload);
        }
    }
    out
}

fn fact_payload_obj(fact: &Value) -> Option<Map<String, Value>> {
    let raw = fact.get("payload")?;
    if let Some(obj) = raw.as_object() {
        Some(obj.clone())
    } else if let Some(s) = raw.as_str() {
        serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
    } else {
        None
    }
}

fn task_notification_entries(payload: &Map<String, Value>) -> Vec<Map<String, Value>> {
    let mut entries = vec![payload.clone()];
    if let Some(extra) = payload.get("additional_items").and_then(Value::as_array) {
        let source = payload.get("source").cloned();
        for item in extra {
            if let Some(obj) = item.as_object() {
                let mut entry = obj.clone();
                if let Some(ref src) = source {
                    entry
                        .entry("source".to_string())
                        .or_insert_with(|| src.clone());
                }
                entries.push(entry);
            }
        }
    }
    entries
}

fn is_terminal_task_status(status: &str) -> bool {
    matches!(
        status,
        "completed"
            | "fired"
            | "failed"
            | "timed_out"
            | "cancelled"
            | "canceled"
            | "killed"
            | "stopped"
            | "aborted"
    )
}

fn counted_delegation_kinds(kinds: &BTreeMap<String, i64>) -> Vec<String> {
    let mut parts = Vec::new();
    for (kind, noun) in [
        ("subagent", "agent"),
        ("shell", "command"),
        ("timer", "timer"),
        ("other", "task"),
    ] {
        let count: i64 = match kind {
            "subagent" => {
                kinds.get("subagent").copied().unwrap_or(0)
                    + kinds.get("agent").copied().unwrap_or(0)
            }
            "other" => kinds
                .iter()
                .filter(|(name, _)| {
                    !matches!(name.as_str(), "subagent" | "agent" | "shell" | "timer")
                })
                .map(|(_, &c)| c)
                .sum(),
            _ => kinds.get(kind).copied().unwrap_or(0),
        };
        if count > 0 {
            let suffix = if count == 1 { "" } else { "s" };
            parts.push(format!("{count} {noun}{suffix}"));
        }
    }
    parts
}

fn build_pending_background_value(
    sealed: Option<&(BTreeMap<String, i64>, Vec<String>)>,
    provider_agents: Option<i64>,
) -> Option<Value> {
    let (original, details) = match sealed {
        Some((k, d)) => (k.clone(), d.clone()),
        None => (BTreeMap::new(), Vec::new()),
    };
    let mut kinds = original.clone();
    if let Some(agents) = provider_agents {
        kinds.remove("subagent");
        if agents > 0 {
            kinds.insert("subagent".to_string(), agents);
        }
    }
    let count: i64 = kinds.values().copied().sum();
    if count <= 0 {
        return None;
    }
    let summary = counted_delegation_kinds(&kinds).join(" and ");
    let mut obj = Map::new();
    obj.insert("count".to_string(), json!(count));
    obj.insert("kinds".to_string(), json!(kinds));
    obj.insert("summary".to_string(), json!(summary));
    if !details.is_empty() && kinds == original {
        obj.insert("details".to_string(), json!(details));
    }
    Some(Value::Object(obj))
}

fn sealed_pending_by_position(
    facts: &[Value],
) -> HashMap<(Option<String>, Option<i64>), (BTreeMap<String, i64>, Vec<String>)> {
    let mut notices: HashMap<(Option<String>, String, String), (i64, Map<String, Value>, String)> =
        HashMap::new();
    for fact in facts {
        if fact.get("kind").and_then(Value::as_str) != Some("delegation.task_notification") {
            continue;
        }
        let Some(pos) = fact.get("source_position").and_then(Value::as_i64) else {
            continue;
        };
        let epoch = fact
            .get("source_epoch")
            .and_then(Value::as_str)
            .map(String::from);
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        for notice in task_notification_entries(&payload) {
            let status = notice
                .get("status")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !is_terminal_task_status(&status) {
                continue;
            }
            let tid = notice
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let tuid = notice
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ident = (epoch.clone(), tid, tuid);
            match notices.get(&ident) {
                Some((prev_pos, _, _)) if pos >= *prev_pos => {}
                _ => {
                    notices.insert(ident, (pos, notice, status));
                }
            }
        }
    }

    let mut timeline: Vec<&Value> = facts
        .iter()
        .filter(|f| {
            matches!(
                f.get("kind").and_then(Value::as_str),
                Some("turn.pending_background" | "delegation.background")
            )
        })
        .collect();
    timeline.sort_by_key(|f| {
        f.get("source_position")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });

    let mut sealed: HashMap<(Option<String>, Option<i64>), (BTreeMap<String, i64>, Vec<String>)> =
        HashMap::new();
    let mut starts: HashMap<(Option<String>, String), Map<String, Value>> = HashMap::new();

    for fact in timeline {
        let epoch = fact
            .get("source_epoch")
            .and_then(Value::as_str)
            .map(String::from);
        let pos = fact.get("source_position").and_then(Value::as_i64);
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        if fact.get("kind").and_then(Value::as_str) == Some("delegation.background") {
            let tid = payload
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            starts.insert((epoch, tid), payload);
            continue;
        }
        if let (Some(tasks), Some(p)) = (payload.get("open").and_then(Value::as_object), pos) {
            let mut counts: BTreeMap<String, i64> = BTreeMap::new();
            let mut details = Vec::new();
            for (tid, kind_val) in tasks {
                let kind_str = kind_val.as_str().unwrap_or("other");
                let start = starts.get(&(epoch.clone(), tid.clone()));
                let call = start
                    .and_then(|s| s.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = start
                    .and_then(|s| s.get("summary"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(tid.as_str());
                let terminal = notices.get(&(epoch.clone(), tid.clone(), call));
                if let Some((tpos, _, _)) = terminal {
                    if *tpos < p {
                        continue;
                    }
                }
                *counts.entry(kind_str.to_string()).or_insert(0) += 1;
                if let Some((_, notice, status)) = terminal {
                    let label = notice
                        .get("stream_label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    let mut st_pretty = status.replace('_', " ");
                    if let Some(first) = st_pretty.get_mut(0..1) {
                        first.make_ascii_uppercase();
                    }
                    details.push(format!("{st_pretty} · {label}"));
                } else {
                    details.push(format!("{name} · No outcome recorded"));
                }
            }
            sealed.insert((epoch, pos), (counts, details));
        } else if let Some(kinds_obj) = payload.get("kinds").and_then(Value::as_object) {
            let mut counts: BTreeMap<String, i64> = BTreeMap::new();
            for (k, v) in kinds_obj {
                if let Some(c) = v.as_i64().filter(|&n| n > 0) {
                    counts.insert(k.clone(), c);
                }
            }
            sealed.insert((epoch, pos), (counts, Vec::new()));
        }
    }
    sealed
}

const COMPACTION_COUNT_FIELDS: &[&str] = &[
    "pre_tokens",
    "post_tokens",
    "summary_tokens",
    "tokens_saved",
    "duration_ms",
];

fn served_compaction(
    event: &Value,
    event_id: &str,
    fact: Option<&Value>,
    provider: &str,
) -> Option<Value> {
    if let Some(native) = event.pointer("/item/compaction").and_then(Value::as_object) {
        let key = native.get("key")?.as_str()?;
        let part = native.get("part")?;
        let mut served = Map::new();
        served.insert("key".into(), json!(key));
        served.insert("part".into(), part.clone());
        served.insert(
            "kind".into(),
            native.get("kind").cloned().unwrap_or_else(|| json!("full")),
        );
        served.insert(
            "derived".into(),
            native
                .get("derived")
                .and_then(Value::as_array)
                .map(|a| Value::Array(a.clone()))
                .unwrap_or_else(|| json!([])),
        );
        for field in COMPACTION_COUNT_FIELDS {
            if let Some(n) = native
                .get(*field)
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n >= 0)
            {
                served.insert((*field).into(), json!(n));
            }
        }
        for field in ["trigger", "summary"] {
            if let Some(s) = native.get(field).and_then(Value::as_str) {
                served.insert(field.into(), json!(s));
            }
        }
        if let Some(covers) = native
            .get("covers")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            served.insert("covers".into(), Value::Array(covers.clone()));
        }
        return Some(Value::Object(served));
    }

    if event.get("interaction_kind").and_then(Value::as_str) != Some("compaction_boundary") {
        return None;
    }

    let text = event
        .get("content_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let lower = text.to_ascii_lowercase();
    let mut served = Map::new();
    served.insert("key".into(), json!(format!("legacy:{event_id}")));
    served.insert("kind".into(), json!("full"));
    served.insert("derived".into(), json!([]));
    served.insert("legacy".into(), json!(true));

    let is_legacy_marker = lower.starts_with("conversation compacted")
        || lower.starts_with("context compacted")
        || lower.starts_with("context microcompacted")
        || lower.starts_with("microcompacted");

    if is_legacy_marker {
        served.insert("part".into(), json!("marker"));
        if lower.contains("micro") {
            served.insert("kind".into(), json!("micro"));
        }
        if let (Some(lb), Some(rb)) = (text.find('['), text.rfind(']')) {
            if rb > lb {
                for pair in text[lb + 1..rb].split_whitespace() {
                    if let Some((name, val)) = pair.split_once('=') {
                        if name == "trigger" && !val.is_empty() {
                            served.insert("trigger".into(), json!(val.to_ascii_lowercase()));
                        } else if let Ok(n) = val.parse::<i64>() {
                            let target = match name {
                                "pre_tokens" => Some("pre_tokens"),
                                "tokens_saved" | "tokensSaved" => Some("tokens_saved"),
                                "duration_ms" => Some("duration_ms"),
                                _ => None,
                            };
                            if let Some(f) = target {
                                served.insert(f.into(), json!(n));
                            }
                        }
                    }
                }
            }
        }
    } else if !text.is_empty()
        && (provider != "claude" || text.contains('\n') || text.chars().count() >= 200)
    {
        served.insert("part".into(), json!("whole"));
        served.insert("summary".into(), json!("text"));
    } else if fact.is_some() || provider != "claude" {
        served.insert("part".into(), json!("marker"));
    } else {
        return None;
    }

    if let Some(fobj) = fact.and_then(Value::as_object) {
        for field in COMPACTION_COUNT_FIELDS {
            if let Some(n) = fobj
                .get(*field)
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n >= 0)
            {
                served.insert((*field).into(), json!(n));
            }
        }
        if matches!(provider, "antigravity" | "opencode") {
            if let Some(post) = served.remove("post_tokens") {
                served.insert("summary_tokens".into(), post);
            }
            if served.contains_key("pre_tokens") {
                served.insert("derived".into(), json!(["pre_tokens"]));
            }
        }
        if let Some(t) = fobj
            .get("trigger")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            served.insert("trigger".into(), json!(t.to_ascii_lowercase()));
        }
        if fobj.get("boundary_kind").and_then(Value::as_str) == Some("microcompact") {
            served.insert("kind".into(), json!("micro"));
        }
    }
    Some(Value::Object(served))
}

fn assign_legacy_compaction_keys(items: &mut [Value]) {
    let mut prev_marker_key: Option<String> = None;
    for item in items.iter_mut() {
        let Some(ev) = item.get_mut("event").and_then(Value::as_object_mut) else {
            continue;
        };
        let is_provider_sys =
            ev.get("interaction_kind").and_then(Value::as_str) == Some("provider_system");
        let Some(comp) = ev.get_mut("compaction").and_then(Value::as_object_mut) else {
            if !is_provider_sys {
                prev_marker_key = None;
            }
            continue;
        };
        let legacy = comp.get("legacy").and_then(Value::as_bool) == Some(true);
        let part = comp.get("part").and_then(Value::as_str).unwrap_or("");
        let kind = comp.get("kind").and_then(Value::as_str).unwrap_or("");
        if legacy && part == "whole" {
            if let Some(ref pkey) = prev_marker_key {
                comp.insert("key".into(), json!(pkey));
                comp.insert("part".into(), json!("summary"));
            }
            prev_marker_key = None;
        } else if legacy && part == "marker" && kind == "full" {
            prev_marker_key = comp.get("key").and_then(Value::as_str).map(String::from);
        } else {
            prev_marker_key = None;
        }
    }
}

fn format_api_error_text(payload: &Map<String, Value>) -> String {
    if let Some(headline) = payload.get("headline").and_then(Value::as_str) {
        let err = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return format!("{headline}: {err}");
    }
    let attempt = payload
        .get("retry_attempt")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let max_retries = payload
        .get("max_retries")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let err_text = payload
        .get("error")
        .or_else(|| payload.get("details"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Provider API error");
    if let (Some(a), Some(m)) = (attempt, max_retries) {
        format!("API error (retry {a}/{m}): {err_text}")
    } else {
        format!("API error: {err_text}")
    }
}

fn parse_waiting_bg_from_text(text: Option<&str>) -> Option<i64> {
    let s = text?.trim();
    let rest = s.strip_prefix("Waiting for ")?;
    let num_end = rest.find(' ')?;
    let count = rest[..num_end].parse::<i64>().ok()?;
    let tail = rest[num_end + 1..].trim();
    if tail == "background agent to finish" || tail == "background agents to finish" {
        Some(count)
    } else {
        None
    }
}

fn fact_tool_intent(
    pos_facts: &HashMap<String, Value>,
    tool_call_id: Option<&str>,
) -> Option<String> {
    let fact = pos_facts.get("tool.intent")?.as_object()?;
    if let Some(items) = fact.get("items").and_then(Value::as_array) {
        if let Some(tcid) = tool_call_id {
            for item in items {
                if item.get("tool_call_id").and_then(Value::as_str) == Some(tcid) {
                    if let Some(intent) = item
                        .get("intent")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(intent.to_string());
                    }
                }
            }
        } else if items.len() == 1 {
            if let Some(intent) = items[0]
                .get("intent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(intent.to_string());
            }
        }
    }
    if let Some(tcid) = tool_call_id {
        if let Some(ftcid) = fact.get("tool_call_id").and_then(Value::as_str) {
            if !ftcid.is_empty() && ftcid != tcid {
                return None;
            }
        }
    }
    fact.get("intent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub fn project_turn_ends_by_event(
    facts: &[Value],
    events: &[Value],
    page_is_tail: bool,
) -> HashMap<String, Value> {
    let sealed = sealed_pending_by_position(facts);
    let mut ordered_events: Vec<(DateTime<Utc>, String, String)> = events
        .iter()
        .filter_map(|ev| {
            let ts = parse_iso_utc(ev.get("timestamp"))?;
            let eid = served_event_id(ev);
            if eid.is_empty() {
                return None;
            }
            let role = ev
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some((ts, eid, role))
        })
        .collect();
    ordered_events.sort_by_key(|e| e.0);

    let mut relevant: Vec<(DateTime<Utc>, u8, i64, &Value)> = facts
        .iter()
        .filter_map(|f| {
            let kind = f.get("kind").and_then(Value::as_str)?;
            let order = match kind {
                "turn.duration" => 0,
                "turn.end" => 1,
                _ => return None,
            };
            let at = parse_iso_utc(f.get("at"))?;
            let pos = f
                .get("source_position")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some((at, order, pos, f))
        })
        .collect();
    relevant.sort_by_key(|r| (r.0, r.1, r.2));

    let mut out: HashMap<String, Value> = HashMap::new();
    for (fact_at, order, _, fact) in relevant {
        let before: Vec<_> = ordered_events.iter().filter(|e| e.0 <= fact_at).collect();
        if before.is_empty() || (before.len() == ordered_events.len() && !page_is_tail) {
            continue;
        }
        let mut anchor_id: Option<&str> = None;
        for (_, eid, role) in before.iter().rev() {
            if role == "user" {
                break;
            }
            if role != "system" {
                anchor_id = Some(eid.as_str());
                break;
            }
        }
        let Some(anchor) = anchor_id else {
            continue;
        };
        let Some(payload) = fact_payload_obj(fact) else {
            continue;
        };
        let fact_pos_key = (
            fact.get("source_epoch")
                .and_then(Value::as_str)
                .map(String::from),
            fact.get("source_position").and_then(Value::as_i64),
        );
        let outcome = match payload
            .get("outcome")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some(o @ ("aborted" | "interrupted" | "error")) => o.to_string(),
            _ => "completed".to_string(),
        };
        let existing = out
            .get(anchor)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if order == 0 {
            let Some(duration_ms) = payload.get("duration_ms").and_then(Value::as_i64) else {
                continue;
            };
            let msg_count = payload
                .get("message_count")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("message_count").and_then(Value::as_i64));
            let eff_outcome = match existing.get("outcome").and_then(Value::as_str) {
                Some(o @ ("aborted" | "interrupted" | "error")) => o.to_string(),
                _ => outcome,
            };
            let pending_bg_agents = payload
                .get("pending_background_agents")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .or_else(|| {
                    existing
                        .get("pending_background_agents")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                });
            let mut obj = Map::new();
            obj.insert("duration_ms".into(), json!(duration_ms));
            obj.insert("ended_at".into(), json!(fact_at.to_rfc3339()));
            obj.insert("message_count".into(), json!(msg_count));
            obj.insert("outcome".into(), json!(eff_outcome));
            if let Some(n) = pending_bg_agents {
                obj.insert("pending_background_agents".into(), json!(n));
            }
            for carry in ["stop_hook_continued", "stop_hook_summary", "source"] {
                if let Some(v) = existing.get(carry) {
                    obj.insert(carry.into(), v.clone());
                }
            }
            let sealed_entry = sealed.get(&fact_pos_key);
            if sealed_entry.is_none() && existing.contains_key("pending_background") {
                if let Some(prev_pb) = existing.get("pending_background") {
                    obj.insert("pending_background".into(), prev_pb.clone());
                }
            } else if let Some(pb) = build_pending_background_value(sealed_entry, pending_bg_agents)
            {
                obj.insert("pending_background".into(), pb);
            }
            out.insert(anchor.to_string(), Value::Object(obj));
        } else {
            let duration_ms = payload
                .get("duration_ms")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("duration_ms").and_then(Value::as_i64))
                .unwrap_or(0);
            let msg_count = payload
                .get("message_count")
                .and_then(Value::as_i64)
                .or_else(|| existing.get("message_count").and_then(Value::as_i64));
            let ended_at = existing
                .get("ended_at")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| fact_at.to_rfc3339());
            let mut obj = Map::new();
            obj.insert("duration_ms".into(), json!(duration_ms));
            obj.insert("ended_at".into(), json!(ended_at));
            obj.insert("message_count".into(), json!(msg_count));
            obj.insert("outcome".into(), json!(outcome));
            if let Some(v) = payload.get("stop_hook_continued").and_then(Value::as_bool) {
                obj.insert("stop_hook_continued".into(), json!(v));
            } else if let Some(v) = existing.get("stop_hook_continued") {
                obj.insert("stop_hook_continued".into(), v.clone());
            }
            let existing_pending_agents = existing
                .get("pending_background_agents")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&n| n > 0);
            if let Some(n) = existing_pending_agents {
                obj.insert("pending_background_agents".into(), json!(n));
            }
            if let Some(s) = payload
                .get("stop_hook_summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("stop_hook_summary".into(), json!(s));
            } else if let Some(v) = existing.get("stop_hook_summary") {
                obj.insert("stop_hook_summary".into(), v.clone());
            }
            if let Some(s) = payload
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("source".into(), json!(s));
            } else if let Some(v) = existing.get("source") {
                obj.insert("source".into(), v.clone());
            }
            let sealed_entry = sealed.get(&fact_pos_key);
            if sealed_entry.is_none() && existing.contains_key("pending_background") {
                if let Some(prev_pb) = existing.get("pending_background") {
                    obj.insert("pending_background".into(), prev_pb.clone());
                }
            } else if let Some(pb) =
                build_pending_background_value(sealed_entry, existing_pending_agents)
            {
                obj.insert("pending_background".into(), pb);
            }
            out.insert(anchor.to_string(), Value::Object(obj));
        }
    }
    out
}

pub fn project_page_items(
    session_id: Uuid,
    provider: Option<&str>,
    closed: bool,
    cursor_run_ended: bool,
    page: Option<&RenderPageResult>,
    anchor: &str,
    cursor: Option<&str>,
    facts: &[Value],
    media_refs: &[Value],
    machine_sleeps: &[(DateTime<Utc>, DateTime<Utc>)],
    machine_name: Option<&str>,
) -> (Vec<Value>, HashMap<String, Value>) {
    let empty_vec = Vec::new();
    let events = page.map(|p| p.events.as_slice()).unwrap_or(&empty_vec);
    let mut completed_tool_call_ids: HashSet<String> = events
        .iter()
        .filter(|e| e.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|e| {
            e.get("tool_call_id")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();
    let running_starts = running_tool_start_call_ids(events);
    for ev in events {
        if is_tool_start(ev.get("item")) {
            if let Some(tcid) = ev.get("tool_call_id").and_then(Value::as_str) {
                if !running_starts.contains(tcid) {
                    completed_tool_call_ids.insert(tcid.to_string());
                }
            }
        }
    }
    let tool_outcomes: HashMap<String, String> = events
        .iter()
        .filter(|e| e.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|e| {
            let tcid = e.get("tool_call_id").and_then(Value::as_str)?;
            let outcome = e.pointer("/item/outcome").and_then(Value::as_str)?;
            Some((tcid.to_string(), outcome.to_string()))
        })
        .collect();

    let total = page.map(|p| p.total).unwrap_or(0);
    let page_is_tail = (anchor == "tail" && cursor.is_none())
        || (page.is_some() && events.len() >= total)
        || (anchor == "start" && page.is_some_and(|p| !p.has_more));

    let turn_ends = project_turn_ends_by_event(facts, events, page_is_tail);
    let facts_by_pos = index_facts_by_pos(facts);

    // Media refs grouped by (envelope_id, source_position)
    let mut media_by_owner: HashMap<(String, i64), Vec<Value>> = HashMap::new();
    for mref in media_refs {
        let Some(env_id) = mref.get("envelope_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(ref_key) = mref.get("ref_key").and_then(Value::as_str) else {
            continue;
        };
        let Some(rest) = ref_key.strip_prefix("inline_data_url:") else {
            continue;
        };
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let Ok(pos) = parts[0].parse::<i64>() else {
            continue;
        };
        let hash = mref.get("media_hash").and_then(Value::as_str).unwrap_or("");
        let thumb = mref
            .get("thumb_hash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let state = if mref.get("media_state").and_then(Value::as_str) == Some("present") {
            "present"
        } else {
            "missing"
        };
        media_by_owner
            .entry((env_id.to_string(), pos))
            .or_default()
            .push(json!({
                "sha256": hash,
                "media_state": state,
                "mime_type": mref.get("mime_type"),
                "byte_size": mref.get("byte_size"),
                "blob_url": format!("/api/media/{hash}/blob"),
                "thumb_url": thumb.map(|h| format!("/api/media/{h}/blob")),
                "width": mref.get("width"),
                "height": mref.get("height"),
                "source_path": Value::Null,
                "source_offset": pos,
                "json_pointer": Value::Null,
                "original_kind": "inline_data_url",
            }));
    }

    let mut projected_with_ts: Vec<(DateTime<Utc>, usize, Value)> =
        Vec::with_capacity(events.len());
    let mut attached_api_error_positions: HashSet<i64> = HashSet::new();
    for (idx, event) in events.iter().enumerate() {
        let ev_id = served_event_id(event);
        let role = event.get("role").and_then(Value::as_str).unwrap_or("user");
        let raw_content = event.get("content_text").and_then(Value::as_str);
        let (content_text, input_origin) = if role == "user" {
            if let Some(txt) = raw_content {
                let (clean, img_count) = split_engine_suffixes(txt);
                let origin = if img_count > 0 {
                    Some(json!({
                        "authored_via": "longhouse",
                        "origin": "user",
                        "session_input_id": Value::Null,
                        "client_request_id": Value::Null,
                        "attachments": [],
                        "attachment_urls": [],
                        "attachment_count": img_count,
                    }))
                } else {
                    None
                };
                (Some(Value::String(clean)), origin)
            } else {
                (None, None)
            }
        } else {
            (event.get("content_text").cloned(), None)
        };

        let tool_call_id = event
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let tool_name = event.get("tool_name").and_then(Value::as_str);
        let item_facts = event.get("item").and_then(Value::as_object);
        let tool_call_state: Option<&str> = tool_name.map(|_| {
            let outcome = tool_call_id
                .and_then(|id| tool_outcomes.get(id).map(String::as_str))
                .or_else(|| {
                    if role == "tool" {
                        item_facts
                            .and_then(|m| m.get("outcome"))
                            .and_then(Value::as_str)
                    } else {
                        None
                    }
                });
            match outcome {
                Some("failed") => "failed",
                Some("background") => {
                    if closed {
                        "completed"
                    } else {
                        "running"
                    }
                }
                _ => {
                    if tool_call_id.is_some_and(|id| completed_tool_call_ids.contains(id))
                        || cursor_run_ended
                    {
                        "completed"
                    } else if closed {
                        "dropped"
                    } else {
                        "running"
                    }
                }
            }
        });

        let pos = event
            .pointer("/raw_locator/source_position")
            .and_then(Value::as_i64);
        let subordinal = event
            .pointer("/raw_locator/event_subordinal")
            .and_then(Value::as_i64);
        let pos_facts = pos.and_then(|p| facts_by_pos.get(&p));

        let presentation =
            project_tool_presentation(tool_name, event.get("tool_input_json"), provider);
        let call_text = if presentation.is_some() {
            let raw_item_intent = item_facts
                .and_then(|m| m.get("intent"))
                .and_then(Value::as_str);
            let fact_intent = tool_name
                .filter(|n| is_description_intent_tool(n))
                .and_then(|_| pos_facts.and_then(|pf| fact_tool_intent(pf, tool_call_id)));
            resolve_call_text(
                presentation.as_ref(),
                &[raw_item_intent, fact_intent.as_deref()],
                None,
            )
        } else {
            CallText::default()
        };

        let message_phase: Option<&str> = if role == "assistant" && tool_name.is_none() {
            let fact_phase = pos_facts
                .and_then(|pf| pf.get("message.phase"))
                .and_then(|v| v.get("phase"))
                .and_then(Value::as_str);
            match fact_phase {
                Some(p @ ("commentary" | "final_answer")) => Some(p),
                _ => match item_facts
                    .and_then(|m| m.get("phase"))
                    .and_then(Value::as_str)
                {
                    Some("commentary") => Some("commentary"),
                    Some("final") => Some("final_answer"),
                    _ => None,
                },
            }
        } else {
            None
        };

        let ik = event.get("interaction_kind").and_then(Value::as_str);
        let reasoning_withheld = ik == Some("provider_reasoning")
            && (item_facts
                .and_then(|m| m.get("visibility"))
                .and_then(Value::as_str)
                == Some("withheld")
                || raw_content == Some("Thinking:\n[Reasoning withheld]")
                || pos_facts
                    .and_then(|pf| pf.get("step.thinking"))
                    .is_some_and(|tf| {
                        tf.get("withheld").and_then(Value::as_bool) == Some(true)
                            && tf.get("chars").and_then(Value::as_i64).unwrap_or(0) == 0
                    }));

        let task_notification = if ik == Some("provider_notification") {
            pos_facts
                .and_then(|pf| pf.get("delegation.task_notification"))
                .cloned()
        } else {
            None
        };
        let waiting_bg = if ik == Some("provider_notification") {
            pos_facts
                .and_then(|pf| pf.get("delegation.waiting"))
                .and_then(|v| v.get("count"))
                .and_then(Value::as_i64)
                .or_else(|| parse_waiting_bg_from_text(raw_content))
        } else {
            None
        };

        let compaction = served_compaction(
            event,
            &ev_id,
            pos_facts.and_then(|pf| pf.get("context.compaction")),
            provider.unwrap_or(""),
        );
        let mut effective_ik = event
            .get("interaction_kind")
            .cloned()
            .unwrap_or(Value::Null);
        if ik == Some("compaction_boundary") && compaction.is_none() {
            effective_ik = json!("provider_system");
        }

        let api_error = if matches!(subordinal, Some(0) | None) {
            if let Some(err_val) = pos_facts.and_then(|pf| pf.get("step.api_error")).cloned() {
                if let Some(p) = pos {
                    attached_api_error_positions.insert(p);
                }
                Some(err_val)
            } else {
                None
            }
        } else {
            None
        };

        let ev_media = if subordinal == Some(0) {
            event
                .pointer("/raw_locator/source_envelope_id")
                .and_then(Value::as_str)
                .zip(pos)
                .and_then(|(eid, p)| media_by_owner.get(&(eid.to_string(), p)))
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let in_active = event.get("branch_kind").and_then(Value::as_str) != Some("abandoned");
        let ts_val = event.get("timestamp").cloned().unwrap_or(Value::Null);
        let item_clean = match event.get("item") {
            Some(Value::Object(m)) if m.contains_key("compaction") => {
                let mut c = m.clone();
                c.remove("compaction");
                Value::Object(c)
            }
            Some(v) => v.clone(),
            None => Value::Null,
        };

        let projected = json!({
            "kind": "event",
            "session_id": session_id.to_string(),
            "timestamp": ts_val,
            "event": {
                "id": ev_id,
                "cursor": event.get("cursor").cloned().unwrap_or(Value::Null),
                "role": role,
                "content_text": content_text.unwrap_or(Value::Null),
                "interaction_kind": effective_ik,
                "item": item_clean,
                "raw_content_text": Value::Null,
                "input_origin": input_origin.unwrap_or(Value::Null),
                "turn_end": turn_ends.get(&ev_id).cloned().unwrap_or(Value::Null),
                "tool_name": event.get("tool_name").cloned().unwrap_or(Value::Null),
                "tool_input_json": event.get("tool_input_json").cloned().unwrap_or(Value::Null),
                "tool_output_text": event.get("tool_output_text").cloned().unwrap_or(Value::Null),
                "tool_output_truncated": false,
                "tool_output_original_chars": Value::Null,
                "tool_call_id": tool_call_id,
                "tool_presentation": presentation.unwrap_or(Value::Null),
                "tool_intent": call_text.tool_intent,
                "tool_intent_source": call_text.tool_intent_source,
                "tool_target": call_text.tool_target,
                "message_phase": message_phase,
                "reasoning_withheld": reasoning_withheld,
                "task_notification": task_notification.unwrap_or(Value::Null),
                "waiting_background_agents": waiting_bg,
                "api_error": api_error.unwrap_or(Value::Null),
                "compaction": compaction.unwrap_or(Value::Null),
                "machine_sleep": Value::Null,
                "timestamp": event.get("timestamp").cloned().unwrap_or(Value::Null),
                "in_active_context": in_active,
                "branch_id": Value::Null,
                "is_head_branch": in_active,
                "event_origin": "durable",
                "provisional_state": Value::Null,
                "provisional_cursor": Value::Null,
                "provisional_complete": false,
                "reconciled_event_id": Value::Null,
                "tool_call_state": tool_call_state,
                "media_refs": ev_media,
            },
            "action": Value::Null,
            "continued_from_session_id": Value::Null,
            "continuation_kind": Value::Null,
            "origin_label": Value::Null,
            "parent_origin_label": Value::Null,
            "parent_continuation_kind": Value::Null,
            "branched_from_event_id": Value::Null,
        });

        let ev_ts = parse_iso_utc(event.get("timestamp")).unwrap_or(DateTime::UNIX_EPOCH);
        projected_with_ts.push((ev_ts, idx, projected));
    }

    // Splice unattached step.api_error facts that fall inside this page's time window
    if !projected_with_ts.is_empty() {
        let min_ts = projected_with_ts.iter().map(|e| e.0).min().unwrap();
        let max_ts = projected_with_ts.iter().map(|e| e.0).max().unwrap();
        for (fact_idx, fact) in facts.iter().enumerate() {
            if fact.get("kind").and_then(Value::as_str) != Some("step.api_error") {
                continue;
            }
            let Some(fact_at) = parse_iso_utc(fact.get("at")) else {
                continue;
            };
            let pos = fact.get("source_position").and_then(Value::as_i64);
            if let Some(p) = pos {
                if attached_api_error_positions.contains(&p) {
                    continue;
                }
            }
            let in_window = if page_is_tail {
                fact_at >= min_ts
            } else {
                fact_at >= min_ts && fact_at <= max_ts
            };
            if !in_window {
                continue;
            }
            let Some(payload) = fact_payload_obj(fact) else {
                continue;
            };
            let event_id = match pos {
                Some(p) => format!("api_error:{p}"),
                None => format!("api_error:idx:{fact_idx}"),
            };
            let iso_at = fact_at.to_rfc3339();
            let content = format_api_error_text(&payload);
            projected_with_ts.push((
                fact_at,
                events.len() + fact_idx,
                json!({
                    "kind": "event",
                    "session_id": session_id.to_string(),
                    "timestamp": iso_at,
                    "event": {
                        "id": event_id,
                        "cursor": Value::Null,
                        "role": "system",
                        "content_text": content,
                        "interaction_kind": "provider_notification",
                        "item": Value::Null,
                        "raw_content_text": Value::Null,
                        "input_origin": Value::Null,
                        "turn_end": Value::Null,
                        "tool_name": Value::Null,
                        "tool_input_json": Value::Null,
                        "tool_output_text": Value::Null,
                        "tool_output_truncated": false,
                        "tool_output_original_chars": Value::Null,
                        "tool_call_id": Value::Null,
                        "tool_presentation": Value::Null,
                        "tool_intent": Value::Null,
                        "tool_intent_source": Value::Null,
                        "tool_target": Value::Null,
                        "message_phase": Value::Null,
                        "reasoning_withheld": false,
                        "task_notification": Value::Null,
                        "waiting_background_agents": Value::Null,
                        "api_error": Value::Object(payload),
                        "compaction": Value::Null,
                        "machine_sleep": Value::Null,
                        "timestamp": iso_at,
                        "in_active_context": true,
                        "branch_id": Value::Null,
                        "is_head_branch": true,
                        "event_origin": "durable",
                        "provisional_state": Value::Null,
                        "provisional_cursor": Value::Null,
                        "provisional_complete": false,
                        "reconciled_event_id": Value::Null,
                        "tool_call_state": Value::Null,
                        "media_refs": [],
                    },
                    "action": Value::Null,
                    "continued_from_session_id": Value::Null,
                    "continuation_kind": Value::Null,
                    "origin_label": Value::Null,
                    "parent_origin_label": Value::Null,
                    "parent_continuation_kind": Value::Null,
                    "branched_from_event_id": Value::Null,
                }),
            ));
        }
    }

    // Splice machine sleep rows covering this page's window
    if !projected_with_ts.is_empty() && !machine_sleeps.is_empty() {
        let first_ts = projected_with_ts.iter().map(|e| e.0).min().unwrap();
        let last_ts = projected_with_ts.iter().map(|e| e.0).max().unwrap();
        let min_sleep = ChronoDuration::seconds(60);
        let recent_work = ChronoDuration::minutes(15);
        let err_after_wake = ChronoDuration::seconds(120);
        let name = machine_name.unwrap_or("The machine");

        for (slept_at, woke_at) in machine_sleeps {
            if *woke_at - *slept_at < min_sleep {
                continue;
            }
            let in_window = (*slept_at >= first_ts && *slept_at <= last_ts)
                || (page_is_tail && *slept_at > last_ts)
                || (*slept_at < first_ts && first_ts <= *woke_at + err_after_wake);
            if !in_window {
                continue;
            }
            let has_recent = projected_with_ts
                .iter()
                .any(|(ts, _, _)| *ts >= *slept_at - recent_work && *ts <= *woke_at);
            if !has_recent {
                continue;
            }
            let mins = (((*woke_at - *slept_at).num_seconds() as f64) / 60.0)
                .round()
                .max(1.0) as i64;
            let dur = if mins < 60 {
                format!("{mins} min")
            } else if mins % 60 == 0 {
                format!("{} h", mins / 60)
            } else {
                format!("{} h {} min", mins / 60, mins % 60)
            };
            let iso_slept = slept_at.to_rfc3339();
            projected_with_ts.push((
                *slept_at,
                events.len() + 1000,
                json!({
                    "kind": "event",
                    "session_id": session_id.to_string(),
                    "timestamp": iso_slept,
                    "event": {
                        "id": format!("sleep:{iso_slept}"),
                        "cursor": Value::Null,
                        "role": "system",
                        "content_text": format!("{name} was asleep for {dur}"),
                        "interaction_kind": "provider_notification",
                        "raw_content_text": Value::Null,
                        "input_origin": Value::Null,
                        "turn_end": Value::Null,
                        "tool_name": Value::Null,
                        "tool_input_json": Value::Null,
                        "tool_output_text": Value::Null,
                        "tool_output_truncated": false,
                        "tool_output_original_chars": Value::Null,
                        "tool_call_id": Value::Null,
                        "tool_presentation": Value::Null,
                        "tool_intent": Value::Null,
                        "tool_intent_source": Value::Null,
                        "message_phase": Value::Null,
                        "reasoning_withheld": false,
                        "task_notification": Value::Null,
                        "waiting_background_agents": Value::Null,
                        "api_error": Value::Null,
                        "machine_sleep": {
                            "machine": machine_name,
                            "slept_at": iso_slept,
                            "woke_at": woke_at.to_rfc3339(),
                        },
                        "timestamp": iso_slept,
                        "in_active_context": true,
                        "branch_id": Value::Null,
                        "is_head_branch": true,
                        "event_origin": "durable",
                        "provisional_state": Value::Null,
                        "provisional_cursor": Value::Null,
                        "provisional_complete": false,
                        "reconciled_event_id": Value::Null,
                        "tool_call_state": Value::Null,
                        "media_refs": [],
                    },
                    "action": Value::Null,
                    "continued_from_session_id": Value::Null,
                    "continuation_kind": Value::Null,
                    "origin_label": Value::Null,
                    "parent_origin_label": Value::Null,
                    "parent_continuation_kind": Value::Null,
                    "branched_from_event_id": Value::Null,
                }),
            ));
        }
    }

    if projected_with_ts.len() > events.len() {
        projected_with_ts.sort_by_key(|(ts, ord, _)| (*ts, *ord));
    }
    let mut items: Vec<Value> = projected_with_ts
        .into_iter()
        .map(|(_, _, item)| item)
        .collect();
    assign_legacy_compaction_keys(&mut items);
    (items, turn_ends)
}

pub fn build_projection_value(
    session_id: Uuid,
    branch_mode: &str,
    anchor: &str,
    cursor: Option<&str>,
    page: Option<&RenderPageResult>,
    items: Vec<Value>,
    root_session_id: &str,
    head_session_id: &str,
    transcript_revision: Option<i64>,
) -> Value {
    let total = page.map(|p| p.total).unwrap_or(0);
    let event_item_count = items
        .iter()
        .filter(|i| i.get("kind").and_then(Value::as_str) == Some("event"))
        .count();
    let page_offset = if anchor == "tail" && cursor.is_none() {
        total.saturating_sub(event_item_count)
    } else {
        0
    };
    json!({
        "root_session_id": root_session_id,
        "focus_session_id": session_id.to_string(),
        "head_session_id": head_session_id,
        "path_session_ids": [session_id.to_string()],
        "items": items,
        "total": total,
        "page_offset": page_offset,
        "branch_mode": branch_mode,
        "abandoned_events": page.map(|p| p.abandoned_events).unwrap_or(0),
        "generation_id": page.map(|p| p.generation_id.clone()),
        "next_cursor": page.and_then(|p| p.next_cursor.clone()),
        "has_more": page.is_some_and(|p| p.has_more),
        "transcript_revision": transcript_revision,
    })
}

// ---------------------------------------------------------------------------
// Lite transcript mode (`transcript_lite.py`)
// ---------------------------------------------------------------------------

fn split_output_wrapper(text: &str) -> Option<(Vec<&str>, String)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;
    let mut saw_meta = false;
    if idx < lines.len() && lines[idx].starts_with("Chunk ID: ") {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len()
        && lines[idx].starts_with("Wall time: ")
        && lines[idx].ends_with(" seconds")
    {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len() && lines[idx].starts_with("Process exited with code ") {
        saw_meta = true;
        idx += 1;
    }
    if idx < lines.len() && lines[idx].starts_with("Original token count: ") {
        saw_meta = true;
        idx += 1;
    }
    if !saw_meta || idx >= lines.len() || lines[idx] != "Output:" {
        return None;
    }
    Some((lines[..=idx].to_vec(), lines[idx + 1..].join("\n")))
}

fn bound_preview_text(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let joined = if lines.len() > PREVIEW_HEAD_LINES + PREVIEW_TAIL_LINES + 1 {
        let elided = lines.len() - PREVIEW_HEAD_LINES - PREVIEW_TAIL_LINES;
        let mut kept: Vec<String> = lines[..PREVIEW_HEAD_LINES]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        kept.push(format!("… {elided} more lines …"));
        kept.extend(
            lines[lines.len() - PREVIEW_TAIL_LINES..]
                .iter()
                .map(|s| (*s).to_string()),
        );
        kept.join("\n")
    } else {
        text.to_string()
    };
    joined.chars().take(PREVIEW_MAX_CHARS + 1).collect()
}

pub fn tool_output_preview(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    if let Some((header, output)) = split_output_wrapper(&normalized) {
        let body = output.trim();
        let preview = bound_preview_text(body);
        if preview == body {
            return text.to_string();
        }
        let mut out = header.join("\n");
        out.push('\n');
        out.push_str(&preview);
        return out;
    }
    let body = normalized.trim();
    let preview = bound_preview_text(body);
    if preview == body {
        text.to_string()
    } else {
        preview
    }
}

pub fn has_structured_failure(text: Option<&str>) -> bool {
    let value = text.unwrap_or("").trim();
    if value.is_empty() {
        return false;
    }
    if value.len() >= 12 && value[..12].eq_ignore_ascii_case("[tool error]") {
        return true;
    }
    if !value.starts_with('{') {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(value) else {
        return false;
    };
    if map.get("ok") == Some(&Value::Bool(false))
        || map.get("success") == Some(&Value::Bool(false))
        || map.get("is_error") == Some(&Value::Bool(true))
    {
        return true;
    }
    let exit_code = map
        .get("exit_code")
        .filter(|v| !v.is_null())
        .or_else(|| map.get("exitCode"));
    matches!(exit_code, Some(Value::Number(n)) if n.as_i64() != Some(0) && n.as_f64() != Some(0.0))
}

pub fn truncate_tool_input(value: &Value) -> (Value, bool) {
    match value {
        Value::String(s) => {
            if s.chars().count() > INPUT_STRING_MAX_CHARS {
                let cut: String = s.chars().take(INPUT_STRING_MAX_CHARS).collect();
                (Value::String(cut), true)
            } else {
                (value.clone(), false)
            }
        }
        Value::Object(map) => {
            let mut out = Map::new();
            let mut cut = false;
            for (k, v) in map {
                let (tv, c) = truncate_tool_input(v);
                out.insert(k.clone(), tv);
                cut = cut || c;
            }
            (Value::Object(out), cut)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len().min(INPUT_LIST_MAX_ITEMS));
            let mut cut = arr.len() > INPUT_LIST_MAX_ITEMS;
            for item in arr.iter().take(INPUT_LIST_MAX_ITEMS) {
                let (tv, c) = truncate_tool_input(item);
                out.push(tv);
                cut = cut || c;
            }
            (Value::Array(out), cut)
        }
        _ => (value.clone(), false),
    }
}

fn is_edit_or_final_answer(event: &Map<String, Value>) -> bool {
    let rules = tool_rules();
    let pres = event.get("tool_presentation").and_then(Value::as_object);
    for candidate in [
        event.get("tool_name").and_then(Value::as_str),
        pres.and_then(|p| p.get("tool_name"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if rules
            .final_answer_lower
            .contains(&candidate.to_ascii_lowercase())
        {
            return true;
        }
    }
    let identity = [
        event.get("tool_name").and_then(Value::as_str),
        pres.and_then(|p| p.get("tool_name"))
            .and_then(Value::as_str),
        pres.and_then(|p| p.get("label")).and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();
    let words: String = identity
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    words.split_whitespace().any(|w| {
        matches!(
            w,
            "edit" | "edited" | "write" | "patch" | "replace" | "notebook" | "create"
        )
    })
}

fn presentation_ref(base: &Map<String, Value>) -> String {
    let canonical: BTreeMap<&String, &Value> = base.iter().collect();
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex_bytes(&bytes)[..12].to_string()
}

pub fn lite_projection(projection: &Value) -> Value {
    let Some(proj) = projection.as_object() else {
        return projection.clone();
    };
    let mut presentations: Map<String, Value> = Map::new();
    let focus_sid = proj.get("focus_session_id").and_then(Value::as_str);
    let mut items_out = Vec::new();
    if let Some(items) = proj.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            let mut out = Map::new();
            out.insert(
                "kind".into(),
                item_obj.get("kind").cloned().unwrap_or(Value::Null),
            );
            out.insert(
                "timestamp".into(),
                item_obj.get("timestamp").cloned().unwrap_or(Value::Null),
            );
            if item_obj.get("session_id").and_then(Value::as_str) != focus_sid {
                if let Some(sid) = item_obj.get("session_id") {
                    out.insert("session_id".into(), sid.clone());
                }
            }
            for k in [
                "action",
                "continued_from_session_id",
                "continuation_kind",
                "origin_label",
                "parent_origin_label",
                "parent_continuation_kind",
                "branched_from_event_id",
            ] {
                if let Some(v) = item_obj.get(k).filter(|v| !v.is_null()) {
                    out.insert(k.into(), v.clone());
                }
            }
            if let Some(ev) = item_obj.get("event").and_then(Value::as_object) {
                let full_input = ev.get("tool_input_json").filter(|v| !v.is_null());
                let keep_full = is_edit_or_final_answer(ev);
                let mut ev_out = Map::new();
                ev_out.insert("id".into(), ev.get("id").cloned().unwrap_or(Value::Null));
                ev_out.insert(
                    "cursor".into(),
                    ev.get("cursor").cloned().unwrap_or(Value::Null),
                );
                ev_out.insert(
                    "role".into(),
                    ev.get("role").cloned().unwrap_or(Value::Null),
                );

                let non_default = |k: &str, default: Value| -> Option<Value> {
                    let v = ev.get(k)?;
                    if *v != default {
                        Some(v.clone())
                    } else {
                        None
                    }
                };
                for (k, def) in [
                    ("content_text", Value::Null),
                    ("interaction_kind", Value::Null),
                    ("raw_content_text", Value::Null),
                    ("input_origin", Value::Null),
                    ("turn_end", Value::Null),
                    ("tool_name", Value::Null),
                    ("tool_call_id", Value::Null),
                    ("in_active_context", json!(true)),
                    ("branch_id", Value::Null),
                    ("is_head_branch", json!(true)),
                    ("event_origin", json!("durable")),
                    ("provisional_state", Value::Null),
                    ("provisional_cursor", Value::Null),
                    ("provisional_complete", json!(false)),
                    ("reconciled_event_id", Value::Null),
                    ("tool_call_state", Value::Null),
                    ("tool_intent", Value::Null),
                    ("tool_intent_source", Value::Null),
                    ("tool_target", Value::Null),
                    ("message_phase", Value::Null),
                    ("reasoning_withheld", json!(false)),
                    ("task_notification", Value::Null),
                    ("waiting_background_agents", Value::Null),
                    ("api_error", Value::Null),
                    ("compaction", Value::Null),
                    ("machine_sleep", Value::Null),
                    ("media_refs", json!([])),
                    ("item", Value::Null),
                ] {
                    if let Some(v) = non_default(k, def) {
                        ev_out.insert(k.into(), v);
                    }
                }
                if ev.get("timestamp") != item_obj.get("timestamp") {
                    if let Some(ts) = ev.get("timestamp") {
                        ev_out.insert("timestamp".into(), ts.clone());
                    }
                }
                if let Some(Value::String(target)) = ev_out.get("tool_target").cloned() {
                    if target.chars().count() > INPUT_STRING_MAX_CHARS {
                        let cut: String = target.chars().take(INPUT_STRING_MAX_CHARS - 1).collect();
                        ev_out.insert("tool_target".into(), json!(format!("{cut}…")));
                    }
                }
                if let Some(inp) = full_input {
                    if keep_full {
                        ev_out.insert("tool_input_json".into(), inp.clone());
                    } else {
                        let (trunc, cut) = truncate_tool_input(inp);
                        ev_out.insert("tool_input_json".into(), trunc);
                        if cut {
                            ev_out.insert("tool_input_truncated".into(), json!(true));
                        }
                    }
                }
                if let Some(output) = ev
                    .get("tool_output_text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let preview = tool_output_preview(output);
                    if preview != output {
                        ev_out.insert("tool_output_truncated".into(), json!(true));
                        ev_out.insert(
                            "tool_output_original_chars".into(),
                            json!(output.chars().count()),
                        );
                        if has_structured_failure(Some(output)) {
                            ev_out.insert("tool_output_failed".into(), json!(true));
                        }
                    }
                    ev_out.insert("tool_output_text".into(), json!(preview));
                }
                if let Some(pres) = ev.get("tool_presentation").and_then(Value::as_object) {
                    let mut base = Map::new();
                    for (k, v) in pres {
                        if !matches!(k.as_str(), "tool_input_json" | "shell_summary" | "children") {
                            base.insert(k.clone(), v.clone());
                        }
                    }
                    let pref = presentation_ref(&base);
                    presentations
                        .entry(pref.clone())
                        .or_insert_with(|| Value::Object(base));
                    ev_out.insert("tool_presentation_ref".into(), json!(pref));
                    if let Some(pinp) = pres.get("tool_input_json").filter(|v| !v.is_null()) {
                        if full_input == Some(pinp) {
                            ev_out.insert("tool_presentation_input".into(), json!("same"));
                        } else if keep_full {
                            ev_out.insert("tool_presentation_input".into(), json!({"value": pinp}));
                        } else {
                            let (kept, cut) = truncate_tool_input(pinp);
                            ev_out.insert("tool_presentation_input".into(), json!({"value": kept}));
                            if cut {
                                ev_out.insert("tool_input_truncated".into(), json!(true));
                            }
                        }
                    }
                    if let Some(ss) = pres.get("shell_summary").filter(|v| !v.is_null()) {
                        ev_out.insert("tool_presentation_shell_summary".into(), ss.clone());
                    }
                    if let Some(ch) = pres
                        .get("children")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        let mut ch_out = Vec::with_capacity(ch.len());
                        for c in ch {
                            if let Some(cm) = c.as_object() {
                                let mut c_clone = cm.clone();
                                if let Some(ci) = cm.get("tool_input_json") {
                                    let (ti, cut) = truncate_tool_input(ci);
                                    c_clone.insert("tool_input_json".into(), ti);
                                    if cut {
                                        ev_out.insert("tool_input_truncated".into(), json!(true));
                                    }
                                }
                                ch_out.push(Value::Object(c_clone));
                            } else {
                                ch_out.push(c.clone());
                            }
                        }
                        ev_out.insert("tool_presentation_children".into(), Value::Array(ch_out));
                    }
                }
                out.insert("event".into(), Value::Object(ev_out));
            }
            items_out.push(Value::Object(out));
        }
    }
    let mut lite = proj.clone();
    lite.insert("items".into(), Value::Array(items_out));
    lite.insert("detail".into(), json!(DETAIL_LITE));
    lite.insert("tool_presentations".into(), Value::Object(presentations));
    Value::Object(lite)
}

pub fn lite_workspace(workspace: &Value) -> Value {
    let Some(ws) = workspace.as_object() else {
        return workspace.clone();
    };
    let mut out = ws.clone();
    if let Some(proj) = ws.get("projection") {
        out.insert("projection".into(), lite_projection(proj));
    }
    if let Some(Value::Object(thread)) = ws.get("thread") {
        let mut t = thread.clone();
        t.remove("sessions");
        out.insert("thread".into(), Value::Object(t));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Export formatting (Markdown, JSON, and RFC 1952 Gzip for archive-bundle)
// ---------------------------------------------------------------------------

pub fn format_transcript_markdown(session_meta: &Value, events: &[Value]) -> String {
    let mut out = String::new();
    let title = session_meta
        .get("summary_title")
        .or_else(|| session_meta.get("anchor_title"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Longhouse Session");
    out.push_str(&format!("# {title}\n\n"));
    if let Some(sid) = session_meta.get("id").and_then(Value::as_str) {
        out.push_str(&format!("- **Session:** `{sid}`\n"));
    }
    if let Some(prov) = session_meta.get("provider").and_then(Value::as_str) {
        out.push_str(&format!("- **Provider:** {prov}\n"));
    }
    if let Some(proj) = session_meta.get("project").and_then(Value::as_str) {
        out.push_str(&format!("- **Project:** {proj}\n"));
    }
    out.push('\n');

    for ev in events {
        let role = ev.get("role").and_then(Value::as_str).unwrap_or("unknown");
        let ts = ev.get("timestamp").and_then(Value::as_str).unwrap_or("");
        let heading = match role {
            "user" => "User",
            "assistant" => "Assistant",
            "tool" => "Tool",
            "system" => "System",
            other => other,
        };
        if ts.is_empty() {
            out.push_str(&format!("## {heading}\n\n"));
        } else {
            out.push_str(&format!("## {heading} ({ts})\n\n"));
        }
        if let Some(tn) = ev.get("tool_name").and_then(Value::as_str) {
            out.push_str(&format!("**Tool:** `{tn}`\n\n"));
        }
        if let Some(txt) = ev.get("content_text").and_then(Value::as_str) {
            let cleaned = redact_secrets(&strip_noise(txt));
            if !cleaned.is_empty() {
                out.push_str(&cleaned);
                out.push_str("\n\n");
            }
        }
        if let Some(tout) = ev.get("tool_output_text").and_then(Value::as_str) {
            let cleaned = redact_secrets(tout);
            if !cleaned.is_empty() {
                out.push_str("```\n");
                out.push_str(&cleaned);
                if !cleaned.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n\n");
            }
        }
    }
    out
}

pub fn format_transcript_json_export(session_meta: &Value, events: &[Value]) -> Value {
    json!({
        "format": "longhouse-transcript-v1",
        "session": session_meta,
        "events": events,
        "event_count": events.len(),
    })
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// RFC 1952 gzip container using RFC 1951 stored DEFLATE blocks (mtime=0).
/// Decodes identically with Python `gzip.decompress` and every standard gunzip implementation
/// without needing an extra compression crate.
pub fn gzip_encode_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32 + (data.len() / 65_535) * 5);
    // Gzip header: ID1, ID2, CM=8 (deflate), FLG=0, MTIME=0, XFL=0, OS=255
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff]);

    if data.is_empty() {
        // Single final empty stored block
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let chunk_len = (data.len() - offset).min(65_535);
            let is_final = offset + chunk_len >= data.len();
            out.push(if is_final { 0x01 } else { 0x00 });
            let len_u16 = chunk_len as u16;
            out.extend_from_slice(&len_u16.to_le_bytes());
            out.extend_from_slice(&(!len_u16).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk_len]);
            offset += chunk_len;
        }
    }

    let crc = crc32_ieee(data);
    let isize_val = (data.len() as u32).to_le_bytes();
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_val);
    out
}

pub fn encode_jsonl_b64_gzip(jsonl_bytes: &[u8]) -> (String, String) {
    let sha = sha256_hex_bytes(jsonl_bytes);
    let gz = gzip_encode_stored(jsonl_bytes);
    (sha, BASE64_STD.encode(gz))
}

// ---------------------------------------------------------------------------
// Provider fact HUD projections (`session_provider_facts.py`)
// ---------------------------------------------------------------------------

pub fn project_last_turn(facts: &[Value], turn_ends: &HashMap<String, Value>) -> Option<Value> {
    let mut latest_dur: Option<(DateTime<Utc>, &Value)> = None;
    let mut latest_end: Option<(DateTime<Utc>, i64, &Value)> = None;
    for f in facts {
        let Some(kind) = f.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if kind == "turn.duration"
            && f.pointer("/payload/duration_ms")
                .and_then(Value::as_i64)
                .is_some()
            && latest_dur.is_none_or(|(prev, _)| at > prev)
        {
            latest_dur = Some((at, f));
        } else if kind == "turn.end" {
            let pos = f
                .get("source_position")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if latest_end.is_none_or(|(pa, pp, _)| (at, pos) > (pa, pp)) {
                latest_end = Some((at, pos, f));
            }
        }
    }
    if let Some((at, f)) = latest_dur {
        if latest_end.is_none_or(|(ea, _, _)| at >= ea) {
            let ended_at = at.to_rfc3339();
            let event_id = turn_ends.iter().find_map(|(eid, v)| {
                if v.get("ended_at").and_then(Value::as_str) == Some(ended_at.as_str()) {
                    Some(eid.clone())
                } else {
                    None
                }
            });
            let duration_ms = f
                .pointer("/payload/duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let outcome = f
                .pointer("/payload/outcome")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "aborted" | "interrupted" | "error"))
                .unwrap_or("completed");
            return Some(json!({
                "duration_ms": duration_ms,
                "ended_at": ended_at,
                "event_id": event_id,
                "outcome": outcome,
            }));
        }
    }
    let (at, _, f) = latest_end?;
    let ended_at = at.to_rfc3339();
    let event_id = turn_ends.iter().find_map(|(eid, v)| {
        if v.get("ended_at").and_then(Value::as_str) == Some(ended_at.as_str()) {
            Some(eid.clone())
        } else {
            None
        }
    });
    let duration_ms = f
        .pointer("/payload/duration_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outcome = f
        .pointer("/payload/outcome")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "aborted" | "interrupted" | "error"))
        .unwrap_or("completed");
    Some(json!({
        "duration_ms": duration_ms,
        "ended_at": ended_at,
        "event_id": event_id,
        "outcome": outcome,
    }))
}

pub fn project_recap(facts: &[Value]) -> Option<Value> {
    let mut latest: Option<(DateTime<Utc>, &str)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("session.recap") {
            continue;
        }
        let Some(text) = f
            .pointer("/payload/text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, text));
        }
    }
    latest.map(|(at, text)| json!({"text": text, "at": at.to_rfc3339()}))
}

pub fn project_goal(facts: &[Value]) -> Option<Value> {
    let mut latest: Option<(DateTime<Utc>, &Map<String, Value>)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("session.goal") {
            continue;
        }
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        let Some(payload) = f.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, payload));
        }
    }
    let (at, payload) = latest?;
    let objective = payload
        .get("objective")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| *s == "active")?;
    let mut out = Map::new();
    out.insert("objective".into(), json!(objective));
    out.insert("status".into(), json!(status));
    out.insert("at".into(), json!(at.to_rfc3339()));
    for k in ["tokens_used", "token_budget", "time_used_seconds"] {
        if let Some(v) = payload.get(k).and_then(Value::as_i64) {
            out.insert(k.into(), json!(v));
        }
    }
    Some(Value::Object(out))
}

pub fn project_usage_latest(facts: &[Value], provider: Option<&str>) -> Option<Value> {
    let expected = provider.map(|p| p.trim().to_ascii_lowercase());
    let mut latest: Option<(DateTime<Utc>, &Map<String, Value>)> = None;
    for f in facts {
        if f.get("kind").and_then(Value::as_str) != Some("step.usage") {
            continue;
        }
        let Some(payload) = f.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload
            .get("output_tokens")
            .and_then(Value::as_i64)
            .is_none()
        {
            continue;
        }
        if payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with('<'))
        {
            continue;
        }
        if let (Some(exp), Some(fp)) = (
            expected.as_deref(),
            payload
                .get("provider")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase()),
        ) {
            if !fp.is_empty() && fp != exp {
                continue;
            }
        }
        let Some(at) = parse_iso_utc(f.get("at")) else {
            continue;
        };
        if latest.is_none_or(|(pa, _)| at > pa) {
            latest = Some((at, payload));
        }
    }
    let (at, payload) = latest?;
    let context_tokens = payload
        .get("context_tokens")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            [
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .filter_map(|k| payload.get(*k).and_then(Value::as_i64))
            .sum()
        });
    let model = payload.get("model").and_then(Value::as_str);
    let effort = payload.get("effort").and_then(Value::as_str);
    let context_window = payload.get("context_window").and_then(Value::as_i64);
    let output_tokens = payload
        .get("output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let thinking_tokens = payload.get("thinking_tokens").and_then(Value::as_i64);
    let compact_tok = |n: i64| -> String {
        let k = ((n as f64) / 1000.0 + 0.5) as i64;
        if k >= 1000 {
            format!("{:.1}M", (n as f64) / 1_000_000.0)
        } else if n >= 1000 {
            format!("{k}k")
        } else {
            n.to_string()
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        parts.push(m.to_string());
    }
    if let Some(e) = effort.filter(|s| !s.is_empty()) {
        parts.push(e.to_string());
    }
    let ctx_str = match context_window {
        Some(w) if w > 0 => format!("{}/{} ctx", compact_tok(context_tokens), compact_tok(w)),
        _ => format!("{} ctx", compact_tok(context_tokens)),
    };
    parts.push(ctx_str);
    Some(json!({
        "model": model,
        "effort": effort,
        "context_tokens": context_tokens,
        "context_window": context_window,
        "context_window_source": context_window.map(|_| "native"),
        "output_tokens": output_tokens,
        "thinking_tokens": thinking_tokens,
        "at": at.to_rfc3339(),
        "label": parts.join(" · "),
    }))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_objects_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lh_transcript_render_{tag}_{}_{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zstd_render_fixture(root: &Path, spec: &RenderObjectSpec) -> (String, String) {
        let payload = serde_json::to_vec(spec).unwrap();
        let compressed = zstd::stream::encode_all(payload.as_slice(), 3).unwrap();
        let hash = sha256_hex_bytes(&compressed);
        let rel = format!("render/v2/{}/{hash}.zst", &hash[..2]);
        let full = root.join(&rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, &compressed).unwrap();
        (rel, hash)
    }

    fn sample_render_spec(
        session_id: Uuid,
        gen_id: Uuid,
        records: Vec<RenderRecord>,
    ) -> RenderObjectSpec {
        RenderObjectSpec {
            format_version: 3,
            session_id,
            render_generation: gen_id,
            parser_revision: "parser-v5".to_string(),
            ordering_revision: "order-v2".to_string(),
            machine_id: "cinder".to_string(),
            provider: "claude".to_string(),
            opaque_source_id: "/tmp/session.jsonl".to_string(),
            source_epoch: Uuid::new_v4(),
            source_envelope_id: "a".repeat(64),
            records,
        }
    }

    #[test]
    fn zstd_render_object_roundtrip_and_hash_verification() {
        let root = temp_objects_dir("zstd_ok");
        let sid = Uuid::new_v4();
        let gid = Uuid::new_v4();
        let spec = sample_render_spec(
            sid,
            gid,
            vec![RenderRecord {
                event_id: "ev-1".into(),
                order_time_us: 1_700_000_000_000_000,
                source_position: 0,
                event_subordinal: 0,
                role: "user".into(),
                content_text: Some("hello world".into()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                thread_id: None,
                branch_kind: None,
                parent_uuid: None,
                raw_record_ordinal: 0,
                interaction_kind: Some("durable_user_message".into()),
                item: None,
            }],
        );
        let (rel, hash) = write_zstd_render_fixture(&root, &spec);
        let decoded = read_render_object(&root, &rel, &hash).expect("decode succeeds");
        assert_eq!(decoded.object_hash, hash);
        assert_eq!(decoded.spec.session_id, sid);
        assert_eq!(decoded.spec.records.len(), 1);
        assert_eq!(
            decoded.spec.records[0].content_text.as_deref(),
            Some("hello world")
        );

        // Tamper with expected hash -> rejected
        let wrong_hash = "b".repeat(64);
        assert!(matches!(
            read_render_object(&root, &rel, &wrong_hash),
            Err(ObjectReadError::InvalidPath(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn path_traversal_and_invalid_keys_are_rejected() {
        let root = temp_objects_dir("traversal");
        let valid_hash = "a".repeat(64);
        for bad in [
            "",
            "../etc/passwd",
            "render/../../etc/passwd",
            "/etc/passwd",
            "render\\v2\\foo.zst",
            "render/v2/\0bad",
            "render/v2/./file.zst",
        ] {
            assert!(
                safe_object_path(&root, bad, Some(&valid_hash)).is_err(),
                "expected rejection for path {bad:?}"
            );
        }
        // Uppercase or short hash rejected
        assert!(matches!(
            safe_object_path(&root, "render/v2/aa/foo.zst", Some(&"A".repeat(64))),
            Err(ObjectReadError::InvalidHash(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_presentation_covers_exact_mcp_codex_exec_and_shell_summary() {
        let bash = project_tool_presentation(
            Some("Bash"),
            Some(&json!({"command": "git status && cargo test", "description": "Check repo"})),
            Some("claude"),
        )
        .unwrap();
        assert_eq!(bash["label"], "Shell");
        assert_eq!(bash["tier"], "action");
        assert_eq!(bash["shell_summary"]["confidence"], "syntactic");
        assert_eq!(
            bash["shell_summary"]["operations"][0]["label"],
            "git status"
        );
        assert_eq!(
            bash["shell_summary"]["operations"][1]["label"],
            "cargo test"
        );

        // Dynamic/eval construct lowers confidence to "partial"
        let partial_bash = project_tool_presentation(
            Some("Bash"),
            Some(&json!({"command": "eval \"$CMD\" && git status"})),
            Some("claude"),
        )
        .unwrap();
        assert_eq!(partial_bash["shell_summary"]["confidence"], "partial");

        let ct = resolve_call_text(Some(&bash), &[], None);
        assert_eq!(ct.tool_intent.as_deref(), Some("Check repo"));
        assert_eq!(ct.tool_intent_source.as_deref(), Some("authored"));
        assert_eq!(ct.tool_target.as_deref(), Some("git status && cargo test"));

        // MCP namespace resolution
        let mcp = project_tool_presentation(
            Some("mcp__longhouse__search_sessions"),
            Some(&json!({"query": "rust"})),
            Some("claude"),
        )
        .unwrap();
        assert_eq!(mcp["disposition"], "generic");
        assert_eq!(mcp["mcp_namespace"], "longhouse");
        assert_eq!(mcp["label"], "search_sessions");
        assert_eq!(mcp["icon"], "O");

        // Codex exec single-child forwarded wrapper recedes
        let wrapper_src =
            r#"const out = await tools.read_file({file_path: "/repo/src/main.rs"}); text(out);"#;
        let codex = project_tool_presentation(
            Some("exec"),
            Some(&Value::String(wrapper_src.to_string())),
            Some("codex"),
        )
        .unwrap();
        assert_eq!(codex["wrapper_recedes"], true);
        assert_eq!(codex["tool_name"], "read_file");
        assert_eq!(codex["label"], "Read");
        assert_eq!(codex["rule_id"], "codex:exec:single-child:v1");
        let codex_text = resolve_call_text(Some(&codex), &[], None);
        assert_eq!(codex_text.tool_intent.as_deref(), Some("src/main.rs"));
        assert_eq!(codex_text.tool_intent_source.as_deref(), Some("derived"));
    }

    #[test]
    fn noise_stripping_and_secret_redaction_preserve_code_and_mask_keys() {
        let raw = "Hello\n<system-reminder>secret prompt</system-reminder>\n`<system-reminder>keep</system-reminder>`\n\n\n\nWorld";
        let cleaned = strip_noise(raw);
        assert!(!cleaned.contains("secret prompt"));
        assert!(cleaned.contains("`<system-reminder>keep</system-reminder>`"));
        assert!(!cleaned.contains("\n\n\n"));

        let fake_ant = format!("{}{}", "sk-ant-", "12345678901234567890123456");
        let fake_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let fake_gh = format!("{}{}", "ghp_", "123456789012345678901234567890123456");
        let secret_text = format!("key={fake_ant} aws={fake_aws} gh={fake_gh}");
        let redacted = redact_secrets(&secret_text);
        assert!(redacted.contains("[ANTHROPIC_KEY]"));
        assert!(redacted.contains("[AWS_ACCESS_KEY]"));
        assert!(redacted.contains("[GITHUB_TOKEN]"));
        assert!(!redacted.contains(&fake_ant));
        assert!(!redacted.contains(&fake_aws));
        assert!(!redacted.contains(&fake_gh));
    }

    #[test]
    fn branch_filtering_pagination_and_cursor_roundtrip() {
        let sid = Uuid::new_v4();
        let gid = Uuid::new_v4();
        let spec = sample_render_spec(
            sid,
            gid,
            vec![
                RenderRecord {
                    event_id: "u1".into(),
                    order_time_us: 1_700_000_001_000_000,
                    source_position: 10,
                    event_subordinal: 0,
                    role: "user".into(),
                    content_text: Some("first try".into()),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    thread_id: None,
                    branch_kind: None,
                    parent_uuid: Some("root".into()),
                    raw_record_ordinal: 0,
                    interaction_kind: Some("durable_user_message".into()),
                    item: None,
                },
                RenderRecord {
                    event_id: "u2".into(),
                    order_time_us: 1_700_000_002_000_000,
                    source_position: 20,
                    event_subordinal: 0,
                    role: "user".into(),
                    content_text: Some("second try (head)".into()),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    thread_id: None,
                    branch_kind: None,
                    parent_uuid: Some("root".into()),
                    raw_record_ordinal: 1,
                    interaction_kind: Some("durable_user_message".into()),
                    item: None,
                },
                RenderRecord {
                    event_id: "a1".into(),
                    order_time_us: 1_700_000_003_000_000,
                    source_position: 30,
                    event_subordinal: 0,
                    role: "assistant".into(),
                    content_text: Some("final answer".into()),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    thread_id: None,
                    branch_kind: None,
                    parent_uuid: Some("u2".into()),
                    raw_record_ordinal: 2,
                    interaction_kind: None,
                    item: None,
                },
            ],
        );
        let decoded = vec![DecodedRenderObject {
            spec,
            object_hash: "c".repeat(64),
            payload_hash: "d".repeat(64),
        }];

        // head mode drops superseded u1
        let head_page = project_render_events_page(
            sid, gid, &decoded, "start", "head", None, 10, 3, 0, None, false,
        );
        assert_eq!(head_page.events.len(), 2);
        assert_eq!(head_page.events[0]["event_id"], "u2");
        assert_eq!(head_page.events[1]["event_id"], "a1");
        assert_eq!(head_page.abandoned_events, 1);

        // all mode includes u1 marked abandoned
        let all_page = project_render_events_page(
            sid, gid, &decoded, "start", "all", None, 10, 3, 0, None, false,
        );
        assert_eq!(all_page.events.len(), 3);
        assert_eq!(all_page.events[0]["branch_kind"], "abandoned");

        // Pagination with limit=1 + cursor roundtrip
        let p1 = project_render_events_page(
            sid, gid, &decoded, "start", "head", None, 1, 3, 0, None, false,
        );
        assert_eq!(p1.events.len(), 1);
        assert!(p1.has_more);
        let tok = p1.next_cursor.as_deref().unwrap();
        let parsed_cur = decode_render_detail_cursor_token(tok).expect("cursor decodes");
        assert_eq!(parsed_cur.session_id, sid);
        assert_eq!(parsed_cur.render_generation, gid);

        let p2 = project_render_events_page(
            sid,
            gid,
            &decoded,
            "start",
            "head",
            Some(&parsed_cur),
            1,
            3,
            0,
            None,
            false,
        );
        assert_eq!(p2.events.len(), 1);
        assert_eq!(p2.events[0]["event_id"], "a1");
        assert!(!p2.has_more);
    }

    #[test]
    fn lite_projection_slices_tool_bodies_and_deduplicates_presentations() {
        let long_out = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let long_cmd = "x".repeat(500);
        let pres = project_tool_presentation(
            Some("Bash"),
            Some(&json!({"command": long_cmd})),
            Some("claude"),
        )
        .unwrap();
        let proj = json!({
            "focus_session_id": "11111111-1111-1111-1111-111111111111",
            "items": [{
                "kind": "event",
                "session_id": "11111111-1111-1111-1111-111111111111",
                "timestamp": "2026-12-01T00:00:00+00:00",
                "event": {
                    "id": "e1",
                    "cursor": "cur1",
                    "role": "assistant",
                    "tool_name": "Bash",
                    "tool_input_json": {"command": long_cmd},
                    "tool_output_text": long_out,
                    "tool_presentation": pres,
                    "timestamp": "2026-12-01T00:00:00+00:00",
                }
            }]
        });
        let lite = lite_projection(&proj);
        assert_eq!(lite["detail"], "lite");
        let ev = &lite["items"][0]["event"];
        assert_eq!(ev["tool_input_truncated"], true);
        assert_eq!(ev["tool_output_truncated"], true);
        assert!(ev["tool_output_text"]
            .as_str()
            .unwrap()
            .contains("more lines"));
        let pref = ev["tool_presentation_ref"].as_str().unwrap();
        assert!(lite["tool_presentations"].get(pref).is_some());
    }

    #[test]
    fn export_markdown_json_and_gzip_stored_format() {
        let meta = json!({"id": "abc", "provider": "claude", "project": "zerg", "summary_title": "Test Run"});
        let events = vec![
            json!({"role": "user", "timestamp": "2026-12-01T00:00:00Z", "content_text": "check sk-ant-12345678901234567890123456"}),
            json!({"role": "assistant", "timestamp": "2026-12-01T00:00:01Z", "content_text": "done", "tool_name": "Bash", "tool_output_text": "ok"}),
        ];
        let md = format_transcript_markdown(&meta, &events);
        assert!(md.contains("# Test Run"));
        assert!(md.contains("[ANTHROPIC_KEY]"));
        assert!(md.contains("**Tool:** `Bash`"));

        let j = format_transcript_json_export(&meta, &events);
        assert_eq!(j["event_count"], 2);

        let (sha, b64) = encode_jsonl_b64_gzip(b"{\"a\":1}\n");
        assert_eq!(sha.len(), 64);
        let gz = BASE64_STD.decode(&b64).unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }

    #[test]
    fn project_page_items_preserves_compaction_task_notif_pending_turn_end_and_api_error() {
        let sid = Uuid::new_v4();
        let page = RenderPageResult {
            session_id: sid.to_string(),
            generation_id: Uuid::new_v4().to_string(),
            branch_mode: "head".to_string(),
            events: vec![
                json!({
                    "event_id": "e-user",
                    "served_id": "e-user",
                    "cursor": "c1",
                    "timestamp": "2026-11-14T10:00:00Z",
                    "role": "user",
                    "content_text": "hello",
                    "raw_locator": {"source_position": 0, "event_subordinal": 0}
                }),
                json!({
                    "event_id": "e-comp",
                    "served_id": "e-comp",
                    "cursor": "c2",
                    "timestamp": "2026-11-14T10:00:05Z",
                    "role": "system",
                    "content_text": "Context microcompacted",
                    "interaction_kind": "compaction_boundary",
                    "item": {"compaction": {"key": "mc-1", "part": "marker", "kind": "micro", "tokens_saved": 42000, "derived": []}},
                    "raw_locator": {"source_position": 10, "event_subordinal": 0}
                }),
                json!({
                    "event_id": "e-notif",
                    "served_id": "e-notif",
                    "cursor": "c3",
                    "timestamp": "2026-11-14T10:00:15Z",
                    "role": "system",
                    "content_text": "Agent done",
                    "interaction_kind": "provider_notification",
                    "raw_locator": {"source_position": 20, "event_subordinal": 0}
                }),
                json!({
                    "event_id": "e-asst",
                    "served_id": "e-asst",
                    "cursor": "c4",
                    "timestamp": "2026-11-14T10:00:18Z",
                    "role": "assistant",
                    "content_text": "All checked.",
                    "raw_locator": {"source_position": 30, "event_subordinal": 0}
                }),
            ],
            total: 4,
            has_more: false,
            next_cursor: None,
            abandoned_events: 0,
        };
        let facts = vec![
            json!({
                "kind": "step.api_error",
                "at": "2026-11-14T10:00:10Z",
                "source_epoch": "ep-1",
                "source_position": 15,
                "payload": {"error": "529 Overloaded", "retry_attempt": 1, "max_retries": 4, "retry_in_ms": 4000}
            }),
            json!({
                "kind": "delegation.task_notification",
                "at": "2026-11-14T10:00:15Z",
                "source_epoch": "ep-1",
                "source_position": 20,
                "payload": {"task_id": "a1b2c3d", "status": "completed", "summary": "Audit done", "result": "Found 0 blockers"}
            }),
            json!({
                "kind": "turn.duration",
                "at": "2026-11-14T10:00:18Z",
                "source_epoch": "ep-1",
                "source_position": 40,
                "payload": {"duration_ms": 18000, "pending_background_agents": 2}
            }),
        ];
        let (items, turn_ends) = project_page_items(
            sid,
            Some("claude"),
            false,
            false,
            Some(&page),
            "tail",
            None,
            &facts,
            &[],
            &[],
            None,
        );
        // 4 events + 1 spliced unattached api_error notice = 5 items
        assert_eq!(items.len(), 5);
        let comp = items.iter().find(|i| i["event"]["id"] == "e-comp").unwrap();
        assert_eq!(comp["event"]["compaction"]["kind"], json!("micro"));
        assert_eq!(comp["event"]["compaction"]["tokens_saved"], json!(42000));
        assert!(comp["event"]["item"].get("compaction").is_none());

        let notif = items
            .iter()
            .find(|i| i["event"]["id"] == "e-notif")
            .unwrap();
        assert_eq!(
            notif["event"]["task_notification"]["task_id"],
            json!("a1b2c3d")
        );

        let api_err = items
            .iter()
            .find(|i| i["event"]["id"] == "api_error:15")
            .unwrap();
        assert_eq!(
            api_err["event"]["interaction_kind"],
            json!("provider_notification")
        );
        assert_eq!(api_err["event"]["api_error"]["retry_attempt"], json!(1));

        let te = turn_ends
            .get("e-asst")
            .expect("turn end anchored on e-asst");
        assert_eq!(te["duration_ms"], json!(18000));
        assert_eq!(te["pending_background_agents"], json!(2));
        assert_eq!(te["pending_background"]["summary"], json!("2 agents"));
    }
}
