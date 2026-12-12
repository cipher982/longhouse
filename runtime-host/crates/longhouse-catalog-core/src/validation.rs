//! Strict parameter and cursor validators matching `zerg/catalogd/handlers/validators.py`.

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::paging::REBUILD_INPUT_SECTIONS;

pub const RENDER_OBJECT_ID_PAGE_LIMIT: i64 = 20_000;
pub const RENDER_OBJECT_READ_LIMIT: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub code: &'static str,
    pub message: String,
}

impl ValidationError {
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_request",
            message: message.into(),
        }
    }

    pub fn invalid_cursor(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_cursor",
            message: message.into(),
        }
    }
}

pub fn as_object<'a>(
    value: &'a Value,
    message: &str,
) -> Result<&'a Map<String, Value>, ValidationError> {
    value
        .as_object()
        .ok_or_else(|| ValidationError::invalid_request(message))
}

pub fn require_exact_keys<'a>(
    params: &'a Value,
    expected: &[&str],
    message: &str,
) -> Result<&'a Map<String, Value>, ValidationError> {
    let map = as_object(params, message)?;
    if map.len() != expected.len() || !expected.iter().all(|k| map.contains_key(*k)) {
        return Err(ValidationError::invalid_request(message));
    }
    Ok(map)
}

pub fn require_empty_params(params: &Value, message: &str) -> Result<(), ValidationError> {
    let map = as_object(params, message)?;
    if !map.is_empty() {
        return Err(ValidationError::invalid_request(message));
    }
    Ok(())
}

pub fn is_canonical_uuid(value: &str) -> bool {
    match Uuid::parse_str(value) {
        Ok(parsed) => parsed.hyphenated().to_string() == value,
        Err(_) => false,
    }
}

pub fn canonical_uuid(value: &Value, field: &str) -> Result<String, ValidationError> {
    match value.as_str() {
        Some(text) if is_canonical_uuid(text) => Ok(text.to_string()),
        _ => Err(ValidationError::invalid_request(format!(
            "{field} must be a canonical UUID"
        ))),
    }
}

pub fn optional_canonical_uuid(
    value: &Value,
    field: &str,
    as_cursor: bool,
) -> Result<Option<String>, ValidationError> {
    if value.is_null() {
        return Ok(None);
    }
    match value.as_str() {
        Some(text) if is_canonical_uuid(text) => Ok(Some(text.to_string())),
        _ => {
            let msg = format!("{field} must be a canonical UUID");
            if as_cursor {
                Err(ValidationError::invalid_cursor(msg))
            } else {
                Err(ValidationError::invalid_request(msg))
            }
        }
    }
}

pub fn is_lower_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Mirrors `zerg.catalogd.handlers.validators._PROJECTOR_RE`: `[a-z0-9][a-z0-9_.-]{0,63}`.
pub fn is_projector_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
}

pub fn is_bounded_nonempty_str(value: &Value, maximum: usize) -> Option<&str> {
    let text = value.as_str()?;
    let char_len = text.chars().count();
    if char_len == 0 || char_len > maximum {
        return None;
    }
    Some(text)
}

pub fn strict_i64(value: &Value) -> Option<i64> {
    // serde_json distinguishes booleans and floats from integers automatically.
    value.as_i64()
}

pub fn bounded_int(
    value: &Value,
    min: i64,
    max: i64,
    message: &str,
) -> Result<i64, ValidationError> {
    match strict_i64(value) {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(ValidationError::invalid_request(message)),
    }
}

pub fn revision_i64(value: &Value, field: &str) -> Result<i64, ValidationError> {
    match strict_i64(value) {
        Some(n) if n >= 0 => Ok(n),
        _ => Err(ValidationError::invalid_request(format!(
            "{field} must be a non-negative signed 64-bit integer"
        ))),
    }
}

/// Validates the 6-element canonical JSON cursor for `storage.session.projector.raw_manifest.v2`.
///
/// Format: `[machine_id, provider, opaque_source_id, source_epoch_uuid, "00000000000000000000", envelope_sha256]`
/// Returns the 6 decoded elements (with `range_start` parsed to `i64` for SQL tuple comparison).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawManifestCursor {
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: String,
    pub range_start: String,
    pub envelope_id: String,
}

pub fn validate_raw_manifest_cursor(
    value: &Value,
) -> Result<Option<RawManifestCursor>, ValidationError> {
    if value.is_null() {
        return Ok(None);
    }
    let raw = value.as_str().ok_or_else(|| {
        ValidationError::invalid_cursor("after_source_key must be canonical JSON or null")
    })?;
    let decoded: Value = serde_json::from_str(raw).map_err(|_| {
        ValidationError::invalid_cursor("after_source_key must be canonical JSON or null")
    })?;
    let arr = decoded
        .as_array()
        .ok_or_else(|| ValidationError::invalid_cursor("after_source_key is invalid"))?;
    if arr.len() != 6 {
        return Err(ValidationError::invalid_cursor(
            "after_source_key is invalid",
        ));
    }
    let mut parts: Vec<String> = Vec::with_capacity(6);
    for item in arr {
        match item.as_str() {
            Some(s) if !s.is_empty() => parts.push(s.to_string()),
            _ => {
                return Err(ValidationError::invalid_cursor(
                    "after_source_key is invalid",
                ));
            }
        }
    }
    if !is_canonical_uuid(&parts[3])
        || parts[4].len() != 20
        || !parts[4].bytes().all(|b| b.is_ascii_digit())
        || !is_lower_sha256(&parts[5])
    {
        return Err(ValidationError::invalid_cursor(
            "after_source_key is invalid",
        ));
    }
    let canonical = serde_json::to_string(&parts)
        .map_err(|_| ValidationError::invalid_cursor("after_source_key is not canonical"))?;
    if canonical != raw {
        return Err(ValidationError::invalid_cursor(
            "after_source_key is not canonical",
        ));
    }
    Ok(Some(RawManifestCursor {
        machine_id: parts[0].clone(),
        provider: parts[1].clone(),
        opaque_source_id: parts[2].clone(),
        source_epoch: parts[3].clone(),
        range_start: parts[4].clone(),
        envelope_id: parts[5].clone(),
    }))
}

pub fn validate_purge_cursor(
    after_kind: &Value,
    after_key: &Value,
) -> Result<Option<(String, String)>, ValidationError> {
    let kind_opt = if after_kind.is_null() {
        None
    } else {
        match after_kind.as_str() {
            Some(k @ ("media" | "raw" | "render")) => Some(k.to_string()),
            _ => {
                return Err(ValidationError::invalid_cursor(
                    "after_kind must be media, raw, render, or null",
                ));
            }
        }
    };
    if kind_opt.is_none() != after_key.is_null() {
        return Err(ValidationError::invalid_cursor(
            "after_kind and after_key must be given together",
        ));
    }
    match kind_opt {
        None => Ok(None),
        Some(kind) => {
            let key = is_bounded_nonempty_str(after_key, 255).ok_or_else(|| {
                ValidationError::invalid_cursor("after_key must be a bounded non-empty string")
            })?;
            Ok(Some((kind, key.to_string())))
        }
    }
}

pub fn validate_rebuild_section(value: &Value) -> Result<&'static str, ValidationError> {
    if let Some(text) = value.as_str() {
        for &sec in REBUILD_INPUT_SECTIONS {
            if sec == text {
                return Ok(sec);
            }
        }
    }
    Err(ValidationError::invalid_request(format!(
        "section must be one of {}",
        REBUILD_INPUT_SECTIONS.join(", ")
    )))
}

/// Validates a bounded list of unique lowercase SHA-256 hex strings (0..=1000).
pub fn validate_hash_batch(value: &Value, field: &str) -> Result<Vec<String>, ValidationError> {
    let Some(arr) = value.as_array() else {
        return Err(ValidationError::invalid_request(format!(
            "{field} must contain at most 1000 lowercase SHA-256 values"
        )));
    };
    if arr.len() > 1_000 {
        return Err(ValidationError::invalid_request(format!(
            "{field} must contain at most 1000 lowercase SHA-256 values"
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = std::collections::HashSet::with_capacity(arr.len());
    for item in arr {
        match item.as_str() {
            Some(s) if is_lower_sha256(s) => {
                if !seen.insert(s) {
                    return Err(ValidationError::invalid_request(format!(
                        "{field} must not contain duplicates"
                    )));
                }
                out.push(s.to_string());
            }
            _ => {
                return Err(ValidationError::invalid_request(format!(
                    "{field} must contain at most 1000 lowercase SHA-256 values"
                )));
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOrderKey {
    pub order_time_us: i64,
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub source_epoch: String,
    pub source_position: i64,
    pub event_subordinal: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderObjectCursor {
    pub key: RenderOrderKey,
    pub object_id: String,
}

fn parse_render_order_key_slice(
    arr: &[Value],
    field: &str,
) -> Result<RenderOrderKey, ValidationError> {
    if arr.len() != 7 {
        return Err(ValidationError::invalid_request(format!(
            "render_manifest.{field} has invalid semantic order shape"
        )));
    }
    let Some(order_time_us) = arr[0].as_i64() else {
        return Err(ValidationError::invalid_request(format!(
            "render_manifest.{field} has invalid semantic order shape"
        )));
    };
    let (Some(machine_id), Some(provider), Some(opaque_source_id), Some(source_epoch)) = (
        arr[1].as_str(),
        arr[2].as_str(),
        arr[3].as_str(),
        arr[4].as_str(),
    ) else {
        return Err(ValidationError::invalid_request(format!(
            "render_manifest.{field} has invalid semantic order shape"
        )));
    };
    let (Some(source_position), Some(event_subordinal)) = (arr[5].as_i64(), arr[6].as_i64()) else {
        return Err(ValidationError::invalid_request(format!(
            "render_manifest.{field} has invalid semantic order shape"
        )));
    };
    Ok(RenderOrderKey {
        order_time_us,
        machine_id: machine_id.to_string(),
        provider: provider.to_string(),
        opaque_source_id: opaque_source_id.to_string(),
        source_epoch: source_epoch.to_string(),
        source_position,
        event_subordinal,
    })
}

pub fn validate_render_order_key(
    value: &Value,
    field: &str,
) -> Result<Option<RenderOrderKey>, ValidationError> {
    if value.is_null() {
        return Ok(None);
    }
    let raw = value.as_str().ok_or_else(|| {
        ValidationError::invalid_request(format!("render_manifest.{field} is invalid JSON"))
    })?;
    let decoded: Value = serde_json::from_str(raw).map_err(|_| {
        ValidationError::invalid_request(format!("render_manifest.{field} is invalid JSON"))
    })?;
    let Some(arr) = decoded.as_array() else {
        return Err(ValidationError::invalid_request(format!(
            "render_manifest.{field} has invalid semantic order shape"
        )));
    };
    Ok(Some(parse_render_order_key_slice(arr, field)?))
}

pub fn validate_render_object_cursor(
    value: Option<&Value>,
) -> Result<Option<RenderObjectCursor>, ValidationError> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let decoded: Option<Value> = val
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let Some(arr) = decoded.as_ref().and_then(Value::as_array) else {
        return Err(ValidationError::invalid_request(
            "object_cursor must be an order key followed by an object_id",
        ));
    };
    if arr.len() != 8 {
        return Err(ValidationError::invalid_request(
            "object_cursor must be an order key followed by an object_id",
        ));
    }
    let Some(object_id) = is_bounded_nonempty_str(&arr[7], 64) else {
        return Err(ValidationError::invalid_request(
            "object_cursor must be an order key followed by an object_id",
        ));
    };
    let key = parse_render_order_key_slice(&arr[..7], "object_cursor")?;
    Ok(Some(RenderObjectCursor {
        key,
        object_id: object_id.to_string(),
    }))
}

/// Canonical lowercase ASCII provider identifier (`^[a-z0-9][a-z0-9._-]{0,63}$`).
pub fn is_storage_provider(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..].iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-'
    })
}

/// Format a non-negative integer as a 20-digit zero-padded decimal string (`_u64_key`).
pub fn u64_key(value: u64) -> String {
    format!("{value:020}")
}

/// Validates canonical non-empty UTF-8 text bounded by `max_bytes` (no NUL or control chars).
pub fn canonical_text<'a>(
    value: &'a Value,
    field: &str,
    max_bytes: usize,
) -> Result<&'a str, ValidationError> {
    let Some(text) = value.as_str() else {
        return Err(ValidationError::invalid_request(format!(
            "{field} must be a non-empty string"
        )));
    };
    if text.is_empty() || text.len() > max_bytes || text.contains('\0') {
        return Err(ValidationError::invalid_request(format!(
            "{field} must be a bounded non-empty string"
        )));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_manifest_cursor_requires_canonical_json_and_20_digit_range() {
        let uuid = "12345678-1234-4234-8234-123456789abc";
        let hash = "a".repeat(64);
        let good = json!(format!(
            r#"["m1","claude","src","{uuid}","00000000000000000042","{hash}"]"#
        ));
        let parsed = validate_raw_manifest_cursor(&good).unwrap().unwrap();
        assert_eq!(parsed.range_start, "00000000000000000042");
        assert_eq!(parsed.machine_id, "m1");

        // Non-canonical whitespace rejected
        let spaced = json!(format!(
            r#"["m1", "claude","src","{uuid}","00000000000000000042","{hash}"]"#
        ));
        assert_eq!(
            validate_raw_manifest_cursor(&spaced).unwrap_err().code,
            "invalid_cursor"
        );
    }

    #[test]
    fn purge_cursor_requires_both_or_neither() {
        assert_eq!(
            validate_purge_cursor(&Value::Null, &Value::Null).unwrap(),
            None
        );
        assert_eq!(
            validate_purge_cursor(&json!("raw"), &Value::Null)
                .unwrap_err()
                .code,
            "invalid_cursor"
        );
        assert_eq!(
            validate_purge_cursor(&json!("media"), &json!("abc"))
                .unwrap()
                .unwrap(),
            ("media".to_string(), "abc".to_string())
        );
    }
}
