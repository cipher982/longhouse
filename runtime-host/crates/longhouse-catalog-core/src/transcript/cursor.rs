//! Binary cursor codecs (`LHC2`) for render detail pagination and raw export.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::turn_index::OrderKey;

use super::{is_lower_sha256, CURSOR_MAGIC, RENDER_EVENT_TAG_BYTES};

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

/// A 4-byte tag of the row's id carried in a cursor. `/event-bodies` uses it to
/// pick the right row when several share a source position.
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
