//! What a Runtime Host builds from what the Machine Agent shipped.
//!
//! The host holds, per source epoch, the raw records of every accepted
//! envelope and each envelope's `capture.witness` fact. Rebuilding an
//! envelope's render parses the stored bytes with the captured witness and no
//! access to the laptop: no filesystem, git, clock or local state. The Phase 2
//! check of `host-normalized-transcripts.md` holds this equal to the render
//! the laptop shipped.

// The Machine Agent binary only reaches this through its tests; the hosted normalizer binary runs it.
#![allow(dead_code)]

use super::cursor::CursorRawRecord;
use super::render::{
    cursor_render_generation_id, render_generation_id, render_records_for_batch, session_facts,
    storage_v2_media_refs,
};
use super::*;
use crate::pipeline::source::{CapturedWitness, MemorySource, CAPTURE_WITNESS_FACT_KIND};
use crate::raw_records::RawRecord;

/// One source epoch's stored raw stream: accepted envelopes' records laid
/// end to end from the first shipped position.
pub(crate) struct StoredSource {
    base: u64,
    bytes: Vec<u8>,
}

impl StoredSource {
    /// Lay out byte-offset envelopes of one epoch, in range order. Refuses a
    /// gap or overlap: a host missing bytes cannot claim to rebuild.
    pub(crate) fn from_envelopes<'a>(
        envelopes: impl IntoIterator<Item = &'a StorageV2Envelope>,
    ) -> Result<Self> {
        let mut source: Option<Self> = None;
        for envelope in envelopes {
            let stored = source.get_or_insert_with(|| Self {
                base: envelope.range_start,
                bytes: Vec::new(),
            });
            let end = stored.base + stored.bytes.len() as u64;
            anyhow::ensure!(
                envelope.range_start == end,
                "stored raw is not contiguous: envelope starts at {} but stored bytes end at {end}",
                envelope.range_start
            );
            for record in &envelope.records {
                anyhow::ensure!(
                    record.source_position == stored.base + stored.bytes.len() as u64,
                    "raw record at {} is not contiguous",
                    record.source_position
                );
                stored.bytes.extend(record.bytes()?);
            }
            anyhow::ensure!(
                stored.base + stored.bytes.len() as u64 == envelope.range_end,
                "envelope records do not cover {}..{}",
                envelope.range_start,
                envelope.range_end
            );
        }
        source.context("no stored envelopes")
    }
}

/// The captured witness an envelope shipped, with blob bytes from the host's
/// content-addressed media store.
pub(crate) fn envelope_witness(
    envelope: &StorageV2Envelope,
    media: impl Fn(&str) -> Option<Vec<u8>>,
) -> Result<CapturedWitness> {
    let fact = envelope
        .facts
        .iter()
        .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
        .with_context(|| {
            format!(
                "envelope {}..{} carries no {CAPTURE_WITNESS_FACT_KIND} fact",
                envelope.range_start, envelope.range_end
            )
        })?;
    let mut witness: CapturedWitness = serde_json::from_value(fact.payload.clone())
        .context("decoding the capture witness fact")?;
    for reference in &envelope.media {
        if let Some(bytes) = media(&reference.sha256) {
            witness.media.insert(reference.sha256.clone(), bytes);
        }
    }
    Ok(witness)
}

#[derive(Debug, Serialize)]
pub(crate) struct RebuiltRender {
    /// The laptop shipped no render for this envelope, and neither does the
    /// host; `records` is then empty.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub withheld: bool,
    pub records: Vec<StorageV2RenderRecord>,
    pub session: StorageV2SessionFacts,
    pub media: Vec<StorageV2MediaRef>,
    /// Provider facts in range, without the capture witness itself.
    pub facts: Vec<StorageV2ProviderFact>,
}

/// Rebuild one byte-offset envelope's render and session facts from stored
/// raw plus its captured witness.
pub(crate) fn rebuild_envelope(
    stored: &StoredSource,
    envelope: &StorageV2Envelope,
    witness: &CapturedWitness,
) -> Result<RebuiltRender> {
    let source = MemorySource::at(
        witness.identity.clone(),
        stored.base,
        stored.bytes.as_slice(),
    );
    let mut parse_result = parser::parse_source(
        &source,
        witness,
        envelope.range_start,
        Some(envelope.range_end),
        Some(&envelope.provider),
    )?;
    parse_result.metadata.managed_binding_is_exact = witness.managed_binding_is_exact;
    let mut records = Vec::with_capacity(envelope.records.len());
    for record in &envelope.records {
        let bytes = record.bytes()?;
        records.push(RawRecord {
            range_start: record.source_position,
            range_end: record.source_position + bytes.len() as u64,
            bytes,
        });
    }
    let batch = RawRecordBatch {
        range_start: envelope.range_start,
        range_end: envelope.range_end,
        records,
        skipped: None,
    };
    let mut render_records = render_records_for_batch(&parse_result, &batch)?;
    if let Some(previous) = witness.previous_provider_session_id.as_deref() {
        let current = parse_result
            .metadata
            .provider_session_id
            .as_deref()
            .unwrap_or(&parse_result.metadata.session_id)
            .trim()
            .to_string();
        super::render::insert_conversation_reset_boundary(
            &mut render_records,
            Uuid::parse_str(&envelope.source_epoch).context("source epoch is not a UUID")?,
            envelope.range_start,
            &envelope.epoch_opened_at,
            &envelope.session_id,
            previous,
            &current,
        )?;
    }
    let session = session_facts(
        &envelope.provider,
        &parse_result.metadata,
        &render_records,
        &envelope.epoch_opened_at,
    )?;
    let media_objects = parse_result
        .media_objects
        .iter()
        .filter(|media| {
            media.source_offset >= envelope.range_start && media.source_offset < envelope.range_end
        })
        .cloned()
        .collect::<Vec<_>>();
    let facts = parse_result
        .provider_facts
        .iter()
        .filter(|fact| {
            fact.source_offset >= envelope.range_start && fact.source_offset < envelope.range_end
        })
        .map(|fact| StorageV2ProviderFact {
            kind: fact.kind.clone(),
            at: fact.at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            source_position: fact.source_offset,
            payload: fact.payload.clone(),
        })
        .collect();
    Ok(RebuiltRender {
        withheld: witness.render_withheld,
        records: if witness.render_withheld {
            Vec::new()
        } else {
            render_records
        },
        session,
        media: storage_v2_media_refs(&media_objects),
        facts,
    })
}

/// Rebuild one OpenCode envelope from the epoch's stored records through it
/// and the envelope's capture witness.
pub(crate) fn rebuild_opencode_envelope(
    stored: &[&StorageV2Envelope],
    envelope: &StorageV2Envelope,
) -> Result<RebuiltRender> {
    use super::opencode::{opencode_media_objects_for_range, opencode_provider_facts_for_range};
    let fact = envelope
        .facts
        .iter()
        .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
        .context("OpenCode envelope carries no capture witness")?;
    let witness: crate::opencode_db::OpenCodeWitness = serde_json::from_value(
        fact.payload
            .get("opencode")
            .cloned()
            .context("capture witness is not an OpenCode witness")?,
    )
    .context("decoding the OpenCode capture witness")?;
    let mut records = Vec::new();
    for stored_envelope in stored {
        for record in &stored_envelope.records {
            records.push((record.source_position, record.bytes()?));
        }
    }
    let previous_provider_session_id = witness.previous_provider_session_id.clone();
    let provider_session_id = witness.provider_session_id.clone();
    let parse = crate::opencode_db::parse_opencode_records(
        &records,
        envelope.range_start,
        envelope.range_end,
        witness,
    )?;
    let source_ordinals: Vec<(u64, u64)> = parse
        .result
        .source_lines
        .iter()
        .zip(&parse.line_ordinals)
        .map(|(line, ordinal)| (line.source_offset, *ordinal))
        .collect();
    // Rows map to the last source line at or before them (the lines alone, in
    // order); a fact may also ride a message record.
    let fact_source_ordinals: Vec<(u64, u64)> = source_ordinals
        .iter()
        .copied()
        .chain(parse.fact_ordinals.iter().copied())
        .collect();
    let mut render_records = super::render::opencode_render_records_for_range(
        &parse.result,
        &source_ordinals,
        envelope.range_start,
        envelope.range_end,
    )?;
    if let Some(previous) = previous_provider_session_id.as_deref() {
        super::render::insert_conversation_reset_boundary(
            &mut render_records,
            Uuid::parse_str(&envelope.source_epoch).context("source epoch is not a UUID")?,
            envelope.range_start,
            &envelope.epoch_opened_at,
            &envelope.session_id,
            previous,
            &provider_session_id,
        )?;
    }
    let session = session_facts(
        "opencode",
        &parse.result.metadata,
        &render_records,
        &envelope.epoch_opened_at,
    )?;
    let media_objects = opencode_media_objects_for_range(
        &parse.result,
        &source_ordinals,
        envelope.range_start,
        envelope.range_end,
    )?;
    let facts = opencode_provider_facts_for_range(
        &parse.result,
        &fact_source_ordinals,
        envelope.range_start,
        envelope.range_end,
    )?;
    Ok(RebuiltRender {
        withheld: false,
        records: render_records,
        session,
        media: storage_v2_media_refs(&media_objects),
        facts,
    })
}

/// Rebuild one Cursor store envelope from the epoch's stored envelopes up to
/// and including it, plus its capture witness.
///
/// The root order comes from the epoch's own `root_observation` record when
/// one precedes the envelope's end, with the compaction archives the witness
/// names read from the epoch's records before that end, else from the witness
/// itself. Visibility, prompt
/// authorship and turn failure are the laptop's shipped answers: the hook
/// journal and `prompt_history.json` are not raw on the host, so a change to
/// those rules still needs the laptop.
pub(crate) fn rebuild_cursor_envelope(
    stored: &[&StorageV2Envelope],
    envelope: &StorageV2Envelope,
) -> Result<RebuiltRender> {
    use super::cursor::{
        apply_cursor_thread, cursor_session_facts, render_cursor_records, CursorStoreWitness,
    };
    let fact = envelope
        .facts
        .iter()
        .find(|fact| fact.kind == CAPTURE_WITNESS_FACT_KIND)
        .context("Cursor envelope carries no capture witness")?;
    let witness: CursorStoreWitness = serde_json::from_value(
        fact.payload
            .get("cursor")
            .cloned()
            .context("capture witness is not a Cursor witness")?,
    )
    .context("decoding the Cursor capture witness")?;
    let root_ids = if !witness.root_available {
        None
    } else if let Some(ids) = witness.root_message_blob_ids.clone() {
        Some(ids)
    } else {
        let root_blob_id = witness
            .root_blob_id
            .as_deref()
            .context("Cursor witness has a root order but no root blob id")?;
        let earlier_records = || {
            stored
                .iter()
                .flat_map(|stored_envelope| stored_envelope.records.iter())
                .filter(|record| record.source_position < envelope.range_end)
        };
        let mut found = None;
        for record in earlier_records() {
            let value: Value = serde_json::from_slice(&record.bytes()?)?;
            if value.get("kind").and_then(Value::as_str) == Some("root_observation")
                && value.get("root_blob_id").and_then(Value::as_str) == Some(root_blob_id)
            {
                let encoded = value
                    .get("root_blob_bytes_b64")
                    .and_then(Value::as_str)
                    .context("root observation has no bytes")?;
                found = Some(BASE64_STANDARD.decode(encoded)?);
                break;
            }
        }
        let bytes = found.with_context(|| {
            format!(
                "no stored root observation for {root_blob_id} before {}",
                envelope.range_end
            )
        })?;
        let root_ids = crate::cursor_store::parse_root_message_blob_ids(&bytes)?;
        let mut archive_bytes: HashMap<&str, Vec<u8>> = HashMap::new();
        if !witness.compaction_archives.is_empty() {
            // A capture records the archives ahead of the root observation
            // that names them, so the walk ends early in the epoch.
            for record in earlier_records() {
                if archive_bytes.len() == witness.compaction_archives.len() {
                    break;
                }
                let value: Value = serde_json::from_slice(&record.bytes()?)?;
                if !matches!(
                    value.get("kind").and_then(Value::as_str),
                    Some("blob" | "root_reference")
                ) {
                    continue;
                }
                let Some(archive_id) =
                    value.get("blob_id").and_then(Value::as_str).and_then(|id| {
                        witness
                            .compaction_archives
                            .iter()
                            .find(|archive| archive.as_str() == id)
                    })
                else {
                    continue;
                };
                let encoded = value
                    .get("blob_bytes_b64")
                    .and_then(Value::as_str)
                    .context("stored Cursor blob record has no bytes")?;
                archive_bytes.insert(archive_id.as_str(), BASE64_STANDARD.decode(encoded)?);
            }
        }
        let archives = witness
            .compaction_archives
            .iter()
            .map(|archive_id| {
                let bytes = archive_bytes.get(archive_id.as_str()).with_context(|| {
                    format!(
                        "no stored Cursor compaction archive {archive_id} before {}",
                        envelope.range_end
                    )
                })?;
                crate::cursor_store::parse_compaction_archive(bytes)
            })
            .collect::<Result<Vec<_>>>()?;
        Some(crate::cursor_store::cursor_conversation_order(
            &archives, &root_ids,
        ))
    };
    let selected = envelope
        .records
        .iter()
        .map(|record| {
            Ok(CursorRawRecord {
                source_position: record.source_position,
                bytes: record.bytes()?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let started_at_us = DateTime::parse_from_rfc3339(&witness.started_at)
        .context("Cursor witness started_at is not RFC 3339")?
        .timestamp_micros();
    let mut records = render_cursor_records(
        root_ids.as_deref(),
        &selected,
        started_at_us,
        &witness.render,
    )?;
    if let Some(previous) = witness.previous_provider_session_id.as_deref() {
        super::render::insert_conversation_reset_boundary(
            &mut records,
            Uuid::parse_str(&envelope.source_epoch).context("source epoch is not a UUID")?,
            envelope.range_start,
            &envelope.epoch_opened_at,
            &envelope.session_id,
            previous,
            &witness.conversation_uuid,
        )?;
    }
    apply_cursor_thread(&mut records, &witness);
    let session = cursor_session_facts(&witness, !records.is_empty())?;
    Ok(RebuiltRender {
        // The laptop ships a Cursor store render only when it has records.
        withheld: records.is_empty(),
        records,
        session,
        // Cursor ships no provider facts beyond its capture witness.
        media: Vec::new(),
        facts: Vec::new(),
    })
}

/// One source epoch as a Runtime Host stores it: its accepted envelopes in
/// range order, each with its raw records and its facts (the capture witness
/// among them), plus the media bytes those envelopes reference.
#[derive(Debug, Deserialize)]
pub(crate) struct EpochRequest {
    #[serde(default)]
    pub id: Value,
    pub provider: String,
    pub session_id: String,
    pub source_epoch: String,
    pub epoch_opened_at: String,
    pub range_kind: String,
    pub envelopes: Vec<StoredEnvelope>,
    /// Media bytes by sha256, base64.
    #[serde(default)]
    pub media: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StoredEnvelope {
    pub range_start: u64,
    pub range_end: u64,
    pub records: Vec<StorageV2Record>,
    #[serde(default)]
    pub facts: Vec<StorageV2ProviderFact>,
    #[serde(default)]
    pub media: Vec<StorageV2MediaRef>,
}

/// The rebuild of each envelope of an epoch, or why one could not be rebuilt
/// (an envelope from an engine that shipped no capture witness, for one).
#[derive(Debug, Serialize)]
pub(crate) struct EpochRender {
    pub range_start: u64,
    pub range_end: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render: Option<RebuiltRender>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl EpochRequest {
    fn envelopes(&self) -> Vec<StorageV2Envelope> {
        self.envelopes
            .iter()
            .map(|stored| StorageV2Envelope {
                protocol_version: 2,
                tenant_id: String::new(),
                machine_id: String::new(),
                session_id: self.session_id.clone(),
                provider: self.provider.clone(),
                opaque_source_id: String::new(),
                source_epoch: self.source_epoch.clone(),
                predecessor_source_epoch: None,
                epoch_opened_at: self.epoch_opened_at.clone(),
                range_kind: self.range_kind.clone(),
                range_start: stored.range_start,
                range_end: stored.range_end,
                render: None,
                media: stored.media.clone(),
                session: StorageV2SessionFacts {
                    provider_session_id: None,
                    environment: String::new(),
                    project: None,
                    cwd: None,
                    git_repo: None,
                    git_branch: None,
                    provider_version: None,
                    started_at: String::new(),
                    last_activity_at: String::new(),
                    ended_at: None,
                    origin_kind: None,
                    hidden_from_default_timeline: false,
                    launch_actor: None,
                    launch_surface: None,
                    is_subagent: false,
                    parent_provider_session_id: None,
                    parent_tool_call_id: None,
                    workflow_run_id: None,
                    parent_longhouse_session_id: None,
                },
                records: stored.records.clone(),
                facts: stored.facts.clone(),
                expected_envelope_id: String::new(),
            })
            .collect()
    }
}

/// A launcher's label applies the same way whatever the provider: the laptop
/// applied it in `persist_prepared`, the host applies it here.
pub(crate) fn with_witness_label(
    envelope: &StorageV2Envelope,
    rebuilt: Result<RebuiltRender>,
) -> Result<RebuiltRender> {
    rebuilt.map(|mut render| {
        crate::launch_label::apply_from_witness(envelope, &mut render.session);
        render
    })
}

/// Rebuild every envelope of one stored epoch. The epoch's bytes are laid
/// out once; each envelope parses its own range of them.
pub(crate) fn rebuild_epoch(request: &EpochRequest) -> Result<Vec<EpochRender>> {
    let envelopes = request.envelopes();
    let media: HashMap<String, Vec<u8>> = request
        .media
        .iter()
        .filter_map(|(sha, encoded)| {
            BASE64_STANDARD
                .decode(encoded)
                .ok()
                .map(|bytes| (sha.clone(), bytes))
        })
        .collect();
    let provider = request.provider.to_ascii_lowercase();
    let byte_offset = request.range_kind == "byte_offset";
    let stored = if byte_offset {
        Some(StoredSource::from_envelopes(envelopes.iter())?)
    } else {
        None
    };
    let mut out = Vec::with_capacity(envelopes.len());
    for (index, envelope) in envelopes.iter().enumerate() {
        let rebuilt = with_witness_label(
            envelope,
            (|| -> Result<RebuiltRender> {
                if let Some(stored) = stored.as_ref() {
                    let witness = envelope_witness(envelope, |sha| media.get(sha).cloned())?;
                    rebuild_envelope(stored, envelope, &witness)
                } else {
                    let through: Vec<&StorageV2Envelope> = envelopes[..=index].iter().collect();
                    match provider.as_str() {
                        "opencode" => rebuild_opencode_envelope(&through, envelope),
                        "cursor" => rebuild_cursor_envelope(&through, envelope),
                        other => anyhow::bail!("no record-ordinal rebuild for provider {other}"),
                    }
                }
            })(),
        );
        out.push(match rebuilt {
            Ok(render) => EpochRender {
                range_start: envelope.range_start,
                range_end: envelope.range_end,
                render: Some(render),
                error: None,
            },
            Err(error) => EpochRender {
                range_start: envelope.range_start,
                range_end: envelope.range_end,
                render: None,
                error: Some(format!("{error:#}")),
            },
        });
    }
    Ok(out)
}

/// The render generation a host rebuild of this epoch belongs to: the same
/// identity the Machine Agent's shipper mints for this kind of source, so a
/// host render and a laptop render at one revision land in one generation.
pub(crate) fn epoch_generation(request: &EpochRequest) -> Option<Value> {
    let provider = request.provider.to_ascii_lowercase();
    if request.range_kind != "byte_offset" && provider == "cursor" {
        return Some(serde_json::json!({
            "generation_id": cursor_render_generation_id(&request.session_id).to_string(),
            "parser_revision": CURSOR_PARSER_REVISION,
            "ordering_revision": "cursor-root-order-v1",
        }));
    }
    let session = Uuid::parse_str(&request.session_id).ok()?;
    Some(serde_json::json!({
        "generation_id": render_generation_id(session).to_string(),
        "parser_revision": PARSER_REVISION,
        "ordering_revision": ORDERING_REVISION,
    }))
}

/// The Runtime Host's normalizer process: one JSON request per line on
/// stdin, one JSON response per line on stdout, until stdin closes. A request
/// that fails or panics answers with an error and the worker keeps serving.
pub(crate) fn serve_normalize_worker(
    input: impl std::io::BufRead,
    mut output: impl std::io::Write,
) -> Result<()> {
    for line in input.lines() {
        let line = line.context("reading a normalize request")?;
        if line.trim().is_empty() {
            continue;
        }
        let mut generation = Value::Null;
        let mut response = match serde_json::from_str::<EpochRequest>(&line) {
            Err(error) => {
                serde_json::json!({ "id": Value::Null, "error": format!("bad request: {error}") })
            }
            Ok(request) => {
                generation = epoch_generation(&request).unwrap_or(Value::Null);
                let started = std::time::Instant::now();
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rebuild_epoch(&request)
                })) {
                    Ok(Ok(envelopes)) => serde_json::json!({
                        "id": request.id,
                        "envelopes": envelopes,
                        "elapsed_us": started.elapsed().as_micros() as u64,
                    }),
                    Ok(Err(error)) => {
                        serde_json::json!({ "id": request.id, "error": format!("{error:#}") })
                    }
                    Err(_) => {
                        serde_json::json!({ "id": request.id, "error": "normalizer panicked" })
                    }
                }
            }
        };
        // Every answer names the revision, so a caller learns it from a probe
        // before it has anything to rebuild.
        response["revision"] = Value::from(normalizer_revision());
        // And, for any request it could read, the generation a host render of
        // that source belongs to, even when there was nothing to rebuild.
        if !generation.is_null() {
            response["generation"] = generation;
        }
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}
