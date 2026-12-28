//! Sending prepared envelopes (file, OpenCode, Cursor store, Cursor ACP).

use super::*;

#[cfg(test)]
pub(crate) async fn ship_next_envelope(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    session_id_override: Option<&str>,
    lane: &str,
    request_timeout: Duration,
) -> Result<Option<StorageV2ShipOutcome>> {
    Ok(
        match ship_next_envelope_or_hold(
            conn,
            client,
            capabilities,
            path,
            provider,
            session_id_override,
            lane,
            request_timeout,
        )
        .await?
        {
            ShipNext::Shipped(outcome) => Some(outcome),
            ShipNext::Current | ShipNext::AwaitingWrite | ShipNext::Held(_) => None,
            other => anyhow::bail!("unexpected file ship result: {other:?}"),
        },
    )
}

pub(crate) async fn ship_next_envelope_or_hold(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    provider: &str,
    session_id_override: Option<&str>,
    lane: &str,
    request_timeout: Duration,
) -> Result<ShipNext> {
    // Imported history waits once the Runtime Host has said the tenant's import
    // budget is spent, and only when it has bytes to send: a finished source is
    // current, not held.
    let history = crate::import_history::is_history(lane, path);
    let history_client;
    let client = if history {
        if let Some(wait) = crate::import_history::hold_remaining() {
            if history_has_unshipped_bytes(conn, provider, path) {
                return Ok(ShipNext::Held(wait));
            }
        }
        history_client = client.for_history_import();
        &history_client
    } else {
        client
    };
    // A source this machine never shipped may already be on the host (reinstall,
    // migration, wiped state): continue its epoch instead of replaying the file.
    adopt_host_epoch_if_unshipped(conn, client, capabilities, path, provider, request_timeout)
        .await?;
    let maximum_batch_bytes = if lane == "live" {
        live_catch_up_batch_bytes(live_lag_bytes(conn, provider, path))
    } else {
        BACKLOG_TARGET_BATCH_BYTES
    };
    let step = {
        // Images in imported history are shrunk here, once, before they are
        // hashed, stored in the outbox or uploaded. No `.await` in this scope.
        let _shrink = crate::media_redaction::ImageShrinkScope::enter(history);
        preparation_result(prepare_file_step(
            conn,
            capabilities,
            path,
            provider,
            session_id_override,
            maximum_batch_bytes,
        ))?
    };
    match step {
        FileStep::Ready(prepared) => {
            ship_when_due(conn, client, capabilities, *prepared, lane, request_timeout).await
        }
        FileStep::Current => Ok(ShipNext::Current),
        FileStep::Continue => Ok(ShipNext::Continue),
        FileStep::Wait(FileWait::Claim(delay)) => Ok(ShipNext::Held(delay)),
        FileStep::Wait(FileWait::Changed) => {
            Ok(ShipNext::Held(crate::daemon::LIVE_LOCAL_RETRY_DELAY))
        }
        FileStep::Wait(FileWait::Incomplete) => Ok(ShipNext::AwaitingWrite),
    }
}

/// Whether a history source still has bytes to send. Handles both plain files
/// and compressed Codex `.jsonl.zst` rollouts (whose durable identity is the
/// uncompressed `.jsonl` path and whose decompressed length comes from zstd
/// frame headers via `compressed_source`).
pub(super) fn history_has_unshipped_bytes(conn: &Connection, provider: &str, path: &Path) -> bool {
    if provider.eq_ignore_ascii_case("codex") {
        let compressed_path = if crate::compressed_source::is_compressed_transcript(path) {
            Some(path.to_path_buf())
        } else if !path.exists() {
            let mut candidate = path.as_os_str().to_os_string();
            candidate.push(".zst");
            let candidate = PathBuf::from(candidate);
            candidate.exists().then_some(candidate)
        } else {
            None
        };
        if let Some(compressed) = compressed_path {
            let identity = crate::compressed_source::uncompressed_path(&compressed);
            if identity.exists() {
                // Mid-compression both exist; the plain file owns the source until it goes.
                return false;
            }
            let canonical_identity = stable_source_path(&identity);
            return match durable_lane_position(conn, "codex", &canonical_identity.to_string_lossy())
            {
                Ok(Some(position)) => {
                    !crate::compressed_source::fully_shipped(&compressed, position).unwrap_or(false)
                }
                Ok(None) => crate::compressed_source::content_size(&compressed)
                    .map_or(true, |size| size > 0),
                Err(_) => true,
            };
        }
    }
    let Ok(metadata) = std::fs::metadata(path) else {
        return true;
    };
    let canonical = stable_source_path(path);
    match durable_lane_position(conn, provider, &canonical.to_string_lossy()) {
        Ok(Some(position)) => metadata.len() > position,
        Ok(None) => metadata.len() > 0,
        Err(_) => true,
    }
}

fn cursor_acp_has_unshipped_bytes(conn: &Connection, path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return true;
    };
    let Some(session_id) = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
    else {
        return true;
    };
    let Some(run_id) = path.file_stem().and_then(|v| v.to_str()) else {
        return true;
    };
    let opaque_source_id = format!("cursor-acp-v1:{session_id}:{run_id}");
    if pending_source_envelope::load_for_source(conn, "cursor", &opaque_source_id)
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    match source_epoch::active_source_epoch(conn, "cursor", &opaque_source_id) {
        Ok(Some(epoch)) => match source_epoch::lane_position(conn, epoch, SourceLane::Durable) {
            Ok(position) => metadata.len() > position,
            Err(_) => true,
        },
        Ok(None) => metadata.len() > 0,
        Err(_) => true,
    }
}

/// A live wake or discovery scan can reach the same pending request before
/// the retry timer, including after a restart. Gate all automatic sends here.
async fn ship_when_due(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    prepared: PreparedStorageV2Envelope,
    lane: &str,
    request_timeout: Duration,
) -> Result<ShipNext> {
    if let Some(delay) =
        pending_source_envelope::retry_delay_for_epoch(conn, prepared.source_epoch)?
    {
        return Ok(ShipNext::RetryAfter(delay));
    }
    ship_prepared_envelope(conn, client, capabilities, prepared, lane, request_timeout)
        .await
        .map(ShipNext::Shipped)
}

pub(crate) async fn ship_prepared_envelope(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    prepared: PreparedStorageV2Envelope,
    lane: &str,
    request_timeout: Duration,
) -> Result<StorageV2ShipOutcome> {
    let pending = pending_source_envelope::load_for_epoch(conn, prepared.source_epoch)?
        .context("prepared storage-v2 envelope is not durable")?;
    validate_pending_matches_prepared(&pending, &prepared)?;
    if pending.blocked_at.is_some() {
        // Every blocked source gets one host-truth re-examination when it is
        // due, whatever its provider. This branch used to be gated on
        // `provider == "cursor"`, so a blocked Claude, Codex, OpenCode or
        // Antigravity source returned `StorageV2SourceBlocked` below without
        // ever touching the wire again — recovery existed only for the
        // provider whose incident prompted it, and every other provider's
        // blocks were permanent by default.
        //
        // Re-examination starts from current host manifests. Admission
        // conflicts retry the exact frozen request to obtain typed evidence;
        // human-readable block detail is never parsed as control state.
        // Whether it is due yet is `reexamine_blocked_source`'s question.
        let reexamined = reexamine_blocked_source(
            conn,
            client,
            capabilities,
            &pending,
            &prepared,
            lane,
            request_timeout,
        )
        .await;
        if let Some(deleted) = session_deleted(&reexamined) {
            return drop_deleted_session(conn, capabilities, &pending, &prepared, &deleted);
        }
        if reexamined? {
            return Ok(StorageV2ShipOutcome {
                bytes_shipped: 0,
                events_shipped: 0,
                has_more: true,
            });
        }
    }
    if let Some(blocked_at) = pending.blocked_at.as_deref() {
        return Err(StorageV2SourceBlocked {
            source_epoch: prepared.source_epoch,
            kind: pending
                .block_kind
                .clone()
                .unwrap_or_else(|| "source_blocked".to_string()),
            detail: pending
                .block_detail
                .clone()
                .unwrap_or_else(|| format!("blocked at {blocked_at}")),
            newly_blocked: false,
        }
        .into());
    }
    let (was_retry, wire_body) =
        match prepare_pending_for_send(conn, capabilities, &pending, &prepared)? {
            PendingSendPrep::Ready {
                was_retry,
                wire_body,
            } => (was_retry, wire_body),
            PendingSendPrep::Blocked(err) => return Err(err),
        };
    crate::media_upload::ensure_storage_v2_media_uploaded(
        client,
        capabilities,
        &prepared.media_objects,
        lane,
        Some(request_timeout),
    )
    .await?;
    let receipt = match client
        .ship_storage_v2_body(
            &capabilities.ingest_path,
            lane,
            wire_body,
            capabilities.envelope_body_encoding(),
            &pending.envelope_id,
            Some(request_timeout),
        )
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => {
            if let Some(outcome) =
                settle_terminal_ship_error(conn, capabilities, &pending, &prepared, &error)?
            {
                return Ok(outcome);
            }
            if let Some(conflict) =
                error.downcast_ref::<crate::shipping::client::StorageV2Conflict>()
            {
                if let Some(outcome) = reconcile_cursor_render_generation_conflict(
                    conn, &pending, &prepared, conflict,
                )? {
                    return Ok(outcome);
                }
                if let Some(outcome) = reconcile_storage_v2_conflict(
                    conn,
                    client,
                    &pending,
                    &prepared,
                    conflict,
                    request_timeout,
                )
                .await?
                {
                    return Ok(outcome);
                }
                return block_source(
                    conn,
                    prepared.source_epoch,
                    &conflict.code,
                    &conflict.response_body,
                );
            }
            if error.chain().all(|cause| {
                cause
                    .downcast_ref::<crate::shipping::client::StorageV2Backpressure>()
                    .is_none()
            }) {
                let delay = pending_source_envelope::transient_retry_backoff(
                    pending.attempt_count.saturating_add(1),
                );
                let _ = pending_source_envelope::defer_transient_retry(
                    conn,
                    prepared.source_epoch,
                    delay,
                );
            }
            return Err(error);
        }
    };
    settle_accepted_receipt(conn, &prepared, &receipt, was_retry)
}

pub(super) enum PendingSendPrep {
    Ready { was_retry: bool, wire_body: Vec<u8> },
    Blocked(anyhow::Error),
}

pub(super) fn prepare_pending_for_send(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    pending: &PendingSourceEnvelope,
    prepared: &PreparedStorageV2Envelope,
) -> Result<PendingSendPrep> {
    if prepared.envelope.tenant_id != capabilities.tenant_id
        || prepared.envelope.machine_id != capabilities.machine_id
    {
        return match block_source::<()>(
            conn,
            prepared.source_epoch,
            "storage_target_changed",
            "durable envelope tenant or machine does not match current Runtime Host capabilities",
        ) {
            Ok(_) => unreachable!("block_source always returns Err"),
            Err(err) => Ok(PendingSendPrep::Blocked(err)),
        };
    }
    let was_retry = pending.attempt_count > 0;
    pending_source_envelope::mark_attempt(conn, prepared.source_epoch)?;
    let wire_body = super::wire_body_for_provider(
        pending,
        capabilities,
        Some(prepared.envelope.provider.as_str()),
    )?;
    Ok(PendingSendPrep::Ready {
        was_retry,
        wire_body,
    })
}

pub(super) fn settle_terminal_ship_error(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    pending: &PendingSourceEnvelope,
    prepared: &PreparedStorageV2Envelope,
    error: &anyhow::Error,
) -> Result<Option<StorageV2ShipOutcome>> {
    if let Some(deleted) = error.downcast_ref::<crate::shipping::client::StorageV2SessionDeleted>()
    {
        return drop_deleted_session(conn, capabilities, pending, prepared, deleted).map(Some);
    }
    // The host called the envelope invalid. Blocking stops the hot
    // retry loop and makes the verdict visible in health; reconcile
    // still re-POSTs the stored body on a slow backoff, because the
    // verdict can be the host's bug and a host fix clears it.
    // `longhouse shipping discard` re-prepares from current code when
    // the envelope itself is at fault.
    if let Some(rejected) =
        error.downcast_ref::<crate::shipping::client::StorageV2EnvelopeRejected>()
    {
        if pending_source_envelope::refusal_is_server_older(&rejected.code, &rejected.message) {
            return block_source(
                conn,
                prepared.source_epoch,
                pending_source_envelope::SERVER_OLDER_KIND,
                &format!(
                    "{} {} Host said ({}: {}).",
                    pending_source_envelope::SERVER_OLDER_MESSAGE,
                    pending_source_envelope::SERVER_OLDER_HINT,
                    rejected.code,
                    rejected.message
                ),
            )
            .map(Some);
        }
        return block_source(
            conn,
            prepared.source_epoch,
            "envelope_rejected",
            &format!(
                "Runtime Host rejected the envelope as invalid ({}: {}). The stored \
                 body is retried on a slow backoff, so a host-side fix clears this by \
                 itself. Details: {}",
                rejected.code, rejected.message, rejected.response_body
            ),
        )
        .map(Some);
    }
    Ok(None)
}

pub(super) fn settle_accepted_receipt(
    conn: &mut Connection,
    prepared: &PreparedStorageV2Envelope,
    receipt: &crate::storage_v2_wire::StorageV2Receipt,
    was_retry: bool,
) -> Result<StorageV2ShipOutcome> {
    // The host took an envelope for this session, so any deletion
    // recorded for it no longer holds.
    if crate::state::deleted_session::clear(conn, &prepared.envelope.session_id)? {
        tracing::info!(
            session_id = prepared.envelope.session_id,
            "Runtime Host accepted a session it had reported deleted; shipping it again"
        );
    }
    pending_source_envelope::acknowledge_and_delete(
        conn,
        prepared.source_epoch,
        &receipt.envelope_id,
        prepared.range_start,
        prepared.range_end,
    )?;
    Ok(StorageV2ShipOutcome {
        bytes_shipped: prepared.raw_bytes,
        events_shipped: prepared.event_count,
        has_more: prepared.has_more || was_retry,
    })
}

/// Deterministic test seam exercising the exact production pending-envelope
/// validation, attempt tracking, wire-body framing, receipt acknowledgement,
/// and error-settlement transitions over an injected transport.
#[cfg(test)]
pub(super) fn ship_prepared_with_transport<F>(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    prepared: &PreparedStorageV2Envelope,
    lane: &str,
    send: F,
) -> Result<StorageV2ShipOutcome>
where
    F: FnOnce(
        &str,
        &PendingSourceEnvelope,
        &[u8],
    ) -> Result<crate::storage_v2_wire::StorageV2Receipt>,
{
    let pending = pending_source_envelope::load_for_epoch(conn, prepared.source_epoch)?
        .context("prepared storage-v2 envelope is not durable")?;
    validate_pending_matches_prepared(&pending, prepared)?;
    if let Some(blocked_at) = pending.blocked_at.as_deref() {
        return Err(StorageV2SourceBlocked {
            source_epoch: prepared.source_epoch,
            kind: pending
                .block_kind
                .clone()
                .unwrap_or_else(|| "source_blocked".to_string()),
            detail: pending
                .block_detail
                .clone()
                .unwrap_or_else(|| format!("blocked at {blocked_at}")),
            newly_blocked: false,
        }
        .into());
    }
    let (was_retry, wire_body) =
        match prepare_pending_for_send(conn, capabilities, &pending, prepared)? {
            PendingSendPrep::Ready {
                was_retry,
                wire_body,
            } => (was_retry, wire_body),
            PendingSendPrep::Blocked(err) => return Err(err),
        };
    match send(lane, &pending, &wire_body) {
        Ok(receipt) => settle_accepted_receipt(conn, prepared, &receipt, was_retry),
        Err(error) => {
            if let Some(outcome) =
                settle_terminal_ship_error(conn, capabilities, &pending, prepared, &error)?
            {
                return Ok(outcome);
            }
            Err(error)
        }
    }
}

fn session_deleted(
    result: &Result<bool>,
) -> Option<crate::shipping::client::StorageV2SessionDeleted> {
    result
        .as_ref()
        .err()?
        .downcast_ref::<crate::shipping::client::StorageV2SessionDeleted>()
        .cloned()
}

/// The host deleted this envelope's session and refuses envelopes for it.
/// Retrying the stored body cannot succeed, so drop it the way the host did:
/// record the session as deleted by this host, so the preparer passes its
/// later bytes over until the record is due a recheck, and move this source's
/// cursor past the envelope. The transcript stays on disk; only the upload
/// stops. If the host takes the session back (a restore, an undelete, a stale
/// 410), the next recheck's envelope is accepted and clears the record, and a
/// host behind the cursor is resynced by the conflict path.
fn drop_deleted_session(
    conn: &mut Connection,
    capabilities: &StorageV2Capabilities,
    pending: &PendingSourceEnvelope,
    prepared: &PreparedStorageV2Envelope,
    deleted: &crate::shipping::client::StorageV2SessionDeleted,
) -> Result<StorageV2ShipOutcome> {
    let session_id = prepared.envelope.session_id.as_str();
    crate::state::deleted_session::record(
        conn,
        session_id,
        &crate::state::deleted_session::host_key(&capabilities.tenant_id, &capabilities.machine_id),
        &deleted.message,
    )?;
    pending_source_envelope::acknowledge_and_delete(
        conn,
        prepared.source_epoch,
        &pending.envelope_id,
        prepared.range_start,
        prepared.range_end,
    )?;
    tracing::info!(
        session_id,
        provider = prepared.envelope.provider,
        source_epoch = %prepared.source_epoch,
        "Runtime Host deleted this session; its later turns are no longer uploaded"
    );
    Ok(StorageV2ShipOutcome {
        bytes_shipped: 0,
        events_shipped: 0,
        has_more: prepared.has_more,
    })
}

pub(crate) async fn ship_next_opencode_envelope(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    db_path: &Path,
    lane: &str,
    request_timeout: Duration,
) -> Result<ShipNext> {
    let (prepared, is_history) = match preparation_result(prepare_next_opencode_envelope_outcome(
        conn,
        capabilities,
        db_path,
    ))? {
        OpenCodePreparationOutcome::Envelope {
            prepared,
            is_history,
        } => (prepared, is_history),
        OpenCodePreparationOutcome::Current => return Ok(ShipNext::Current),
        OpenCodePreparationOutcome::RetryAfter(delay) => return Ok(ShipNext::RetryAfter(delay)),
        OpenCodePreparationOutcome::Held(delay) => return Ok(ShipNext::Held(delay)),
    };
    // One SQLite database holds both active and historical OpenCode sessions.
    // A live wake on the DB must never smuggle a stale history candidate past
    // the host's import budget on the live lane.
    let history_client;
    let (effective_client, effective_lane) = if is_history {
        history_client = client.for_history_import();
        (&history_client, "repair")
    } else {
        (client, lane)
    };
    ship_when_due(
        conn,
        effective_client,
        capabilities,
        prepared,
        effective_lane,
        request_timeout,
    )
    .await
}

pub(crate) async fn ship_next_cursor_envelope(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    db_path: &Path,
    lane: &str,
    request_timeout: Duration,
) -> Result<ShipNext> {
    let history = crate::import_history::is_wal_db_history(lane, db_path);
    let history_client;
    let client = if history {
        if let Some(wait) = crate::import_history::hold_remaining() {
            let canonical_path = stable_source_path(db_path);
            let path_text = canonical_path.to_string_lossy();
            let store_stamp = wal_database_stamp(db_path);
            let settled =
                cursor_store_is_settled(conn, &path_text, store_stamp.as_deref()).unwrap_or(false);
            if !settled {
                return Ok(ShipNext::Held(wait));
            }
        }
        history_client = client.for_history_import();
        &history_client
    } else {
        client
    };
    let maximum_batch_bytes = if lane == "live" {
        LIVE_TARGET_BATCH_BYTES as u64
    } else {
        capabilities.max_raw_record_bytes
    };
    let prepared = {
        let _shrink = crate::media_redaction::ImageShrinkScope::enter(history);
        preparation_result(prepare_next_cursor_envelope_outcome_with_limit(
            conn,
            capabilities,
            db_path,
            maximum_batch_bytes,
        ))?
    };
    match prepared {
        CursorPreparationOutcome::Envelope(prepared) => {
            if let Some(pending) =
                pending_source_envelope::load_for_epoch(conn, prepared.source_epoch)?
            {
                if pending.blocked_at.is_some() {
                    return if reexamine_blocked_source(
                        conn,
                        client,
                        capabilities,
                        &pending,
                        &prepared,
                        lane,
                        request_timeout,
                    )
                    .await?
                    {
                        Ok(ShipNext::Continue)
                    } else {
                        Ok(ShipNext::Current)
                    };
                }
            }
            ship_when_due(conn, client, capabilities, prepared, lane, request_timeout).await
        }
        CursorPreparationOutcome::Current => Ok(ShipNext::Current),
        CursorPreparationOutcome::WaitingOnClaim => Ok(ShipNext::WaitingOnClaim),
        CursorPreparationOutcome::Continue => Ok(ShipNext::Continue),
    }
}

pub(crate) async fn ship_next_cursor_acp_envelope(
    conn: &mut Connection,
    client: &ShipperClient,
    capabilities: &StorageV2Capabilities,
    path: &Path,
    lane: &str,
    request_timeout: Duration,
) -> Result<ShipNext> {
    let history = crate::import_history::is_history(lane, path);
    let history_client;
    let client = if history {
        if let Some(wait) = crate::import_history::hold_remaining() {
            if cursor_acp_has_unshipped_bytes(conn, path) {
                return Ok(ShipNext::Held(wait));
            }
        }
        history_client = client.for_history_import();
        &history_client
    } else {
        client
    };
    let prepared = {
        let _shrink = crate::media_redaction::ImageShrinkScope::enter(history);
        preparation_result(prepare_next_cursor_acp_envelope(conn, capabilities, path))?
    };
    let Some(prepared) = prepared else {
        return Ok(ShipNext::Current);
    };
    ship_when_due(conn, client, capabilities, prepared, lane, request_timeout).await
}
