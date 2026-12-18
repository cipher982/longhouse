//! Filesystem & zstd I/O facade for immutable storage-v2 render and raw objects.
//!
//! All pure decoding, cursor codecs, content cleaning, tool presentation,
//! workspace projection, lite slicing, and export formatting live in
//! `longhouse_catalog_core::transcript` and are re-exported here.

pub use longhouse_catalog_core::transcript::*;

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

// ---------------------------------------------------------------------------
// Path traversal validation & immutable zstd object reading
// ---------------------------------------------------------------------------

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
    let path = match safe_object_path(objects_root, object_path, Some(expected_object_hash)) {
        Err(missing @ ObjectReadError::NotFound(_)) => {
            return longhouse_pack::read_packed(objects_root, object_path, max_bytes).map_err(
                |err| {
                    if longhouse_pack::is_missing(&err) {
                        missing
                    } else {
                        ObjectReadError::CorruptPayload(format!(
                            "cannot read packed {object_path}: {err}"
                        ))
                    }
                },
            );
        }
        result => result?,
    };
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
// I/O unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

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
}
