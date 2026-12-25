//! What a Runtime Host builds from what the Machine Agent shipped.
//!
//! The host holds, per source epoch, the raw records of every accepted
//! envelope and each envelope's `capture.witness` fact. Rebuilding an
//! envelope's render parses the stored bytes with the captured witness and no
//! access to the laptop: no filesystem, git, clock or local state. The
//! fixture tests in `storage_v2_shipper/rebuild_tests.rs` hold this equal to the
//! render the laptop shipped (every fixture, shipped whole and in small
//! envelopes; stripping the witness or media fails them).

// The Machine Agent binary only reaches this through its tests; the hosted normalizer binary runs it.
#![allow(dead_code)]

use super::cursor::CursorRawRecord;
use super::render::{
    cursor_render_generation_id, render_generation_id, render_records_for_batch, session_facts,
    storage_v2_media_refs,
};
use super::*;
use crate::pipeline::source::{
    CapturedWitness, MemorySource, SourceBytes, SourceIdentity, CAPTURE_WITNESS_FACT_KIND,
};
use crate::raw_records::RawRecord;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The bytes of one byte-offset source epoch, as a parse reads them. Each
/// envelope parses with its own witness's identity, so the source is made
/// per envelope.
pub(crate) trait EpochBytes {
    fn source(&self, identity: SourceIdentity) -> Box<dyn SourceBytes + '_>;
}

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

impl EpochBytes for StoredSource {
    fn source(&self, identity: SourceIdentity) -> Box<dyn SourceBytes + '_> {
        Box::new(MemorySource::at(identity, self.base, self.bytes.as_slice()))
    }
}

/// A byte-offset epoch read from the host's spool file instead of memory:
/// the spool's first `len` bytes are the epoch's records end to end, the
/// first at source offset `base`. A parse reads only the ranges it asks for,
/// so the normalizer never holds the epoch.
pub(crate) struct SpooledSource {
    path: PathBuf,
    base: u64,
    len: u64,
}

impl EpochBytes for SpooledSource {
    fn source(&self, identity: SourceIdentity) -> Box<dyn SourceBytes + '_> {
        Box::new(SpoolSource {
            identity,
            spooled: self,
        })
    }
}

struct SpoolSource<'a> {
    identity: SourceIdentity,
    spooled: &'a SpooledSource,
}

impl SourceBytes for SpoolSource<'_> {
    fn identity(&self) -> &SourceIdentity {
        &self.identity
    }

    fn len(&self) -> Result<u64> {
        Ok(self.spooled.base + self.spooled.len)
    }

    fn reader(&self, start: u64, end: u64) -> Result<Box<dyn Read + '_>> {
        // As `MemorySource`: a read that starts before the stored bytes sees
        // nothing rather than the stored bytes shifted.
        let base = self.spooled.base;
        if start < base {
            return Ok(Box::new(std::io::empty()));
        }
        let end = end.saturating_sub(base).min(self.spooled.len);
        let start = (start - base).min(end);
        // A handle per reader: a parse may hold two readers at once.
        let mut file = std::fs::File::open(&self.spooled.path)
            .with_context(|| format!("opening spool {}", self.spooled.path.display()))?;
        file.seek(SeekFrom::Start(start))?;
        Ok(Box::new(file.take(end - start)))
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
    stored: &dyn EpochBytes,
    envelope: &StorageV2Envelope,
    witness: &CapturedWitness,
) -> Result<RebuiltRender> {
    let source = stored.source(witness.identity.clone());
    let mut parse_result = parser::parse_source(
        source.as_ref(),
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
        &parse.fact_ordinals,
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
/// range order, each with its record boundaries and its facts (the capture
/// witness among them). The bytes are in the spool file the host wrote for
/// this request: every envelope's records end to end in request order from
/// offset 0, then the media blobs at the offsets `media` names. The request
/// line stays small whatever the epoch weighs, and the normalizer reads only
/// what each parse asks for.
#[derive(Debug, Deserialize)]
pub(crate) struct EpochRequest {
    #[serde(default)]
    pub id: Value,
    pub provider: String,
    pub session_id: String,
    pub source_epoch: String,
    pub epoch_opened_at: String,
    pub range_kind: String,
    /// The spool file; absent only when there are no envelopes.
    #[serde(default)]
    pub spool: Option<PathBuf>,
    pub envelopes: Vec<StoredEnvelope>,
    /// Media blobs in the spool, by sha256.
    #[serde(default)]
    pub media: HashMap<String, SpoolRange>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StoredEnvelope {
    pub range_start: u64,
    pub range_end: u64,
    pub records: Vec<SpooledRecord>,
    #[serde(default)]
    pub facts: Vec<StorageV2ProviderFact>,
    #[serde(default)]
    pub media: Vec<StorageV2MediaRef>,
}

/// One raw record: its source position and how many spool bytes it holds.
#[derive(Debug, Deserialize)]
pub(crate) struct SpooledRecord {
    pub source_position: u64,
    pub length: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SpoolRange {
    pub offset: u64,
    pub length: u64,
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

/// The spool file of one request, read by offset.
struct Spool {
    path: PathBuf,
    file: std::fs::File,
    len: u64,
}

impl Spool {
    fn open(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("opening spool {}", path.display()))?;
        let len = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            len,
        })
    }

    fn read(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        anyhow::ensure!(
            offset
                .checked_add(length)
                .is_some_and(|end| end <= self.len),
            "spool range {offset}+{length} is past its end {}",
            self.len
        );
        let mut bytes = vec![0; usize::try_from(length)?];
        self.file.read_exact_at(&mut bytes, offset)?;
        Ok(bytes)
    }
}

impl EpochRequest {
    /// Each envelope's first spool offset; records follow one another.
    fn spool_offsets(&self, spool: &Spool) -> Result<Vec<u64>> {
        let mut offsets = Vec::with_capacity(self.envelopes.len());
        let mut offset = 0u64;
        for stored in &self.envelopes {
            offsets.push(offset);
            for record in &stored.records {
                offset = offset
                    .checked_add(record.length)
                    .context("spool offsets overflow")?;
            }
        }
        anyhow::ensure!(
            offset <= spool.len,
            "the spool holds {} bytes but its records need {offset}",
            spool.len
        );
        Ok(offsets)
    }

    /// The envelope as the shipper sent it, its records read from the spool.
    fn envelope(&self, index: usize, spool: &Spool, offset: u64) -> Result<StorageV2Envelope> {
        let stored = &self.envelopes[index];
        let mut offset = offset;
        let mut records = Vec::with_capacity(stored.records.len());
        for record in &stored.records {
            records.push(StorageV2Record::from_bytes(
                record.source_position,
                spool.read(offset, record.length)?,
            ));
            offset += record.length;
        }
        Ok(StorageV2Envelope {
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
            records,
            facts: stored.facts.clone(),
            expected_envelope_id: String::new(),
        })
    }

    /// A byte-offset epoch laid out in the spool. Refuses a gap or overlap,
    /// as `StoredSource::from_envelopes` does: a host missing bytes cannot
    /// claim to rebuild.
    fn spooled_source(&self, spool: &Spool) -> Result<SpooledSource> {
        let base = self
            .envelopes
            .first()
            .context("no stored envelopes")?
            .range_start;
        let mut end = base;
        for stored in &self.envelopes {
            anyhow::ensure!(
                stored.range_start == end,
                "stored raw is not contiguous: envelope starts at {} but stored bytes end at {end}",
                stored.range_start
            );
            for record in &stored.records {
                anyhow::ensure!(
                    record.source_position == end,
                    "raw record at {} is not contiguous",
                    record.source_position
                );
                end += record.length;
            }
            anyhow::ensure!(
                end == stored.range_end,
                "envelope records do not cover {}..{}",
                stored.range_start,
                stored.range_end
            );
        }
        Ok(SpooledSource {
            path: spool.path.clone(),
            base,
            len: end - base,
        })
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

/// Rebuild every envelope of one stored epoch, handing each answer to `emit`
/// as soon as it is built, and return how many there were.
///
/// A byte-offset epoch is read from the spool range by range, so the
/// normalizer holds one envelope's parse at a time however long the epoch
/// is (a full-document source, Gemini or legacy Antigravity JSON, still
/// reads its whole document, as it does on the laptop). A record-ordinal
/// epoch (Cursor store, OpenCode database) rebuilds each envelope from every
/// record before it, so its records are read into memory once.
pub(crate) fn rebuild_epoch(
    request: &EpochRequest,
    emit: &mut dyn FnMut(EpochRender) -> Result<()>,
) -> Result<usize> {
    anyhow::ensure!(!request.envelopes.is_empty(), "no stored envelopes");
    let spool = Spool::open(
        request
            .spool
            .as_deref()
            .context("a request with envelopes names no spool")?,
    )?;
    let offsets = request.spool_offsets(&spool)?;
    let media = |sha: &str| {
        request
            .media
            .get(sha)
            .and_then(|range| spool.read(range.offset, range.length).ok())
    };
    let provider = request.provider.to_ascii_lowercase();
    let answer = |envelope: &StorageV2Envelope, rebuilt: Result<RebuiltRender>| match rebuilt {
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
    };
    // One envelope's panic is its own error; the rest of the epoch still answers.
    let guarded = |rebuild: &dyn Fn() -> Result<RebuiltRender>| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(rebuild))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("normalizer panicked")))
    };
    if request.range_kind == "byte_offset" {
        let stored = request.spooled_source(&spool)?;
        for (index, offset) in offsets.iter().enumerate() {
            let envelope = request.envelope(index, &spool, *offset)?;
            let rebuilt = guarded(&|| {
                let witness = envelope_witness(&envelope, media)?;
                with_witness_label(&envelope, rebuild_envelope(&stored, &envelope, &witness))
            });
            emit(answer(&envelope, rebuilt))?;
        }
        return Ok(offsets.len());
    }
    let envelopes = offsets
        .iter()
        .enumerate()
        .map(|(index, offset)| request.envelope(index, &spool, *offset))
        .collect::<Result<Vec<_>>>()?;
    for (index, envelope) in envelopes.iter().enumerate() {
        let through: Vec<&StorageV2Envelope> = envelopes[..=index].iter().collect();
        let rebuilt = guarded(&|| {
            with_witness_label(
                envelope,
                match provider.as_str() {
                    "opencode" => rebuild_opencode_envelope(&through, envelope),
                    // Grok Build writes Cursor's store (`cursor_store::StoreLayout`).
                    "cursor" | "grok" => rebuild_cursor_envelope(&through, envelope),
                    other => anyhow::bail!("no record-ordinal rebuild for provider {other}"),
                },
            )
        });
        emit(answer(envelope, rebuilt))?;
    }
    Ok(envelopes.len())
}

/// The render generation a host rebuild of this epoch belongs to: the same
/// identity the Machine Agent's shipper mints for this kind of source, so a
/// host render and a laptop render at one revision land in one generation.
pub(crate) fn epoch_generation(request: &EpochRequest) -> Option<Value> {
    let provider = request.provider.to_ascii_lowercase();
    if request.range_kind != "byte_offset"
        && crate::cursor_store::is_cursor_harness_provider(&provider)
    {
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

/// The Runtime Host's normalizer process. One JSON request per line on
/// stdin; for each it could read, an opening line (`"begin": true`, the
/// revision and the generation the rebuild belongs to), then one line per
/// envelope as it is rebuilt (`{"envelope": ...}`); for every request, one
/// closing line (`"done": true`) that repeats the revision and generation and
/// carries the envelope count or the error that stopped the epoch. Streaming the answer keeps both sides at one
/// envelope's render, not the epoch's. A request that fails or panics
/// answers with an error and the worker keeps serving.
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
        // A failed write to the caller ends the worker; it is not the epoch's error.
        let mut write_failed: Option<std::io::Error> = None;
        let mut response = match serde_json::from_str::<EpochRequest>(&line) {
            Err(error) => {
                serde_json::json!({ "id": Value::Null, "error": format!("bad request: {error}") })
            }
            Ok(request) => {
                generation = epoch_generation(&request).unwrap_or(Value::Null);
                let started = std::time::Instant::now();
                // What a caller seals each envelope's render into, before the first one arrives.
                let mut opening = serde_json::json!({
                    "id": request.id,
                    "begin": true,
                    "revision": normalizer_revision(),
                });
                if !generation.is_null() {
                    opening["generation"] = generation.clone();
                }
                serde_json::to_writer(&mut output, &opening)?;
                output.write_all(b"\n")?;
                let mut emit = |render: EpochRender| -> Result<()> {
                    let written = serde_json::to_writer(
                        &mut output,
                        &serde_json::json!({ "envelope": render }),
                    )
                    .map_err(std::io::Error::from)
                    .and_then(|()| output.write_all(b"\n"));
                    if let Err(error) = written {
                        let message = format!("writing an answer: {error}");
                        write_failed = Some(error);
                        anyhow::bail!(message);
                    }
                    Ok(())
                };
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rebuild_epoch(&request, &mut emit)
                })) {
                    Ok(Ok(count)) => serde_json::json!({
                        "id": request.id,
                        "envelope_count": count,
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
        if let Some(error) = write_failed {
            return Err(error).context("writing a normalize answer");
        }
        response["done"] = Value::from(true);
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
