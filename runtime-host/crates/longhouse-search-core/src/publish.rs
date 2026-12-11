//! Canonical JSON and deterministic SHA-256 hashes matching Python `searchd/store.py` byte-for-byte.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const OBJECT_SET_DOMAIN: &[u8] = b"longhouse-search-object-set-v1\0";

/// Compute `object_set_hash` identically to `store.py::_object_set_hash`.
pub fn object_set_hash(object_ids: &[String]) -> String {
    let mut sorted: Vec<&str> = object_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(OBJECT_SET_DOMAIN);
    for id in sorted {
        hasher.update(id.as_bytes());
    }
    hex_lower(&hasher.finalize())
}

/// Produce compact sorted-key UTF-8 JSON matching Python `json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            // serde_json::to_string produces compact UTF-8 JSON string without escaping non-ASCII.
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(encoded_k) = serde_json::to_string(k) {
                    out.push_str(&encoded_k);
                }
                out.push(':');
                write_canonical(&map[*k], out);
            }
            out.push('}');
        }
    }
}

/// Compute `object_projection_hash` over the exact 8 immutable fields
/// (`session_id`, `generation_id`, `object_id`, `provider`, `machine_id`,
/// `opaque_source_id`, `source_epoch`, `records` without `interaction_kind`/`tool_input_text`),
/// matching Python `store.py::_object_projection_hash` byte-for-byte.
pub fn object_projection_hash(payload: &Map<String, Value>) -> String {
    let mut normalized = Map::new();
    for key in [
        "session_id",
        "generation_id",
        "object_id",
        "provider",
        "machine_id",
        "opaque_source_id",
        "source_epoch",
    ] {
        if let Some(v) = payload.get(key) {
            normalized.insert(key.to_string(), v.clone());
        }
    }
    if let Some(Value::Array(records)) = payload.get("records") {
        let cleaned: Vec<Value> = records
            .iter()
            .map(|rec| match rec {
                Value::Object(m) => {
                    let mut c = m.clone();
                    c.remove("interaction_kind");
                    c.remove("tool_input_text");
                    Value::Object(c)
                }
                other => other.clone(),
            })
            .collect();
        normalized.insert("records".to_string(), Value::Array(cleaned));
    }
    let canon = canonical_json(&Value::Object(normalized));
    let digest = Sha256::digest(canon.as_bytes());
    hex_lower(&digest)
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_sorts_keys_recursively() {
        let v = json!({"b": 1, "a": {"z": true, "y": "café"}});
        assert_eq!(canonical_json(&v), r#"{"a":{"y":"café","z":true},"b":1}"#);
    }

    #[test]
    fn object_set_hash_is_order_independent() {
        let a = object_set_hash(&["bbb".into(), "aaa".into()]);
        let b = object_set_hash(&["aaa".into(), "bbb".into()]);
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
    }
}
