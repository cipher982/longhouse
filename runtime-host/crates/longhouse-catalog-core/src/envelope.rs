//! Pure storage-v2 envelope identity, lineage extraction, and path identity helpers.
//!
//! Mirrors `zerg/provider_contract/storage_envelope_contract.py`,
//! `zerg/storage_v2/row_identity.py`, and pure helpers from
//! `zerg/catalogd/store_mixins/_storage_render.py` & `_provider_facts.py`.

use std::collections::HashSet;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const ENVELOPE_DOMAIN: &[u8] = b"longhouse-envelope-v2\0";
const SESSION_READ_DELEGATION_FACT_LIMIT: usize = 64;

#[derive(Debug, Clone)]
pub struct EnvelopeIdentity<'a> {
    pub tenant_id: &'a str,
    pub machine_id: &'a str,
    pub provider: &'a str,
    pub opaque_source_id: &'a str,
    pub source_epoch: Uuid,
    pub range_kind: &'a str,
    pub range_start: u64,
    pub range_end: u64,
    pub record_hashes: &'a [[u8; 32]],
}

pub fn is_valid_storage_provider(provider: &str) -> bool {
    let bytes = provider.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn push_len_prefixed_u32(buf: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "field exceeds u32 bytes".to_string())?;
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(bytes);
    Ok(())
}

/// Byte-exact v2 envelope preimage matching `storage_envelope_contract.encode_envelope_preimage`.
pub fn encode_envelope_preimage(identity: &EnvelopeIdentity<'_>) -> Result<Vec<u8>, String> {
    if !is_valid_storage_provider(identity.provider) {
        return Err("provider must be canonical lowercase ASCII".to_string());
    }
    let range_kind_code: u8 = match identity.range_kind {
        "byte_offset" => 1,
        "record_ordinal" => 2,
        _ => return Err("unsupported range_kind".to_string()),
    };
    if identity.range_start > identity.range_end {
        return Err("range must be an unsigned [start, end) interval".to_string());
    }
    let record_count = u32::try_from(identity.record_hashes.len())
        .map_err(|_| "record count exceeds u32".to_string())?;
    if identity.range_start == identity.range_end && !identity.record_hashes.is_empty() {
        return Err("an empty range cannot contain records".to_string());
    }
    if identity.range_start < identity.range_end && identity.record_hashes.is_empty() {
        return Err("a non-empty range must contain records".to_string());
    }

    let mut preimage = Vec::with_capacity(128 + identity.record_hashes.len() * 32);
    preimage.extend_from_slice(ENVELOPE_DOMAIN);
    push_len_prefixed_u32(&mut preimage, identity.tenant_id.as_bytes())?;
    push_len_prefixed_u32(&mut preimage, identity.machine_id.as_bytes())?;
    push_len_prefixed_u32(&mut preimage, identity.provider.as_bytes())?;
    push_len_prefixed_u32(&mut preimage, identity.opaque_source_id.as_bytes())?;
    preimage.extend_from_slice(identity.source_epoch.as_bytes());
    preimage.push(range_kind_code);
    preimage.extend_from_slice(&identity.range_start.to_be_bytes());
    preimage.extend_from_slice(&identity.range_end.to_be_bytes());
    preimage.extend_from_slice(&record_count.to_be_bytes());
    for h in identity.record_hashes {
        preimage.extend_from_slice(h);
    }
    Ok(preimage)
}

/// SHA-256 hex digest of `encode_envelope_preimage`.
pub fn compute_envelope_id(identity: &EnvelopeIdentity<'_>) -> Result<String, String> {
    let preimage = encode_envelope_preimage(identity)?;
    let digest = Sha256::digest(&preimage);
    Ok(hex_lower(&digest))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// Zero-padded 20-digit decimal string matching `_u64_key`.
pub fn u64_key(value: u64) -> String {
    format!("{value:020}")
}

/// Mirrors `cursor_store_session_id`: `uuid5(NAMESPACE_URL, f"cursor:{conversation_id}")`.
pub fn cursor_store_session_id(conversation_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("cursor:{conversation_id}").as_bytes(),
    )
    .hyphenated()
    .to_string()
}

/// Pure POSIX `os.path.normpath` matching Python's `posixpath.normpath`.
pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut new_comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && new_comps.is_empty())
            || new_comps.last().copied() == Some("..")
        {
            new_comps.push(comp);
        } else if !new_comps.is_empty() {
            new_comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&new_comps.join("/"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

/// Mirrors `_opaque_source_ids_for_path` in `_storage_render.py`.
pub fn opaque_source_ids_for_path(source_path: &str) -> Vec<String> {
    if source_path.is_empty() || !source_path.starts_with('/') {
        return Vec::new();
    }
    let norm = posix_normpath(source_path);
    let mut identities = Vec::new();
    for candidate in [source_path, norm.as_str()] {
        let digest = hex_lower(&Sha256::digest(candidate.as_bytes()));
        let identity = format!("path-sha256:{digest}");
        if !identities.contains(&identity) {
            identities.push(identity);
        }
    }
    identities
}

/// Mirrors `_normalized_parent_source_id`.
pub fn normalized_parent_source_id(source_path: &str) -> Option<String> {
    opaque_source_ids_for_path(source_path).pop()
}

/// Mirrors `zerg.storage_v2.row_identity.primary_source`: `(machine_id, opaque_source_id)`.
pub fn primary_source_from_order_key(first_order_key: Option<&str>) -> Option<(String, String)> {
    let raw = first_order_key?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let arr = parsed.as_array()?;
    if arr.len() != 7 {
        return None;
    }
    let machine_id = arr[1].as_str()?;
    let opaque_source_id = arr[3].as_str()?;
    Some((machine_id.to_string(), opaque_source_id.to_string()))
}

#[derive(Debug, Clone)]
pub struct SpawnChildPayload {
    pub provider_session_id: String,
    pub parent_tool_call_id: Option<String>,
    pub parent_session_id_meta: Option<String>,
}

/// Mirrors `_spawn_child_payloads` in `_provider_facts.py`.
pub fn spawn_child_payloads(provider_facts: &[Value]) -> Vec<SpawnChildPayload> {
    let mut out = Vec::new();
    for fact in provider_facts {
        if fact.get("kind").and_then(Value::as_str) != Some("delegation.spawn") {
            continue;
        }
        let Some(payload) = fact.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let Some(children) = payload.get("children").and_then(Value::as_array) else {
            continue;
        };
        for child in children {
            let Some(cobj) = child.as_object() else {
                continue;
            };
            let Some(psid) = cobj.get("provider_session_id").and_then(Value::as_str) else {
                continue;
            };
            let parent_tool_call_id = cobj
                .get("parent_tool_call_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let parent_session_id_meta = cobj
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("parentSessionId"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            out.push(SpawnChildPayload {
                provider_session_id: psid.to_string(),
                parent_tool_call_id,
                parent_session_id_meta,
            });
            if out.len() >= SESSION_READ_DELEGATION_FACT_LIMIT {
                return out;
            }
        }
    }
    out
}

/// Mirrors `_delegation_native_ids` in `_provider_facts.py`.
pub fn delegation_native_ids(
    provider_facts: &[Value],
    session_facts: &Map<String, Value>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut push_id = |val: Option<&str>| {
        if let Some(s) = val.map(str::trim).filter(|s| !s.is_empty()) {
            if !ids.iter().any(|existing| existing == s) {
                ids.push(s.to_string());
            }
        }
    };
    push_id(
        session_facts
            .get("provider_session_id")
            .and_then(Value::as_str),
    );
    for fact in provider_facts {
        if fact.get("kind").and_then(Value::as_str) == Some("delegation.metadata") {
            push_id(
                fact.get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("provider_session_id"))
                    .and_then(Value::as_str),
            );
        }
    }
    for child in spawn_child_payloads(provider_facts) {
        push_id(child.parent_session_id_meta.as_deref());
    }
    ids
}

/// Mirrors `_delegation_parent_id` in `_provider_facts.py`.
pub fn delegation_parent_id(
    provider_facts: &[Value],
    session_facts: &Map<String, Value>,
) -> Option<String> {
    let explicit = session_facts
        .get("parent_provider_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut candidates: HashSet<String> = HashSet::new();
    for fact in provider_facts {
        if fact.get("kind").and_then(Value::as_str) == Some("delegation.metadata") {
            if let Some(s) = fact
                .get("payload")
                .and_then(Value::as_object)
                .and_then(|p| p.get("parent_provider_session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                candidates.insert(s.to_string());
            }
        }
    }
    if let Some(exp) = explicit {
        if candidates.is_empty() || (candidates.len() == 1 && candidates.contains(&exp)) {
            Some(exp)
        } else {
            None
        }
    } else if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_u64_key_and_normpath() {
        assert_eq!(u64_key(42), "00000000000000000042");
        assert_eq!(posix_normpath("/a/b/../c//d/."), "/a/c/d");
        assert_eq!(posix_normpath("//a/b"), "//a/b");
        assert_eq!(posix_normpath("///a/b"), "/a/b");
    }

    #[test]
    fn test_envelope_id_and_primary_source() {
        let rec_hash: [u8; 32] = Sha256::digest(b"hello\n").into();
        let epoch = Uuid::parse_str("018f0c3a-7b2d-7f10-8a11-123456789abc").unwrap();
        let id = EnvelopeIdentity {
            tenant_id: "tenant-a",
            machine_id: "cinder",
            provider: "claude",
            opaque_source_id: "history.jsonl",
            source_epoch: epoch,
            range_kind: "byte_offset",
            range_start: 0,
            range_end: 6,
            record_hashes: &[rec_hash],
        };
        let env_id = compute_envelope_id(&id).unwrap();
        assert_eq!(env_id.len(), 64);

        let ps = primary_source_from_order_key(Some(
            r#"[1700000000000000,"cinder","claude","history.jsonl","018f0c3a-7b2d-7f10-8a11-123456789abc",0,0]"#,
        ));
        assert_eq!(ps, Some(("cinder".to_string(), "history.jsonl".to_string())));
    }

    #[test]
    fn test_delegation_native_and_parent_ids() {
        let mut sf = Map::new();
        sf.insert("provider_session_id".to_string(), json!("ps-1"));
        let facts = vec![
            json!({"kind": "delegation.metadata", "payload": {"provider_session_id": "ps-2", "parent_provider_session_id": "par-1"}}),
            json!({"kind": "delegation.spawn", "payload": {"children": [{"provider_session_id": "ch-1", "metadata": {"parentSessionId": "ps-3"}}]}}),
        ];
        assert_eq!(delegation_native_ids(&facts, &sf), vec!["ps-1", "ps-2", "ps-3"]);
        assert_eq!(delegation_parent_id(&facts, &sf), Some("par-1".to_string()));
    }
}
