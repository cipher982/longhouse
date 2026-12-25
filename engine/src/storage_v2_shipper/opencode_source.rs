//! The OpenCode database source: settle detection, the session walk and
//! per-range provider facts and media.

use super::*;

/// OpenCode databases last found with nothing left to ship, and what that walk
/// depended on (see `opencode_rest_key`), by path, plus when a row still being
/// written will be given up on: a walk that held one back is not at rest past
/// that moment, whatever the file did. Written through to
/// `opencode_database_rest` and read back on a miss, so a restart does not walk
/// an unchanged database (a 651 MB database on cinder, 2026-12-06, read in
/// full at every engine start).
pub(super) static OPENCODE_AT_REST: std::sync::LazyLock<
    std::sync::Mutex<HashMap<PathBuf, (String, Option<i64>)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// What a walk over an OpenCode database depended on outside the database's own
/// records: the file's stamp (any change to a session, however silent, changes
/// the file), the managed-state files that bind a session to a Longhouse one,
/// and the read revisions (`settled_read_revision`); and, from the shipper database rather than the file, how far
/// the host has received each session (a lane rewound with no write to the
/// OpenCode file). `None` when something was written too recently to vouch for.
pub(super) fn opencode_rest_key(conn: &Connection, db_path: &Path) -> Result<Option<String>> {
    let (Some(stamp), Some(managed)) = (
        wal_database_stamp(db_path),
        opencode_db::managed_state_signature(),
    ) else {
        return Ok(None);
    };
    // The import scope decides which sessions a walk may read, so widening it
    // must end the rest: a database that was at rest under the old scope has
    // sessions the new one wants.
    Ok(Some(format!(
        "{stamp}|{managed}|{}|{}|{}",
        source_epoch::active_lane_fingerprint(conn, "opencode")?,
        settled_read_revision(),
        crate::config::import_scope().signature()
    )))
}

/// Sessions a walk found with nothing left to ship, by database and OpenCode
/// session id: the session's `version` (its newest `time_updated`) and durable
/// lane then, and when. While both are unchanged a later walk skips rebuilding
/// that session's record stream, so one busy session no longer costs a read of
/// every session in the database. The whole map is dropped when anything else
/// the walk depends on changes (`SessionRests::context`), and an entry is
/// trusted for [`OPENCODE_SESSION_REST_TTL`] so an edit that moves no timestamp
/// is still found. Taken from Atuin Threads. Measured on a copy of a real
/// database with one session changed: 4.71 s and 1,833 stream builds before,
/// 84 ms and 1 build after. No entry is recorded while a binding file is
/// unread, and the paged session listing is one query because paging
/// re-sorted every session (about 0.9 s per walk).
static OPENCODE_SESSION_RESTS: std::sync::LazyLock<std::sync::Mutex<SessionRests>> =
    std::sync::LazyLock::new(Default::default);

pub(super) const OPENCODE_SESSION_REST_TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
struct SessionRests {
    context: String,
    sessions: HashMap<(PathBuf, String), SessionRest>,
}

struct SessionRest {
    version: u64,
    shape: String,
    lane: SessionLane,
    at: std::time::Instant,
}

/// A session's active epoch, how far its durable lane has reached, and the
/// revision the epoch vouches for.
type SessionLane = Option<(Uuid, u64, Option<String>)>;

/// What every session's rest depends on beyond its own rows and lane: the
/// managed-state files that bind sessions, the read revisions, and the import
/// scope.
fn session_rest_context(import_scope: &crate::import_scope::ImportScope) -> Option<String> {
    Some(format!(
        "{}|{}|{}",
        opencode_db::managed_state_signature()?,
        settled_read_revision(),
        import_scope.signature()
    ))
}

/// The durable lane of a session's active epoch, if it has one.
fn opencode_session_lane(conn: &Connection, opaque_source_id: &str) -> Result<SessionLane> {
    let Some(epoch) = source_epoch::active_source_epoch(conn, "opencode", opaque_source_id)? else {
        return Ok(None);
    };
    Ok(Some((
        epoch,
        source_epoch::lane_position(conn, epoch, SourceLane::Durable)?,
        source_epoch::active_source_revision(conn, "opencode", opaque_source_id)?,
    )))
}

#[cfg(test)]
pub(super) static OPENCODE_STREAMS_BUILT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(super) static OPENCODE_SESSION_RESTS_DISABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn session_rests_enabled() -> bool {
    #[cfg(test)]
    if OPENCODE_SESSION_RESTS_DISABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    true
}

/// Whether the walk that last found nothing left to ship saw this same database
/// and binding evidence, and nothing has been queued since, blocked or not.
pub(super) fn opencode_database_is_settled(
    conn: &Connection,
    db_path: &Path,
    rest_key: Option<&str>,
) -> Result<bool> {
    let Some(rest_key) = rest_key else {
        return Ok(false);
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let at_rest = OPENCODE_AT_REST.lock().is_ok_and(|mut rests| {
        if !rests.contains_key(db_path) {
            if let Some(recorded) = load_opencode_rest(conn, db_path) {
                rests.insert(db_path.to_path_buf(), recorded);
            }
        }
        rests.get(db_path).is_some_and(|(known, wake_ms)| {
            known == rest_key && wake_ms.is_none_or(|wake_ms| now_ms < wake_ms)
        })
    });
    Ok(at_rest && !pending_source_envelope::exists_for_provider(conn, "opencode")?)
}

pub(crate) enum OpenCodePreparationOutcome {
    Envelope {
        prepared: PreparedStorageV2Envelope,
        is_history: bool,
    },
    Current,
    Held(Duration),
    RetryAfter(Duration),
}

/// Walking an OpenCode database reads every session's every message and part.
/// The scan does that to learn that nothing moved, so a database that has not
/// moved since a walk found nothing to ship is not walked again.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn prepare_next_opencode_envelope(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    db_path: &Path,
) -> Result<Option<PreparedStorageV2Envelope>> {
    Ok(
        match prepare_next_opencode_envelope_outcome(conn, capabilities, db_path)? {
            OpenCodePreparationOutcome::Envelope { prepared, .. } => Some(prepared),
            OpenCodePreparationOutcome::Current
            | OpenCodePreparationOutcome::Held(_)
            | OpenCodePreparationOutcome::RetryAfter(_) => None,
        },
    )
}

pub(crate) fn prepare_next_opencode_envelope_outcome(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    db_path: &Path,
) -> Result<OpenCodePreparationOutcome> {
    // Stamped before anything is read, so a write that lands while the walk
    // runs is seen as a change by the next one.
    let rest_key = opencode_rest_key(conn, db_path)?;
    if opencode_database_is_settled(conn, db_path, rest_key.as_deref())? {
        return Ok(OpenCodePreparationOutcome::Current);
    }
    let mut waited = false;
    let mut wake_ms = None;
    let unread_before = crate::dir_cache::unread_files();
    let outcome = walk_opencode_database(conn, capabilities, db_path, &mut waited, &mut wake_ms)?;
    // A session held back for its managed binding or for the import budget is
    // not a walk that found nothing to ship. Nor is one that could not read a
    // managed-state file: the key vouches for what a stat can see, and a file
    // made readable again (a `chmod`) changes none of it, so a walk that missed
    // the file must be repeated until it does not.
    let saw_every_binding = crate::dir_cache::unread_files() == unread_before;
    if let (OpenCodePreparationOutcome::Current, false, true, Some(rest_key)) =
        (&outcome, waited, saw_every_binding, rest_key)
    {
        record_opencode_rest(conn, db_path, &rest_key, wake_ms);
        if let Ok(mut rests) = OPENCODE_AT_REST.lock() {
            rests.insert(db_path.to_path_buf(), (rest_key, wake_ms));
        }
    }
    Ok(outcome)
}

fn load_opencode_rest(conn: &Connection, db_path: &Path) -> Option<(String, Option<i64>)> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT rest_key, wake_ms FROM opencode_database_rest WHERE db_path = ?1",
        [db_path.to_string_lossy()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

/// Best effort: a rest that is not recorded only costs the next start a walk.
fn record_opencode_rest(conn: &Connection, db_path: &Path, rest_key: &str, wake_ms: Option<i64>) {
    if load_opencode_rest(conn, db_path)
        .is_some_and(|(known, known_wake)| known == rest_key && known_wake == wake_ms)
    {
        return;
    }
    if let Err(error) = conn.execute(
        "INSERT INTO opencode_database_rest (db_path, rest_key, wake_ms, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(db_path) DO UPDATE SET
             rest_key = excluded.rest_key,
             wake_ms = excluded.wake_ms,
             updated_at = excluded.updated_at",
        rusqlite::params![
            db_path.to_string_lossy(),
            rest_key,
            wake_ms,
            chrono::Utc::now().to_rfc3339()
        ],
    ) {
        tracing::debug!(error = %error, "Could not record the OpenCode database rest");
    }
}

pub(super) fn walk_opencode_database(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    db_path: &Path,
    waited: &mut bool,
    wake_ms: &mut Option<i64>,
) -> Result<OpenCodePreparationOutcome> {
    let canonical_path = stable_source_path(db_path);
    let path_text = canonical_path.to_string_lossy();
    // One database holds every OpenCode session the machine ever ran, so the
    // machine's import scope is applied here, per session, rather than at
    // discovery. A session outside it is skipped before any of its records are
    // read or its source epoch opened.
    let import_scope = crate::config::import_scope();
    let rest_context = session_rests_enabled()
        .then(|| session_rest_context(&import_scope))
        .flatten();
    if let (Some(context), Ok(mut rests)) = (&rest_context, OPENCODE_SESSION_RESTS.lock()) {
        if &rests.context != context {
            rests.context = context.clone();
            rests.sessions.clear();
        }
    }
    {
        let candidates = opencode_db::list_all_opencode_sessions(db_path)?;
        for (candidate_index, candidate) in candidates.iter().enumerate() {
            if !candidate.in_import_scope(&import_scope) {
                continue;
            }
            let is_history = crate::import_history::is_timestamp_ms_history(candidate.updated_ms);
            let opaque_source_id = opaque_source_id(&format!(
                "{path_text}\0opencode-session\0{}",
                candidate.provider_session_id
            ));
            // One session waiting for a retry must not hold up the other sessions
            // in this database. The retry timer revisits it when it becomes due.
            if pending_source_envelope::source_retry_is_deferred(
                conn,
                "opencode",
                &opaque_source_id,
            )? {
                *waited = true;
                continue;
            }
            if let Some(pending) = load_pending_for_source(conn, "opencode", &opaque_source_id)? {
                if is_history {
                    if let Some(wait) = crate::import_history::hold_remaining() {
                        return Ok(OpenCodePreparationOutcome::Held(wait));
                    }
                }
                return Ok(OpenCodePreparationOutcome::Envelope {
                    prepared: pending,
                    is_history,
                });
            }
            let rest_key = (db_path.to_path_buf(), candidate.provider_session_id.clone());
            // `Some(unread binding files when this session was reached)` while
            // per-session rests are in use.
            let unread_at_session_start = if rest_context.is_some() {
                let lane = opencode_session_lane(conn, &opaque_source_id)?;
                let at_rest = OPENCODE_SESSION_RESTS.lock().is_ok_and(|rests| {
                    rests.sessions.get(&rest_key).is_some_and(|rest| {
                        rest.version == candidate.version
                            && rest.shape == candidate.shape
                            && rest.lane == lane
                            && rest.at.elapsed() < OPENCODE_SESSION_REST_TTL
                    })
                });
                if at_rest {
                    continue;
                }
                Some(crate::dir_cache::unread_files())
            } else {
                None
            };
            #[cfg(test)]
            OPENCODE_STREAMS_BUILT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let stream = opencode_db::opencode_session_stream(
                db_path,
                &candidate.provider_session_id,
                chrono::Utc::now().timestamp_millis(),
            )?;
            if let Some(stream_wake_ms) = stream.next_wake_ms() {
                *wake_ms = Some(wake_ms.map_or(stream_wake_ms, |known| known.min(stream_wake_ms)));
            }
            let logical_len = u64::try_from(stream.records.len())
                .context("OpenCode stream has too many records")?;
            let managed_session_id = opencode_db::managed_longhouse_session_id_for_opencode(
                &candidate.provider_session_id,
            );
            // A session that only grew keeps its epoch: the stream's revision
            // chain still vouches for every record already shipped. The epoch
            // then vouches for the new tail too. Only a settled row that
            // changed, moved or vanished ends the epoch.
            let stored_revision =
                source_epoch::active_source_revision(conn, "opencode", &opaque_source_id)?;
            let revision = stream.continuing_revision(stored_revision.as_deref());
            // An epoch that never recorded a revision cannot vouch for where
            // its records sit, so it is replaced like one whose chain broke.
            let unvouched = stored_revision.is_none()
                && source_epoch::active_source_epoch(conn, "opencode", &opaque_source_id)?
                    .is_some();
            let resolution = source_epoch::observe_source(
                conn,
                "opencode",
                &opaque_source_id,
                "opencode-sqlite-session-v1",
                logical_len,
                SourceLane::Durable,
                0,
                Some(&revision),
                managed_session_id.as_deref(),
                if unvouched {
                    SourceChangeHint::Rewrite
                } else {
                    SourceChangeHint::None
                },
            )?;
            let revision = {
                let current = stream.revision();
                if revision != current {
                    source_epoch::set_source_revision(conn, resolution.source_epoch, &current)?;
                }
                current
            };
            let range_start =
                source_epoch::lane_position(conn, resolution.source_epoch, SourceLane::Durable)?;
            if range_start >= logical_len {
                // Nothing to ship, nothing in flight and every binding file
                // read: remember the rows and lane this was decided on. A
                // binding that could not be read is decided again next walk.
                let saw_every_binding = unread_at_session_start
                    .is_some_and(|unread| unread == crate::dir_cache::unread_files());
                if saw_every_binding && stream.next_wake_ms().is_none() {
                    let lane = opencode_session_lane(conn, &opaque_source_id)?;
                    if let Ok(mut rests) = OPENCODE_SESSION_RESTS.lock() {
                        rests.sessions.insert(
                            rest_key,
                            SessionRest {
                                version: candidate.version,
                                shape: candidate.shape.clone(),
                                lane,
                                at: std::time::Instant::now(),
                            },
                        );
                    }
                }
                continue;
            }
            if is_history {
                if let Some(wait) = crate::import_history::hold_remaining() {
                    return Ok(OpenCodePreparationOutcome::Held(wait));
                }
            }
            let (range_end, raw_bytes) = bounded_record_ordinal_end(
                &stream.records,
                range_start,
                capabilities.max_records,
                capabilities.max_raw_record_bytes,
            )?;
            let opencode_db::OpenCodeParse {
                result: parse_result,
                line_ordinals,
                fact_ordinals,
                context,
            } = {
                let _shrink = crate::media_redaction::ImageShrinkScope::enter(is_history);
                opencode_db::parse_opencode_stream(db_path, &stream)?
            };
            let mut capture_witness = stream.capture_witness(&context, range_start, range_end);
            let source_ordinals: Vec<(u64, u64)> = parse_result
                .source_lines
                .iter()
                .zip(&line_ordinals)
                .map(|(line, ordinal)| (line.source_offset, *ordinal))
                .collect();
            // Facts may also ride a message record (a failed request with no
            // part). Only facts look these up: rows map to the last source
            // line at or before them, which needs the lines alone, in order.
            let fact_source_ordinals: Vec<(u64, u64)> = source_ordinals
                .iter()
                .copied()
                .chain(fact_ordinals.iter().copied())
                .collect();
            let managed_session_id = managed_session_id.or_else(|| {
                opencode_db::managed_longhouse_session_id_for_opencode(
                    &candidate.provider_session_id,
                )
            });
            if managed_session_id.is_none()
                && opencode_db::managed_binding_may_be_pending(&parse_result.metadata)
            {
                tracing::debug!(
                    provider_session_id = candidate.provider_session_id,
                    "Waiting for OpenCode managed-session rollover binding"
                );
                *waited = true;
                continue;
            }
            let resolution = if managed_session_id.is_some()
                && resolution.bound_session_id.as_deref() != managed_session_id.as_deref()
            {
                source_epoch::observe_source(
                    conn,
                    "opencode",
                    &opaque_source_id,
                    "opencode-sqlite-session-v1",
                    logical_len,
                    SourceLane::Durable,
                    range_start,
                    Some(&revision),
                    managed_session_id.as_deref(),
                    SourceChangeHint::None,
                )?
            } else {
                resolution
            };
            let session_id = managed_session_id
                .clone()
                .unwrap_or_else(|| parse_result.metadata.session_id.clone());
            let session_uuid = Uuid::parse_str(&session_id)
                .context("storage-v2 OpenCode session id is not a UUID")?;
            if crate::state::deleted_session::suppresses(
                conn,
                &session_id,
                &crate::state::deleted_session::host_key(
                    &capabilities.tenant_id,
                    &capabilities.machine_id,
                ),
            )? {
                // The host deleted this session and refuses every envelope for
                // it; pass its rows over here instead of one refusal per change.
                source_epoch::acknowledge_position(
                    conn,
                    resolution.source_epoch,
                    SourceLane::Durable,
                    range_start,
                    logical_len,
                )?;
                continue;
            }
            crate::state::preview_links::observe(conn, &session_id, &parse_result);
            if let Err(error) =
                crate::state::session_title::observe_parse_result(conn, &session_id, &parse_result)
            {
                tracing::warn!(session_id, error = %error, "Unable to persist local OpenCode prompt title");
            }
            let start =
                usize::try_from(range_start).context("OpenCode range start exceeds usize")?;
            let end = usize::try_from(range_end).context("OpenCode range end exceeds usize")?;
            let selected = &stream.records[start..end];
            let identity = EnvelopeIdentity {
                tenant_id: capabilities.tenant_id.clone(),
                machine_id: capabilities.machine_id.clone(),
                provider: "opencode".to_string(),
                opaque_source_id: opaque_source_id.clone(),
                source_epoch: resolution.source_epoch,
                range_kind: RangeKind::RecordOrdinal,
                range_start,
                range_end,
                record_hashes: storage_v2_contract::hash_records(selected),
            };
            let expected_envelope_id = hex_hash(storage_v2_contract::envelope_id(&identity)?);
            let previous_provider_session_id = if range_start == 0 {
                if let Some(managed_session_id) = managed_session_id.as_deref() {
                    source_epoch::previous_provider_session_id(
                        conn,
                        resolution.source_epoch,
                        "opencode",
                        managed_session_id,
                    )?
                    .or(FileState::new(conn).previous_provider_session_id(
                        &candidate.source_key,
                        managed_session_id,
                        "opencode",
                    )?)
                } else {
                    None
                }
            } else {
                None
            };
            source_epoch::record_provider_session_id(
                conn,
                resolution.source_epoch,
                &candidate.provider_session_id,
            )?;
            let mut render_records = opencode_render_records_for_range(
                &parse_result,
                &source_ordinals,
                &fact_ordinals,
                range_start,
                range_end,
            )?;
            if previous_provider_session_id
                .as_deref()
                .is_some_and(|previous| previous != candidate.provider_session_id.as_str())
            {
                capture_witness.previous_provider_session_id = previous_provider_session_id.clone();
                insert_conversation_reset_boundary(
                    &mut render_records,
                    resolution.source_epoch,
                    range_start,
                    &resolution.opened_at,
                    &session_id,
                    previous_provider_session_id.as_deref().unwrap_or_default(),
                    &candidate.provider_session_id,
                )?;
            }
            let event_count = render_records.len();
            let render_generation = render_generation_id(session_uuid);
            let session = session_facts(
                "opencode",
                &parse_result.metadata,
                &render_records,
                &resolution.opened_at,
            )?;
            let media_objects = opencode_media_objects_for_range(
                &parse_result,
                &source_ordinals,
                range_start,
                range_end,
            )?;
            let witness_fact = opencode_capture_witness_fact(
                &capture_witness,
                &resolution.opened_at,
                range_start,
            )?;
            let prepared = PreparedStorageV2Envelope {
                envelope: StorageV2Envelope {
                    protocol_version: 2,
                    tenant_id: capabilities.tenant_id.clone(),
                    machine_id: capabilities.machine_id.clone(),
                    session_id,
                    provider: "opencode".to_string(),
                    opaque_source_id,
                    source_epoch: resolution.source_epoch.to_string(),
                    predecessor_source_epoch: resolution
                        .predecessor_epoch
                        .map(|value| value.to_string()),
                    epoch_opened_at: resolution.opened_at,
                    range_kind: "record_ordinal".to_string(),
                    range_start,
                    range_end,
                    render: Some(StorageV2Render {
                        generation_id: render_generation.to_string(),
                        parser_revision: PARSER_REVISION.to_string(),
                        ordering_revision: ORDERING_REVISION.to_string(),
                        records: render_records,
                    }),
                    media: storage_v2_media_refs(&media_objects),
                    session,
                    records: selected
                        .iter()
                        .enumerate()
                        .map(|(offset, bytes)| {
                            StorageV2Record::from_bytes(range_start + offset as u64, bytes.to_vec())
                        })
                        .collect(),
                    facts: std::iter::once(witness_fact)
                        .chain(opencode_provider_facts_for_range(
                            &parse_result,
                            &fact_source_ordinals,
                            range_start,
                            range_end,
                        )?)
                        .collect(),
                    expected_envelope_id,
                },
                source_epoch: resolution.source_epoch,
                range_start,
                range_end,
                event_count,
                has_reply_evidence: parse_result
                    .events
                    .iter()
                    .any(|event| matches!(event.role, Role::Assistant | Role::Tool)),
                raw_bytes,
                has_more: range_end < logical_len || candidate_index + 1 < candidates.len(),
                media_objects,
            };
            return persist_prepared(conn, &path_text, prepared).map(|prepared| {
                OpenCodePreparationOutcome::Envelope {
                    prepared,
                    is_history,
                }
            });
        }
    }
    if *waited {
        if let Some(delay) =
            pending_source_envelope::next_unblocked_wake_delay_for_path(conn, &canonical_path)?
        {
            return Ok(OpenCodePreparationOutcome::RetryAfter(delay));
        }
    }
    Ok(OpenCodePreparationOutcome::Current)
}

/// The capture witness for one OpenCode envelope, first among its facts.
pub(super) fn opencode_capture_witness_fact(
    witness: &opencode_db::OpenCodeWitness,
    epoch_opened_at: &str,
    range_start: u64,
) -> Result<StorageV2ProviderFact> {
    Ok(super::prepare::witness_fact(
        DateTime::parse_from_rfc3339(epoch_opened_at)
            .context("source epoch opened_at is not RFC 3339")?
            .with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        range_start,
        serde_json::json!({ "opencode": witness }),
    ))
}
