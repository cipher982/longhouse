//! Pure zero-I/O immutable storage-v2 object decoding, transcript projection,
//! tool presentation, content cleaning, lite-mode slicing, and export formatting.
//!
//! Mirrors:
//! - `server/zerg/storage_v2/render_objects.py` & `raw_objects.py`
//! - `server/zerg/provider_contract/storage_envelope_contract.py`
//! - `server/zerg/services/tool_presentation.py` & `shell_command_summary.py`
//! - `server/zerg/services/transcript_content.py`
//! - `server/zerg/services/transcript_lite.py`
//! - `server/zerg/services/storage_v2_workspace.py`
//! - `server/zerg/services/session_provider_facts.py`

pub mod content;
pub mod cursor;
pub mod executed;
pub mod input_rows;
pub mod projection;
mod shell_headline;
pub mod tools;

#[cfg(test)]
mod tests;

pub use content::*;
pub use cursor::*;
pub use executed::*;
pub use input_rows::*;
pub use projection::*;
pub use tools::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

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
// Content-addressed hash helpers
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
