//! Preparing the next storage-v2 envelope for a file source: batch sizing by
//! lane, Claude startup-metadata handling and blocked-source retirement.

use super::*;

/// Open a replacement epoch for a file source so its next ship re-parses it
/// whole.
///
/// Rewinding the local lane alone is not enough: the host tracks
/// `accepted_through` per source epoch and ignores a range it has already
/// accepted, so a rewound client re-sends bytes that land nowhere. Minting a
/// replacement epoch is what the Cursor path does when its render revision
/// changes, and it is what makes the host treat the same bytes as new
/// material. The host retires the old epoch's envelopes and render objects
/// when the new one commits, so history is replaced rather than duplicated.
///
/// Returns the new epoch, or `None` when the source was never shipped and a
/// normal ship will pick it up anyway.
pub(crate) fn replay_file_source(
    conn: &mut Connection,
    path: &Path,
    provider: &str,
) -> Result<Option<Uuid>> {
    let canonical_path = stable_source_path(path);
    let path_text = canonical_path.to_string_lossy();
    let opaque_source_id = opaque_source_id(&path_text);
    if source_epoch::active_source_epoch(conn, provider, &opaque_source_id)?.is_none() {
        return Ok(None);
    }
    let resolution = source_epoch::observe_file(
        conn,
        provider,
        &opaque_source_id,
        path,
        SourceLane::Durable,
        0,
        None,
        None,
        SourceChangeHint::Rewrite,
    )?;
    Ok(Some(resolution.source_epoch))
}

pub(crate) fn prepare_next_envelope(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    session_id_override: Option<&str>,
) -> Result<Option<PreparedStorageV2Envelope>> {
    prepare_next_envelope_with_limit(
        conn,
        capabilities,
        path,
        provider,
        session_id_override,
        MAX_RAW_BATCH_BYTES,
    )
}

pub(super) fn prepare_next_envelope_with_limit(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    session_id_override: Option<&str>,
    maximum_batch_bytes: usize,
) -> Result<Option<PreparedStorageV2Envelope>> {
    // Synchronous callers drive progress themselves. The daemon yields to its
    // scheduler after each step so a large skipped source cannot monopolize it.
    loop {
        match prepare_file_step(
            conn,
            capabilities,
            path,
            provider,
            session_id_override,
            maximum_batch_bytes,
        )? {
            FileStep::Ready(prepared) => return Ok(Some(*prepared)),
            FileStep::Current | FileStep::Wait(_) => return Ok(None),
            FileStep::Continue => {}
        }
    }
}

pub(super) const CLAIM_RETRY: Duration = Duration::from_secs(1);

pub(super) enum FileStep {
    Ready(Box<PreparedStorageV2Envelope>),
    Current,
    Wait(FileWait),
    /// Advanced the durable cursor locally, with more bytes remaining.
    Continue,
}

pub(super) enum FileWait {
    Claim(Duration),
    Changed,
    Incomplete,
}

pub(super) fn prepare_file_step(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    session_id_override: Option<&str>,
    maximum_batch_bytes: usize,
) -> Result<FileStep> {
    let compressed = compressed_codex_path(provider, path);
    let plain = compressed
        .as_deref()
        .map(crate::compressed_source::uncompressed_path);
    let identity_path = plain.as_deref().unwrap_or(path);
    let canonical = stable_source_path(identity_path);
    let id = opaque_source_id(&canonical.to_string_lossy());
    let mut incarnation = None;
    let materialized;
    let read_path = if let Some(archive) = compressed {
        if identity_path.exists() {
            // While both names exist only the plain file owns the source.
            return Ok(FileStep::Current);
        }
        if let Some(pending) = load_pending_for_source(conn, provider, &id)? {
            return Ok(FileStep::Ready(Box::new(pending)));
        }
        let cache = compressed_source_cache_dir()?;
        if let Some(epoch) = source_epoch::active_source_epoch(conn, provider, &id)? {
            let position = source_epoch::lane_position(conn, epoch, SourceLane::Durable)?;
            if crate::compressed_source::fully_shipped(&archive, position)? {
                crate::compressed_source::evict(&canonical, &cache);
                return Ok(FileStep::Current);
            }
            // A fresh decompressed copy continues the plain rollout's inode.
            incarnation = source_epoch::active_source_incarnation(conn, provider, &id)?;
        }
        materialized = crate::compressed_source::materialize(&archive, &canonical, &cache)?;
        &materialized
    } else {
        if let Some(pending) = pending_file(conn, provider, path, &id, maximum_batch_bytes)? {
            return Ok(FileStep::Ready(Box::new(pending)));
        }
        if !path.exists() {
            return Ok(FileStep::Current);
        }
        path
    };
    let view = FileSourceView {
        read_path,
        identity_path,
        incarnation,
        stamp: source_stamp(read_path)?,
    };
    prepare_file_envelope(
        conn,
        capabilities,
        &view,
        &canonical,
        id,
        provider,
        session_id_override,
        maximum_batch_bytes,
    )
}

/// The removal of a plain Codex rollout can be the last watcher event after
/// compression. That event and a direct .zst wake address the same source.
pub(super) fn compressed_codex_path(provider: &str, path: &Path) -> Option<PathBuf> {
    if !provider.eq_ignore_ascii_case("codex") {
        return None;
    }
    if crate::compressed_source::is_compressed_transcript(path) {
        return Some(path.to_owned());
    }
    if path.exists() {
        return None;
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".zst");
    let sibling = PathBuf::from(name);
    sibling.exists().then_some(sibling)
}

struct FileSourceView<'a> {
    read_path: &'a Path,
    identity_path: &'a Path,
    incarnation: Option<String>,
    stamp: SourceStamp,
}

/// Where decompressed copies of compressed rollouts are kept while their tail
/// ships; each is evicted once its source is fully shipped.
pub(super) fn compressed_source_cache_dir() -> Result<PathBuf> {
    Ok(crate::config::get_agent_dir()?.join("compressed-source-cache"))
}

fn prepare_file_envelope(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    view: &FileSourceView<'_>,
    canonical_path: &Path,
    opaque_source_id: String,
    provider: &str,
    session_id_override: Option<&str>,
    maximum_batch_bytes: usize,
) -> Result<FileStep> {
    use super::file_binding::{resolve_binding, FileBinding};
    let path = view.read_path;
    let path_text = canonical_path.to_string_lossy();
    let (session, thread) = match resolve_binding(
        conn,
        canonical_path,
        path,
        provider,
        &opaque_source_id,
        session_id_override,
    )? {
        FileBinding::Resolved { session, thread } => (session, thread),
        FileBinding::Pending(wait) => return Ok(FileStep::Wait(wait)),
    };
    let session_id_override = session.as_deref();
    let legacy_offset = legacy_offset_for_adoption(
        conn,
        provider,
        &opaque_source_id,
        &path_text,
        canonical_path,
    )?;
    let framing = if provider.eq_ignore_ascii_case("antigravity")
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        RawSourceFraming::WholeDocument
    } else {
        RawSourceFraming::LfDelimited
    };
    let source_revision =
        if provider.eq_ignore_ascii_case("omp") || provider.eq_ignore_ascii_case("pi") {
            pi_lineage_source_revision(path)?
        } else if is_cursor_agent_transcript_path(provider, path) {
            cursor_agent_transcript_source_revision(path)?
        } else if provider.eq_ignore_ascii_case("claude") {
            claude_subagent_sidecar_revision(path)?
        } else if provider.eq_ignore_ascii_case("antigravity")
            && framing == RawSourceFraming::WholeDocument
        {
            Some(hash_file(path)?)
        } else {
            None
        };
    let source_len = view.stamp.len;
    let observe = |conn: &mut Connection, offset, hint| -> Result<_> {
        let resolution = source_epoch::observe_source(
            conn,
            provider,
            &opaque_source_id,
            view.incarnation
                .as_deref()
                .unwrap_or(&view.stamp.incarnation),
            source_len,
            SourceLane::Durable,
            offset,
            source_revision.as_deref(),
            session_id_override,
            hint,
        )?;
        let position =
            source_epoch::lane_position(conn, resolution.source_epoch, SourceLane::Durable)?;
        Ok((resolution, position))
    };
    let (mut resolution, mut position) = observe(conn, legacy_offset, SourceChangeHint::None)?;
    // Same-length rewrites evade incarnation and length checks, even at EOF.
    if framing == RawSourceFraming::LfDelimited
        && position > 0
        && rewritten_under_cursor(conn, path, resolution.source_epoch, position)?
    {
        tracing::warn!(
            path = %path.display(),
            provider,
            source_epoch = %resolution.source_epoch,
            position,
            "Source was rewritten under its cursor; shipping it again under a new epoch"
        );
        (resolution, position) = observe(conn, 0, SourceChangeHint::Rewrite)?;
    }
    if position >= source_len {
        return Ok(if source_stamp(path)? == view.stamp {
            FileStep::Current
        } else {
            FileStep::Wait(FileWait::Changed)
        });
    }
    let capture = capture_range(
        conn,
        view,
        &resolution,
        provider,
        framing,
        position,
        maximum_batch_bytes,
        capabilities.max_raw_record_bytes,
    );
    // Provider lookbacks and epoch identity still depend on the file. Even a
    // short read or parse failure during replacement gets a scheduled retry.
    if source_stamp(path)? != view.stamp {
        return Ok(FileStep::Wait(FileWait::Changed));
    }
    let Some(Capture {
        mut raw_batch,
        mut parse_result,
        mut captured_witness,
        anchor_tail,
        starting_clock,
    }) = capture?
    else {
        return Ok(FileStep::Wait(FileWait::Incomplete));
    };
    parse_result.metadata.managed_binding_is_exact = thread
        .as_deref()
        .is_some_and(|t| t == parse_result.metadata.session_id);
    captured_witness.managed_binding_is_exact = parse_result.metadata.managed_binding_is_exact;
    let session_id = resolve_session_id(
        provider,
        &parse_result,
        resolution
            .bound_session_id
            .as_deref()
            .or(session_id_override),
    );
    let session_uuid =
        Uuid::parse_str(&session_id).context("storage-v2 session id is not a UUID")?;
    let deleted = crate::state::deleted_session::suppresses(
        conn,
        &session_id,
        &crate::state::deleted_session::host_key(&capabilities.tenant_id, &capabilities.machine_id),
    )?;
    let epoch_id = resolution.source_epoch;
    let checkpoint = Checkpoint {
        epoch: epoch_id,
        range: raw_batch.range_start..raw_batch.range_end,
        anchor_tail,
        clock: parse_result.last_clock.unwrap_or(starting_clock),
        skipped: raw_batch.skipped,
        unreadable: parse_result
            .events
            .iter()
            .filter(|e| {
                e.raw_type == parser::UNREADABLE_LINE_TYPE
                    && (raw_batch.range_start..raw_batch.range_end).contains(&e.source_offset)
            })
            .map(|e| e.source_offset)
            .collect(),
        head: (!deleted && routes_as_provider_head(&parse_result.metadata))
            .then(|| native_session_id(&parse_result.metadata).to_owned()),
    };
    if deleted {
        return checkpoint.skip(conn, provider, &path_text, source_len);
    }
    observe_local_session(conn, provider, &session_id, &parse_result);
    if crate::media_redaction::shrinking_imported_images()
        && framing == RawSourceFraming::LfDelimited
        && raw_batch.skipped.is_none()
    {
        // Imported history stores its inline images once, as shrunk media
        // objects, not again inside the raw record. The anchor above was taken
        // from the source's own bytes.
        crate::import_history::redact_history_records(
            &mut raw_batch.records,
            &parse_result.source_lines,
        );
    }

    let provider_session_id = native_session_id(&parse_result.metadata);
    let previous_provider_session_id = if position == 0 && checkpoint.head.is_some() {
        if let Some(managed_session_id) = session_id_override {
            source_epoch::previous_provider_session_id(
                conn,
                resolution.source_epoch,
                provider,
                managed_session_id,
            )?
            .or(FileState::new(conn).previous_provider_session_id(
                &path_text,
                managed_session_id,
                provider,
            )?)
        } else {
            None
        }
    } else {
        None
    };
    captured_witness.previous_provider_session_id =
        previous_provider_session_id.filter(|prior| prior != provider_session_id);
    let has_clock = parse_result.metadata.started_at.is_some();
    let has_reply_evidence = parse_result.events.iter().any(|event| {
        event.source_offset >= raw_batch.range_start
            && matches!(event.role, Role::Assistant | Role::Tool)
    });
    let batch_event_count = parse_result
        .events
        .iter()
        .filter(|event| {
            event.source_offset >= raw_batch.range_start
                && event.source_offset < raw_batch.range_end
        })
        .count();

    let epoch = resolution.source_epoch.to_string();
    let FileRender {
        records: render_records,
        media: media_objects,
        session,
        mut facts,
    } = render_file_batch(
        parse_result,
        &raw_batch,
        provider,
        &epoch,
        &resolution.opened_at,
        &session_id,
        captured_witness.previous_provider_session_id.as_deref(),
    )?;
    // Skipping metadata after the first host coordinate would create a range
    // gap. Later metadata rides in a zero-event envelope.
    if position == 0
        && provider.eq_ignore_ascii_case("claude")
        && render_records.is_empty()
        && media_objects.is_empty()
        && raw_batch_is_claude_startup_metadata(&raw_batch)
    {
        return checkpoint.skip(conn, provider, &path_text, source_len);
    }
    // Cursor store.db owns the render when present. A clockless, empty
    // projection cannot certify an empty transcript even without a store.
    let render_shipped = !cursor_projection_is_raw_only(provider, path)
        && (!is_cursor_agent_transcript_path(provider, path)
            || has_clock
            || !render_records.is_empty());
    captured_witness.render_withheld = !render_shipped;
    facts.insert(
        0,
        capture_witness_fact(&captured_witness, raw_batch.range_start)?,
    );
    let identity = EnvelopeIdentity {
        tenant_id: capabilities.tenant_id.clone(),
        machine_id: capabilities.machine_id.clone(),
        provider: provider.to_ascii_lowercase(),
        opaque_source_id,
        source_epoch: resolution.source_epoch,
        range_kind: RangeKind::ByteOffset,
        range_start: raw_batch.range_start,
        range_end: raw_batch.range_end,
        record_hashes: raw_batch
            .records
            .iter()
            .map(|r| storage_v2_contract::hash_record(&r.bytes))
            .collect(),
    };
    let expected_envelope_id = hex_hash(storage_v2_contract::envelope_id(&identity)?);
    let wire_predecessor = if is_cursor_agent_transcript_path(provider, path)
        || provider.eq_ignore_ascii_case("antigravity")
    {
        // Cursor rewrites this JSONL projection repeatedly while a turn is in
        // flight, and Antigravity can rotate revisions before an earlier epoch
        // is admitted to the host. Revisions with no durable bytes on the host
        // must see the nearest admitted ancestor rather than an empty un-admitted revision.
        source_epoch::wire_predecessor_for_epoch(conn, resolution.source_epoch)?
    } else {
        resolution.predecessor_epoch
    };
    let prepared = PreparedStorageV2Envelope {
        envelope: StorageV2Envelope {
            protocol_version: 2,
            tenant_id: identity.tenant_id,
            machine_id: identity.machine_id,
            session_id,
            provider: identity.provider,
            opaque_source_id: identity.opaque_source_id,
            source_epoch: epoch,
            predecessor_source_epoch: wire_predecessor.map(|value| value.to_string()),
            epoch_opened_at: resolution.opened_at,
            range_kind: "byte_offset".to_string(),
            range_start: raw_batch.range_start,
            range_end: raw_batch.range_end,
            render: render_shipped.then(|| StorageV2Render {
                generation_id: render_generation_id(session_uuid).to_string(),
                parser_revision: PARSER_REVISION.to_string(),
                ordering_revision: ORDERING_REVISION.to_string(),
                records: render_records,
            }),
            media: storage_v2_media_refs(&media_objects),
            session,
            records: raw_batch
                .records
                .into_iter()
                .map(|record| StorageV2Record::from_bytes(record.range_start, record.bytes))
                .collect(),
            facts,
            expected_envelope_id,
        },
        source_epoch: resolution.source_epoch,
        range_start: raw_batch.range_start,
        range_end: raw_batch.range_end,
        event_count: batch_event_count,
        has_reply_evidence,
        raw_bytes: raw_batch.range_end - raw_batch.range_start,
        has_more: raw_batch.range_end < source_len,
        media_objects,
    };

    Ok(FileStep::Ready(Box::new(persist_prepared_with(
        conn,
        &path_text,
        prepared,
        |tx| checkpoint.record(tx, provider, &path_text),
    )?)))
}

/// Nothing derived from a speculative range may replace the winning
/// checkpoint. The same writes accompany a local skip and a durable insert.
struct Checkpoint {
    epoch: Uuid,
    range: std::ops::Range<u64>,
    anchor_tail: Option<Vec<u8>>,
    clock: DateTime<Utc>,
    skipped: Option<crate::raw_records::SkippedRecord>,
    unreadable: Vec<u64>,
    head: Option<String>,
}

impl Checkpoint {
    fn record(&self, conn: &Connection, provider: &str, path: &str) -> Result<()> {
        let epoch = self.epoch;
        anyhow::ensure!(
            source_epoch::active_source_epoch(conn, provider, &opaque_source_id(path))?
                == Some(epoch)
                && source_epoch::lane_position(conn, epoch, SourceLane::Durable)?
                    == self.range.start,
            "source advanced during preparation"
        );
        if let Some(tail) = &self.anchor_tail {
            let anchor = source_epoch::ContentAnchor::new(self.range.end, tail);
            source_epoch::record_content_anchor(conn, epoch, &anchor)?;
            source_epoch::record_last_clock(conn, epoch, self.range.end, self.clock)?;
        }
        if let Some(head) = &self.head {
            source_epoch::record_provider_session_id(conn, epoch, head)?;
        }
        if let Some(skipped) = self.skipped {
            if skipped_source_record::record(conn, epoch, provider, path, skipped)? {
                tracing::warn!(path, provider, source_epoch = %epoch, range_start = skipped.start,
                    skipped_bytes = skipped.len(), "Source record exceeds the host's record limit; shipping a stand-in notice in its place");
            }
        }
        for &offset in &self.unreadable {
            if skipped_source_record::record_unreadable_line(conn, epoch, provider, path, offset)? {
                tracing::warn!(path, provider, offset, "Transcript line is not UTF-8; shipping its raw bytes with a notice in its place");
            }
        }
        Ok(())
    }

    fn skip(
        &self,
        conn: &mut Connection,
        provider: &str,
        path: &str,
        source_len: u64,
    ) -> Result<FileStep> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if pending_source_envelope::exists_for_epoch(&tx, self.epoch)? {
            return Ok(FileStep::Continue);
        }
        self.record(&tx, provider, path)?;
        source_epoch::acknowledge_position(
            &tx,
            self.epoch,
            SourceLane::Durable,
            self.range.start,
            self.range.end,
        )?;
        tx.commit()?;
        Ok(if self.range.end < source_len {
            FileStep::Continue
        } else {
            FileStep::Current
        })
    }
}

struct Capture {
    raw_batch: RawRecordBatch,
    parse_result: parser::ParseResult,
    captured_witness: crate::pipeline::source::CapturedWitness,
    anchor_tail: Option<Vec<u8>>,
    starting_clock: DateTime<Utc>,
}

fn capture_range(
    conn: &Connection,
    view: &FileSourceView<'_>,
    resolution: &source_epoch::SourceEpochResolution,
    provider: &str,
    framing: RawSourceFraming,
    position: u64,
    maximum_batch_bytes: usize,
    record_limit: u64,
) -> Result<Option<Capture>> {
    let path = view.read_path;
    let maximum_record_bytes =
        usize::try_from(record_limit).context("storage-v2 raw record limit exceeds usize")?;
    // A record over the host's limit ships as a same-length stand-in rather
    // than holding every later turn behind it (raw_records::SkippedRecord).
    let Some(mut raw_batch) = read_next_raw_batch_handling_oversized(
        path,
        framing,
        position,
        maximum_batch_bytes,
        maximum_record_bytes,
        OversizedRecords::Substitute,
    )?
    else {
        return Ok(None);
    };
    let epoch_opened_at = DateTime::parse_from_rfc3339(&resolution.opened_at)
        .context("source epoch opened_at is not RFC 3339")?
        .with_timezone(&Utc);
    let file_source = crate::pipeline::source::FileSource::named(path, view.identity_path);
    // A record with no clock of its own takes the last clock before it. The
    // range ending here recorded where its parse ended; the first range
    // starts from the epoch's opening.
    let starting_clock = if position > 0 {
        source_epoch::last_clock_at(conn, resolution.source_epoch, position)?
    } else {
        None
    }
    .unwrap_or(epoch_opened_at);
    let capturing =
        crate::pipeline::source::CapturingWitness::new(view.identity_path, starting_clock);
    let parse_view = super::batch_source::BatchSource {
        file: &file_source,
        batch: &raw_batch,
        skipped: if position > 0 {
            skipped_source_record::for_epoch(conn, resolution.source_epoch, position)?
        } else {
            Vec::new()
        },
    };
    let parse_result = parser::parse_source(
        &parse_view,
        &capturing,
        position,
        Some(raw_batch.range_end),
        Some(provider),
    )?;
    let captured_witness =
        capturing.finish(crate::pipeline::source::SourceBytes::identity(&file_source).clone());
    if is_cursor_agent_transcript_path(provider, path)
        && parse_result.metadata.started_at.is_none()
        && parse_result.events.is_empty()
    {
        tracing::warn!(
            path = %path.display(),
            "Cursor transcript has no source clock; archiving raw-only with the stable source epoch clock"
        );
    }
    if framing == RawSourceFraming::LfDelimited
        && raw_batch.range_end > parse_result.last_good_offset
    {
        raw_batch
            .records
            .retain(|record| record.range_end <= parse_result.last_good_offset);
        let Some(last) = raw_batch.records.last() else {
            return Ok(None);
        };
        raw_batch.range_end = last.range_end;
    }

    let anchor_tail = if framing == RawSourceFraming::LfDelimited {
        // A stand-in must anchor the original file, even though the host
        // receives substitute bytes.
        Some(if raw_batch.skipped.is_some() {
            file_tail(path, raw_batch.range_end)?
        } else {
            batch_tail(&raw_batch)
        })
    } else {
        None
    };
    Ok(Some(Capture {
        raw_batch,
        parse_result,
        captured_witness,
        anchor_tail,
        starting_clock,
    }))
}

fn observe_local_session(
    conn: &Connection,
    provider: &str,
    session_id: &str,
    parse_result: &parser::ParseResult,
) {
    crate::state::preview_links::observe(conn, session_id, parse_result);
    if let Err(error) =
        crate::state::session_title::observe_parse_result(conn, session_id, parse_result)
    {
        tracing::warn!(session_id, error = %error, "Unable to persist local prompt title");
    }
    // The hook is the authority on interactions and it can miss. The transcript
    // carries the same outcome, so the wait a question opened is closed here too
    // — a backstop for an Esc, a dropped write, a killed process, or a machine
    // that never registered the hook. Resolution only: nothing here opens a wait.
    if provider.eq_ignore_ascii_case("claude") {
        for event in crate::claude_lifecycle_hook::transcript_resolutions_for_events(
            session_id,
            &parse_result.events,
        ) {
            match crate::config::get_agent_runtime_events_outbox_dir() {
                Ok(dir) => {
                    if let Err(error) = crate::outbox::enqueue_runtime_event(&dir, &event) {
                        tracing::warn!(
                            session_id,
                            error = %error,
                            "Unable to queue a transcript-derived interaction resolution"
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    session_id,
                    error = %error,
                    "No runtime-events outbox for a transcript-derived interaction resolution"
                ),
            }
        }
    }
}

pub(super) fn retire_empty_blocked_source_if_safe(
    conn: &mut Connection,
    provider: &str,
    pending: &PendingSourceEnvelope,
) -> Result<bool> {
    if !provider.eq_ignore_ascii_case("claude")
        || pending.block_kind.as_deref() != Some("source_epoch_conflict_unresolved")
        || !pending
            .block_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("source_epoch_not_found"))
        || pending.range_end <= pending.range_start
    {
        return Ok(false);
    }
    let path = Path::new(&pending.source_path);
    if !path.is_file() {
        return Ok(false);
    }
    let prepared = pending_to_prepared(pending.clone())?;
    let render_is_metadata_only = prepared.envelope.render.as_ref().is_some_and(|render| {
        render
            .records
            .iter()
            .all(|record| record.branch_kind.as_deref() == Some("conversation_reset"))
    });
    if !render_is_metadata_only
        || !prepared.media_objects.is_empty()
        || !raw_records_are_claude_startup_metadata(&prepared.envelope.records)
    {
        return Ok(false);
    }
    let proof_json = serde_json::json!({
        "v": 1,
        "provider": provider,
        "source_path": pending.source_path,
        "range_start": pending.range_start.to_string(),
        "range_end": pending.range_end.to_string(),
        "event_count": 0,
        "media_count": 0,
        "host_manifest_absent": true,
    })
    .to_string();
    pending_source_envelope::retire_empty_source(
        conn,
        pending.source_epoch,
        &pending.envelope_id,
        pending.range_start,
        pending.range_end,
        &pending.request_body_zstd,
        "Retired host-absent source epoch after proving its range contained no canonical events or media",
        &proof_json,
    )?;
    tracing::info!(
        source_epoch = %pending.source_epoch,
        range_start = pending.range_start,
        range_end = pending.range_end,
        "Retired blocked empty source range"
    );
    Ok(true)
}

pub(super) fn raw_batch_is_claude_startup_metadata(batch: &RawRecordBatch) -> bool {
    !batch.records.is_empty()
        && batch
            .records
            .iter()
            .all(|record| is_claude_startup_metadata_bytes(&record.bytes))
}

pub(super) fn raw_records_are_claude_startup_metadata(records: &[StorageV2Record]) -> bool {
    !records.is_empty()
        && records.iter().all(|record| {
            record
                .bytes()
                .ok()
                .is_some_and(|bytes| is_claude_startup_metadata_bytes(&bytes))
        })
}

pub(super) fn is_claude_startup_metadata_bytes(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    matches!(
        value.get("type").and_then(serde_json::Value::as_str),
        Some(
            "last-prompt"
                | "mode"
                | "permission-mode"
                | "bridge-session"
                | "attachment"
                | "file-history-snapshot"
        )
    )
}

/// Prepare one durable storage-v2 envelope for a lane and return the exact
/// request body that must be POSTed (and optionally retried) without
/// reserialization.
pub(crate) fn prepare_next_envelope_body_for_lane(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    lane: &str,
) -> Result<Option<(Vec<u8>, PreparedStorageV2Envelope)>> {
    if lane != "live" && lane != "repair" {
        anyhow::bail!("storage-v2 lane must be live or repair");
    }
    let maximum_batch_bytes = if lane == "live" {
        live_catch_up_batch_bytes(live_lag_bytes(conn, provider, path))
    } else {
        BACKLOG_TARGET_BATCH_BYTES
    };
    let Some(prepared) = preparation_result(prepare_next_envelope_with_limit(
        conn,
        capabilities,
        path,
        provider,
        None,
        maximum_batch_bytes,
    ))?
    else {
        return Ok(None);
    };
    let pending = pending_source_envelope::load_for_epoch(conn, prepared.source_epoch)?
        .context("prepared storage-v2 envelope is not durable")?;
    validate_pending_matches_prepared(&pending, &prepared)?;
    let body = wire_body(&pending, capabilities)?;
    Ok(Some((body, prepared)))
}

/// Live shipping is tuned for latency: a small batch keeps the newest content
/// close to the client. That tuning becomes a trap once a path has fallen
/// behind, because every scheduled turn then moves at most one live batch. On
/// 2026-09-13 a live managed transcript drained at one 64 KiB batch per
/// scheduled turn while its lane sat 117 minutes behind its own file, on an
/// idle uplink.
///
/// A live lane that is behind may therefore use the backlog batch size and
/// catch up in one pass.
pub(super) fn live_catch_up_batch_bytes(lag_bytes: u64) -> usize {
    if lag_bytes > LIVE_TARGET_BATCH_BYTES as u64 {
        BACKLOG_TARGET_BATCH_BYTES
    } else {
        LIVE_TARGET_BATCH_BYTES
    }
}

/// Bytes between a source's durable lane and the end of its file.
///
/// Zero when the source has no active epoch yet, or when its file is unreadable.
pub(super) fn live_lag_bytes(conn: &Connection, provider: &str, path: &Path) -> u64 {
    let Ok(metadata) = std::fs::metadata(path) else {
        return 0;
    };
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(Some(position)) = durable_lane_position(conn, provider, &canonical.to_string_lossy())
    else {
        return 0;
    };
    metadata.len().saturating_sub(position)
}

/// How long a source's durable lane has been sitting still, in seconds.
///
/// A byte threshold alone cannot serve a slow producer: a session writing a few
/// bytes per second reaches any fixed threshold only after hours, so its
/// unshipped records sit for exactly as long. Callers use this to re-drive on
/// staleness as well as on size.
pub(crate) fn durable_lane_age_seconds(
    conn: &Connection,
    provider: &str,
    canonical_path: &str,
) -> Option<i64> {
    let epoch = crate::state::source_epoch::active_source_epoch(
        conn,
        provider,
        &opaque_source_id(canonical_path),
    )
    .ok()
    .flatten()?;
    let updated_at: String = conn
        .prepare_cached(
            "SELECT updated_at FROM source_epoch_lane_state WHERE source_epoch = ?1 AND lane = 'durable'",
        )
        .ok()?
        .query_row(
            rusqlite::params![epoch.to_string()],
            |row| row.get(0),
        )
        .ok()?;
    let parsed = chrono::DateTime::parse_from_rfc3339(&updated_at).ok()?;
    let age = chrono::Utc::now().signed_duration_since(parsed.with_timezone(&chrono::Utc));
    Some(age.num_seconds().max(0))
}

/// Whether the bytes before `position` differ from the ones anchored when the
/// range ending there was prepared. No anchor at exactly this position (a
/// source shipped before anchors existed, or a lane moved by a host resync)
/// means there is nothing to compare, not a rewrite.
pub(super) fn rewritten_under_cursor(
    conn: &Connection,
    path: &Path,
    source_epoch: Uuid,
    position: u64,
) -> Result<bool> {
    let Some(anchor) = source_epoch::content_anchor(conn, source_epoch)? else {
        return Ok(false);
    };
    if anchor.position != position {
        return Ok(false);
    }
    if std::fs::metadata(path)?.len() < position {
        // A shorter file is a truncation, which the epoch registry already ends.
        return Ok(false);
    }
    Ok(!source_epoch::file_content_anchor_holds(path, &anchor)?)
}

/// The file's bytes just before `position`, up to the anchor size.
fn file_tail(path: &Path, position: u64) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let start = position.saturating_sub(source_epoch::CONTENT_ANCHOR_BYTES as u64);
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut tail = vec![0u8; (position - start) as usize];
    file.read_exact(&mut tail)?;
    Ok(tail)
}

/// The last bytes of a contiguous raw batch, up to the anchor size, taken
/// across record boundaries.
pub(super) fn batch_tail(batch: &RawRecordBatch) -> Vec<u8> {
    let mut wanted = source_epoch::CONTENT_ANCHOR_BYTES;
    let mut pieces = Vec::new();
    for record in batch.records.iter().rev() {
        if wanted == 0 {
            break;
        }
        let take = record.bytes.len().min(wanted);
        pieces.push(&record.bytes[record.bytes.len() - take..]);
        wanted -= take;
    }
    pieces.into_iter().rev().flatten().copied().collect()
}

/// The witness a parse used, as the fact that travels with its envelope.
pub(super) fn capture_witness_fact(
    witness: &crate::pipeline::source::CapturedWitness,
    range_start: u64,
) -> Result<StorageV2ProviderFact> {
    Ok(witness_fact(
        witness
            .fallback_time
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        range_start,
        serde_json::to_value(witness).context("capture witness is not JSON")?,
    ))
}

/// The Runtime Host keeps a capture fact up to this size and drops a larger
/// one, leaving that envelope impossible to rebuild from raw.
pub(super) const MAX_CAPTURE_WITNESS_BYTES: usize = 64 * 1024;

pub(super) fn witness_fact(at: String, range_start: u64, payload: Value) -> StorageV2ProviderFact {
    let size = payload.to_string().len();
    if size > MAX_CAPTURE_WITNESS_BYTES {
        tracing::warn!(
            size,
            range_start,
            "Capture witness exceeds the host's limit; this envelope will not be rebuildable from raw"
        );
    }
    StorageV2ProviderFact {
        kind: crate::pipeline::source::CAPTURE_WITNESS_FACT_KIND.to_string(),
        at,
        source_position: range_start,
        payload,
    }
}

#[test]
fn ingest_acceptance_replacement_during_capture_requests_a_retry_without_advancing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("018f0c3a-7b2d-7f10-8a11-123456789abc.jsonl");
    let mut conn = crate::state::db::open_db(Some(&dir.path().join("state.db"))).unwrap();
    let caps = super::tests::capabilities();
    let first = "{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n";
    std::fs::write(&path, first).unwrap();
    let stamp = source_stamp(&path).unwrap();
    let replacement = dir.path().join("replacement");
    let next = first.replace("one", "two");
    std::fs::write(&replacement, &next).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(stamp.modified.unwrap())
        .unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    let canonical = stable_source_path(&path);
    let id = opaque_source_id(&canonical.to_string_lossy());
    let view = FileSourceView {
        read_path: &path,
        identity_path: &path,
        stamp,
        incarnation: None,
    };
    let step = prepare_file_envelope(
        &mut conn,
        &caps,
        &view,
        &canonical,
        id.clone(),
        "claude",
        None,
        MAX_RAW_BATCH_BYTES,
    )
    .unwrap();
    assert!(matches!(step, FileStep::Wait(FileWait::Changed)));
    assert_eq!(pending_source_envelope::count(&conn).unwrap(), 0);
    let epoch = source_epoch::active_source_epoch(&conn, "claude", &id)
        .unwrap()
        .unwrap();
    assert_eq!(
        source_epoch::lane_position(&conn, epoch, SourceLane::Durable).unwrap(),
        0
    );
    assert!(source_epoch::content_anchor(&conn, epoch)
        .unwrap()
        .is_none());
    let prepared = prepare_next_envelope(&mut conn, &caps, &path, "claude", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        prepared.envelope.records[0].bytes().unwrap(),
        next.as_bytes()
    );
}
