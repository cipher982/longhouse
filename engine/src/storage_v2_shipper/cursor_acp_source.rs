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
    let session_uuid =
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
    let source_bytes = raw_bytes.concat();
    let source_identity = crate::pipeline::source::SourceIdentity {
        format: crate::pipeline::source::SourceFormat::Jsonl,
        location_session_id: session_id.to_string(),
        workflow_run_id: None,
        codex_rollout: false,
        label: path_text.to_string(),
    };
    let mem_source = crate::pipeline::source::MemorySource::at(
        source_identity.clone(),
        batch.range_start,
        source_bytes.as_slice(),
    );
    let witness = crate::pipeline::source::CapturedWitness {
        identity: source_identity,
        fallback_time: observed_at,
        subagent_meta: None,
        antigravity_child: None,
        cursor_transcript_timestamps: None,
        workspace: None,
        git: Vec::new(),
        previous_provider_session_id: None,
        managed_binding_is_exact: true,
        render_withheld: false,
        media_files: std::collections::BTreeMap::new(),
        media: std::collections::HashMap::new(),
    };
    let parse_result = crate::pipeline::parser::parse_source(
        &mem_source,
        &witness,
        batch.range_start,
        Some(batch.range_end),
        Some("cursor"),
    )?;
    let (render, event_count, has_reply_evidence, facts, session) =
        if !parse_result.events.is_empty() || !parse_result.provider_facts.is_empty() {
            let render_records = render_records_for_batch(&parse_result, &batch)?;
            let reply_evidence = render_records.iter().any(|record| {
                record.role == "assistant"
                    && record
                        .content_text
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty())
            });
            let mut session = session_facts(
                "cursor",
                &parse_result.metadata,
                &render_records,
                &resolution.opened_at,
            )?;
            session.origin_kind = Some("cursor_acp".to_string());
            // The transcript names no provider session, so session_facts falls
            // back to the Longhouse session id. The host resumes the next turn
            // with the newest provider_session_id alias, and `cursor-agent acp`
            // answers session/load for a Longhouse id with "Session not found".
            // The real ACP session id is on the run's turn claim; before the
            // claim has it, ship no id rather than a wrong one.
            session.provider_session_id = acp_session_id_for_run(run_id);
            let mut facts = parse_result
                .provider_facts
                .iter()
                .map(|fact| StorageV2ProviderFact {
                    kind: fact.kind.clone(),
                    at: fact.at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                    source_position: fact.source_offset,
                    payload: fact.payload.clone(),
                })
                .collect::<Vec<_>>();
            facts.insert(0, capture_witness_fact(&witness, batch.range_start)?);
            let count = render_records.len();
            let render = Some(StorageV2Render {
                generation_id: render_generation_id(session_uuid).to_string(),
                parser_revision: crate::normalize::PARSER_REVISION.to_string(),
                ordering_revision: crate::normalize::ORDERING_REVISION.to_string(),
                records: render_records,
            });
            (render, count, reply_evidence, facts, session)
        } else {
            (
                None,
                0,
                false,
                Vec::new(),
                StorageV2SessionFacts {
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
            )
        };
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
            render,
            media: Vec::new(),
            session,
            records: batch
                .records
                .into_iter()
                .map(|record| StorageV2Record::from_bytes(record.range_start, record.bytes))
                .collect(),
            facts,
            expected_envelope_id: hex_hash(storage_v2_contract::envelope_id(&identity)?),
        },
        source_epoch: resolution.source_epoch,
        range_start: batch.range_start,
        range_end: batch.range_end,
        event_count,
        has_reply_evidence,
        raw_bytes: batch.range_end - batch.range_start,
        has_more: batch.range_end < source_len,
        media_objects: Vec::new(),
    };
    persist_prepared(conn, &path_text, prepared).map(Some)
}

/// The `cursor-agent acp` session id the engine recorded for this run when the
/// handshake answered (`turn_claims::mark_spawned_invocation`), or `None` before
/// that or when no claim exists.
fn acp_session_id_for_run(run_id: &str) -> Option<String> {
    acp_session_id_in(&crate::turn_claims::default_registry().ok()?, run_id)
}

fn acp_session_id_in(
    registry: &crate::turn_claims::TurnClaimRegistry,
    run_id: &str,
) -> Option<String> {
    registry
        .peek(run_id)
        .ok()
        .flatten()?
        .provider_thread_id
        .filter(|id| !id.trim().is_empty())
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
        big.extend(std::iter::repeat_n(b'q', 5 * 1024 * 1024));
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

    #[test]
    fn acp_source_ships_the_acp_session_id_from_the_turn_claim_never_the_longhouse_id() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(dir.path().join("turn-claims"));
        let run_id = "019c638d-0000-0000-0000-0000000000b1";
        let session_id = "019c638d-0000-0000-0000-0000000000b2";
        let thread_id = "019c638d-0000-0000-0000-0000000000b3";
        let acp_session = "d7de9c45-d3a8-4415-b3fd-cc1180af1c09";

        assert_eq!(acp_session_id_in(&registry, run_id), None);
        registry
            .claim(run_id, session_id, thread_id, None, None, "cursor")
            .unwrap();
        assert_eq!(acp_session_id_in(&registry, run_id), None);
        registry
            .mark_spawned_invocation(
                run_id,
                4242,
                4242,
                None,
                crate::cursor_acp::CURSOR_ACP_ADAPTER,
                "launch",
                Some(acp_session),
                "stdout",
                "stderr",
                serde_json::json!({}),
            )
            .unwrap();
        assert_eq!(
            acp_session_id_in(&registry, run_id).as_deref(),
            Some(acp_session)
        );
    }
}
