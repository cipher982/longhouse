//! The Cursor ACP transcript source.

use super::*;

pub(crate) fn prepare_next_cursor_acp_envelope(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    path: &Path,
) -> Result<Option<PreparedStorageV2Envelope>> {
    let session_id = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
        .context("Cursor ACP source path has no managed session directory")?;
    Uuid::parse_str(session_id).context("Cursor ACP source session id is not a UUID")?;
    let run_id = path
        .file_stem()
        .and_then(|v| v.to_str())
        .context("Cursor ACP source path has no run id")?;
    let opaque_source_id = format!("cursor-acp-v1:{session_id}:{run_id}");
    let canonical_path = stable_source_path(path);
    let path_text = canonical_path.to_string_lossy();
    if let Some(pending) = load_pending_for_source(conn, "cursor", &opaque_source_id)? {
        return Ok(Some(pending));
    }
    let resolution = source_epoch::observe_file(
        conn,
        "cursor",
        &opaque_source_id,
        path,
        SourceLane::Durable,
        0,
        None,
        Some(session_id),
        SourceChangeHint::None,
    )?;
    let position = source_epoch::lane_position(conn, resolution.source_epoch, SourceLane::Durable)?;
    let source_len = std::fs::metadata(path)?.len();
    if position >= source_len {
        return Ok(None);
    }
    let maximum_record_bytes = usize::try_from(capabilities.max_raw_record_bytes)
        .context("storage-v2 raw record limit exceeds usize")?;
    // A line over the host's limit ships as a same-length stand-in instead of
    // holding the rest of the run behind it (raw_records::SkippedRecord).
    let Some(batch) = read_next_raw_batch_handling_oversized(
        path,
        RawSourceFraming::LfDelimited,
        position,
        MAX_RAW_BATCH_BYTES,
        maximum_record_bytes,
        OversizedRecords::Substitute,
    )?
    else {
        return Ok(None);
    };
    if let Some(skipped) = batch.skipped {
        if skipped_source_record::record(
            conn,
            resolution.source_epoch,
            "cursor",
            &path_text,
            skipped,
        )? {
            tracing::warn!(
                path = %path.display(),
                source_epoch = %resolution.source_epoch,
                range_start = skipped.start,
                skipped_bytes = skipped.len(),
                maximum_record_bytes,
                "Cursor ACP record exceeds the host's record limit; shipping a stand-in in its place"
            );
        }
    }
    let raw_bytes: Vec<Vec<u8>> = batch
        .records
        .iter()
        .map(|record| record.bytes.clone())
        .collect();
    let identity = EnvelopeIdentity {
        tenant_id: capabilities.tenant_id.clone(),
        machine_id: capabilities.machine_id.clone(),
        provider: "cursor".to_string(),
        opaque_source_id: opaque_source_id.clone(),
        source_epoch: resolution.source_epoch,
        range_kind: RangeKind::ByteOffset,
        range_start: batch.range_start,
        range_end: batch.range_end,
        record_hashes: storage_v2_contract::hash_records(&raw_bytes),
    };
    let observed_at = DateTime::parse_from_rfc3339(&resolution.opened_at)
        .expect("source epoch opened_at is generated internally")
        .with_timezone(&Utc);
    let prepared = PreparedStorageV2Envelope {
        envelope: StorageV2Envelope {
            protocol_version: 2,
            tenant_id: capabilities.tenant_id.clone(),
            machine_id: capabilities.machine_id.clone(),
            session_id: session_id.to_string(),
            provider: "cursor".to_string(),
            opaque_source_id,
            source_epoch: resolution.source_epoch.to_string(),
            predecessor_source_epoch: resolution.predecessor_epoch.map(|v| v.to_string()),
            epoch_opened_at: resolution.opened_at,
            range_kind: "byte_offset".to_string(),
            range_start: batch.range_start,
            range_end: batch.range_end,
            render: None,
            media: Vec::new(),
            session: StorageV2SessionFacts {
                provider_session_id: None,
                environment: "local".to_string(),
                project: None,
                cwd: None,
                git_repo: None,
                git_branch: None,
                provider_version: None,
                started_at: observed_at.to_rfc3339(),
                last_activity_at: observed_at.to_rfc3339(),
                ended_at: None,
                origin_kind: Some("cursor_acp".to_string()),
                hidden_from_default_timeline: false,
                launch_actor: None,
                launch_surface: None,
                // Cursor stores no subagent lineage.
                is_subagent: false,
                parent_provider_session_id: None,
                parent_tool_call_id: None,
                workflow_run_id: None,
                parent_longhouse_session_id: None,
            },
            records: batch
                .records
                .into_iter()
                .map(|record| StorageV2Record::from_bytes(record.range_start, record.bytes))
                .collect(),
            facts: Vec::new(),
            expected_envelope_id: hex_hash(storage_v2_contract::envelope_id(&identity)?),
        },
        source_epoch: resolution.source_epoch,
        range_start: batch.range_start,
        range_end: batch.range_end,
        event_count: 0,
        has_reply_evidence: false,
        raw_bytes: batch.range_end - batch.range_start,
        has_more: batch.range_end < source_len,
        media_objects: Vec::new(),
    };
    persist_prepared(conn, &path_text, prepared).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db::open_db;

    #[test]
    fn an_oversized_acp_line_ships_as_a_stand_in_and_the_run_keeps_shipping() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("019c638d-0000-0000-0000-0000000000a1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("run-1.jsonl");
        let before = b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\"}\n".to_vec();
        let mut big = b"{\"jsonrpc\":\"2.0\",\"result\":\"".to_vec();
        big.extend(std::iter::repeat(b'q').take(5 * 1024 * 1024));
        big.extend_from_slice(b"\"}\n");
        let after = b"{\"jsonrpc\":\"2.0\",\"method\":\"after\"}\n".to_vec();
        let body = [before.clone(), big.clone(), after.clone()].concat();
        std::fs::write(&path, &body).unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let caps = super::super::tests::capabilities(); // 4 MiB records

        let mut shipped_through = 0;
        let mut stored = Vec::new();
        for _ in 0..8 {
            match prepare_next_cursor_acp_envelope(&mut conn, &caps, &path).unwrap() {
                Some(prepared) => {
                    assert_eq!(prepared.range_start, shipped_through);
                    for record in &prepared.envelope.records {
                        stored.extend(record.bytes().unwrap());
                    }
                    shipped_through = prepared.range_end;
                    pending_source_envelope::acknowledge_and_delete(
                        &mut conn,
                        prepared.source_epoch,
                        &prepared.envelope.expected_envelope_id,
                        prepared.range_start,
                        prepared.range_end,
                    )
                    .unwrap();
                }
                None => break,
            }
        }
        assert_eq!(shipped_through, body.len() as u64);
        assert_eq!(stored.len(), body.len());
        assert!(stored.starts_with(&before));
        assert!(stored.ends_with(&after));
        assert!(!stored.contains(&b'q'));
        assert_eq!(
            pending_source_envelope::snapshot(&conn)
                .unwrap()
                .skipped_record_count,
            1
        );
    }
}
