//! Per-path shipping jobs: retries, ready-work pumping and `run_path_job`.

use super::*;

pub(super) fn queue_storage_v2_pending_retry_paths(
    scheduler: &mut PathScheduler,
    conn: &rusqlite::Connection,
    archive_repair_mode: ArchiveRepairMode,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
) -> Result<usize> {
    if read_archive_repair_control().is_paused(archive_repair_mode) {
        tracing::debug!("Immutable storage-v2 retry paused by local control file");
        return Ok(0);
    }
    let mut queued = 0usize;
    for pending in crate::state::pending_source_envelope::retry_paths(conn)? {
        let Some(provider) = discovery::canonical_provider_name(&pending.provider) else {
            tracing::warn!(
                provider = %pending.provider,
                path = %pending.source_path,
                "Skipping storage-v2 pending retry with unknown provider"
            );
            continue;
        };
        let path = PathBuf::from(pending.source_path);
        if retry_admission_open(&path, deferred_retries) {
            scheduler.enqueue_observed_with_estimated_bytes(
                path,
                provider,
                WorkPriority::Retry,
                STORAGE_V2_PENDING_RETRY_OBSERVATION_SOURCE,
                now_ms(),
                Some(pending.raw_bytes),
            );
            queued += 1;
        }
    }
    Ok(queued)
}

pub(super) fn queue_failed_shipment_retries_if_idle(
    scheduler: &mut PathScheduler,
    conn: &rusqlite::Connection,
    offline: bool,
    archive_repair_mode: ArchiveRepairMode,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
) -> Result<usize> {
    if offline || scheduler.has_pending_work() {
        return Ok(0);
    }
    queue_storage_v2_pending_retry_paths(scheduler, conn, archive_repair_mode, deferred_retries)
}

pub(super) fn work_context(priority: WorkPriority) -> &'static str {
    match priority {
        WorkPriority::Live => "live_transcript",
        WorkPriority::Retry => FAILED_SHIPMENT_RETRY_CONTEXT,
        WorkPriority::Scan => "reconciliation_scan",
    }
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Path preparation, SQLite, compression, and acknowledgements can block.
/// Construct and poll their non-Send futures away from the LocalSet that owns
/// live wake/control dispatch. Scheduler admission still bounds these workers.
pub(super) fn spawn_path_worker<T, Work, Fut>(
    tasks: &mut JoinSet<Option<T>>,
    mut shutdown: watch::Receiver<bool>,
    work: Work,
) where
    T: Send + 'static,
    Work: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
{
    let runtime = tokio::runtime::Handle::current();
    tasks.spawn_blocking(move || {
        runtime.block_on(async move {
            let cancelled = *shutdown.borrow();
            if cancelled {
                return None;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => None,
                value = work() => Some(value),
            }
        })
    });
}

pub(super) fn start_ready_jobs(
    scheduler: &mut PathScheduler,
    in_flight: &mut JoinSet<Option<PathTaskResult>>,
    task_context: &PathTaskContext,
    live_only: bool,
) {
    let mut next_job = if live_only {
        scheduler.pop_launchable_live()
    } else {
        scheduler.pop_launchable()
    };
    while let Some(job) = next_job {
        let task_context = task_context.clone();
        let shutdown = task_context.shutdown.subscribe();
        let trace = ship_trace_for(&job.observation);
        spawn_path_worker(in_flight, shutdown, move || {
            crate::ship_trace::scope(trace, run_path_job(job, task_context))
        });
        next_job = if live_only {
            scheduler.pop_launchable_live()
        } else {
            scheduler.pop_launchable()
        };
    }
}

/// The timing a live envelope POST reports (`crate::ship_trace`).
fn ship_trace_for(observation: &ObservationTrace) -> crate::ship_trace::ShipTrace {
    crate::ship_trace::ShipTrace {
        observed_at_ms: observation.observed_at_ms,
        latest_observed_at_ms: observation
            .latest_observed_at_ms
            .unwrap_or(observation.observed_at_ms)
            .max(observation.observed_at_ms),
        enqueued_at_ms: observation.enqueued_at_ms,
        admitted_at_ms: observation
            .admitted_at_ms
            .unwrap_or(observation.enqueued_at_ms),
        started_at_ms: now_ms(),
    }
}

pub(super) fn pump_ready_local_work(
    scheduler: &mut PathScheduler,
    in_flight: &mut JoinSet<Option<PathTaskResult>>,
    task_context: &PathTaskContext,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
    shipping_progress: &mut heartbeat::ShippingProgressObservation,
    offline: bool,
    background_paused: bool,
) {
    if known_pending_local_work(scheduler, deferred_retries, background_paused) {
        shipping_progress.observe_pending_work(true, Instant::now());
    }
    drain_due_local_retries(scheduler, deferred_retries);
    start_ready_jobs(
        scheduler,
        in_flight,
        task_context,
        local_work_is_live_only(offline, background_paused),
    );
}

pub(super) fn known_pending_local_work(
    scheduler: &PathScheduler,
    deferred_retries: &HashMap<PathBuf, DeferredRetry>,
    background_paused: bool,
) -> bool {
    if background_paused {
        scheduler.has_pending_priority(WorkPriority::Live)
            || deferred_retries
                .values()
                .any(|retry| retry.priority == WorkPriority::Live)
    } else {
        scheduler.has_pending_work() || !deferred_retries.is_empty()
    }
}

pub(super) fn local_work_is_live_only(offline: bool, background_paused: bool) -> bool {
    offline || background_paused
}

pub(super) fn drain_due_local_retries(
    scheduler: &mut PathScheduler,
    deferred_retries: &mut HashMap<PathBuf, DeferredRetry>,
) {
    let now = Instant::now();
    let mut ready_paths: Vec<_> = deferred_retries
        .iter()
        .filter_map(|(path, retry)| {
            (retry.due_at <= now).then_some((retry.observation.observed_at_ms, path.clone()))
        })
        .collect();
    // Preserve newest-first ordering when multiple retries or post-hold paths
    // become due at once.
    ready_paths.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));

    for (_, path) in ready_paths {
        if let Some(retry) = deferred_retries.remove(&path) {
            scheduler.enqueue_observation(path, retry.provider, retry.priority, retry.observation);
        }
    }
}

#[cfg(test)]
pub(super) fn ignore_transcript_shipping_for_signals(
    _conn: &rusqlite::Connection,
    signals: Vec<outbox::DrainedPresenceSignal>,
) {
    if !signals.is_empty() {
        tracing::debug!(
            signal_count = signals.len(),
            "Hook outbox signals do not schedule transcript shipping"
        );
    }
}

#[cfg(test)]
pub(super) fn filter_new_outbox_signals(
    signals: Vec<outbox::DrainedPresenceSignal>,
    seen: &mut HashSet<String>,
) -> Vec<outbox::DrainedPresenceSignal> {
    if seen.len() > 4096 {
        seen.clear();
    }

    signals
        .into_iter()
        .filter(|signal| seen.insert(outbox_signal_mark(signal)))
        .collect()
}

#[cfg(test)]
pub(super) fn outbox_signal_mark(signal: &outbox::DrainedPresenceSignal) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        signal.provider,
        signal.session_id,
        signal.phase,
        signal.observed_at.timestamp_millis(),
        signal
            .transcript_path
            .as_ref()
            .map(|path| path.to_string_lossy())
            .unwrap_or_default(),
    )
}

#[tracing::instrument(
    level = "info",
    name = "engine.path_job",
    skip(task_context),
    fields(
        longhouse.provider = %job.provider,
        longhouse.work_context = %work_context(job.priority),
    )
)]
pub(super) async fn run_path_job(job: PathJob, task_context: PathTaskContext) -> PathTaskResult {
    let task_started = Instant::now();
    let settled_claim_generation = task_context.claim_generations.current(job.provider);
    let settled_stamp = discovery::scan_stamp_for_path(&job.path, job.provider);
    let mut result = PathTaskResult {
        job,
        events_shipped: 0,
        bytes_shipped: 0,
        had_connect_error: false,
        had_fatal_db_error: false,
        rerun_priority: None,
        local_retry_after: None,
        local_retry_priority: None,
        reconciled_to_head: false,
        settled_stamp,
        settled_claim_generation,
        processing_elapsed: Duration::ZERO,
    };

    // Prefer an already-idle pooled connection directly (O(1) mutex pop); only
    // hop through `spawn_blocking` on a cold open so we avoid a second blocking
    // thread dispatch on every path job while keeping cold SQLite opens off the
    // LocalSet.
    let db_pool = task_context.db_pool.clone();
    let mut conn = match db_pool.try_get_idle() {
        Some(conn) => conn,
        None => match tokio::task::spawn_blocking(move || db_pool.get()).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) => {
                if crate::state::db::is_fatal_sqlite_storage_error(&e) {
                    result.had_fatal_db_error = true;
                    task_context.db_pool.clear_idle();
                }
                if task_context.tracker.record_error() {
                    tracing::warn!(
                        "Error opening shipper DB for {}: {}",
                        result.job.path.display(),
                        e
                    );
                }
                result.local_retry_after = Some(local_retry_delay(result.job.priority));
                return finish_path_task(result, task_started);
            }
            Err(e) => {
                if task_context.tracker.record_error() {
                    tracing::warn!(
                        "Shipper DB checkout task failed for {}: {}",
                        result.job.path.display(),
                        e
                    );
                }
                result.local_retry_after = Some(local_retry_delay(result.job.priority));
                return finish_path_task(result, task_started);
            }
        },
    };

    let writer_lane = if result.job.priority == WorkPriority::Live {
        crate::state::db::WriterLane::Live
    } else {
        crate::state::db::WriterLane::Backlog
    };
    if let Err(error) = crate::state::db::set_writer_lane(&conn, writer_lane) {
        // A connection whose wait cannot be set is not one to park again.
        conn.discard();
        tracing::warn!(error = %error, "Setting the shipper DB writer lane failed");
    }

    // Storage-v2 is the only transcript lane this engine has; `run` refuses
    // to start without it, so capabilities are always present here.
    let capabilities = task_context.storage_v2.as_ref();
    let lane = if result.job.priority == WorkPriority::Live {
        "live"
    } else {
        "repair"
    };
    let stats_lane = if result.job.priority == WorkPriority::Live {
        ShipLane::Live
    } else {
        ShipLane::Repair
    };
    let timeout = if lane == "live" {
        Duration::from_secs(20)
    } else {
        Duration::from_secs(75)
    };
    let ship_started = Instant::now();
    let ship_result = if is_opencode_database_job(&result.job) {
        crate::storage_v2_shipper::ship_next_opencode_envelope(
            &mut conn,
            &task_context.client,
            capabilities,
            &result.job.path,
            lane,
            timeout,
        )
        .await
        .map(|outcome| match outcome {
            crate::storage_v2_shipper::FileShipNext::Shipped(outcome) => {
                PathStorageV2ShipResult::Shipped(outcome)
            }
            crate::storage_v2_shipper::FileShipNext::Current => PathStorageV2ShipResult::Current,
            crate::storage_v2_shipper::FileShipNext::Held(delay) => {
                PathStorageV2ShipResult::Held(delay)
            }
        })
    } else if is_cursor_database_job(&result.job) {
        crate::storage_v2_shipper::ship_next_cursor_envelope(
            &mut conn,
            &task_context.client,
            capabilities,
            &result.job.path,
            lane,
            timeout,
        )
        .await
        .map(|outcome| match outcome {
            crate::storage_v2_shipper::CursorStorageV2ShipResult::Shipped(outcome) => {
                PathStorageV2ShipResult::Shipped(outcome)
            }
            crate::storage_v2_shipper::CursorStorageV2ShipResult::Current => {
                PathStorageV2ShipResult::Current
            }
            crate::storage_v2_shipper::CursorStorageV2ShipResult::WaitingOnClaim => {
                PathStorageV2ShipResult::WaitingOnClaim
            }
            crate::storage_v2_shipper::CursorStorageV2ShipResult::Held(delay) => {
                PathStorageV2ShipResult::Held(delay)
            }
            crate::storage_v2_shipper::CursorStorageV2ShipResult::Continue => {
                PathStorageV2ShipResult::Continue
            }
        })
    } else if is_cursor_acp_source_job(&result.job) {
        crate::storage_v2_shipper::ship_next_cursor_acp_envelope(
            &mut conn,
            &task_context.client,
            capabilities,
            &result.job.path,
            lane,
            timeout,
        )
        .await
        .map(|outcome| match outcome {
            crate::storage_v2_shipper::FileShipNext::Shipped(outcome) => {
                PathStorageV2ShipResult::Shipped(outcome)
            }
            crate::storage_v2_shipper::FileShipNext::Current => PathStorageV2ShipResult::Current,
            crate::storage_v2_shipper::FileShipNext::Held(delay) => {
                PathStorageV2ShipResult::Held(delay)
            }
        })
    } else {
        crate::storage_v2_shipper::ship_next_envelope_or_hold(
            &mut conn,
            &task_context.client,
            capabilities,
            &result.job.path,
            result.job.provider,
            result.job.observation.session_id.as_deref(),
            lane,
            timeout,
        )
        .await
        .map(|outcome| match outcome {
            crate::storage_v2_shipper::FileShipNext::Shipped(outcome) => {
                PathStorageV2ShipResult::Shipped(outcome)
            }
            crate::storage_v2_shipper::FileShipNext::Current => PathStorageV2ShipResult::Current,
            crate::storage_v2_shipper::FileShipNext::Held(delay) => {
                PathStorageV2ShipResult::Held(delay)
            }
        })
    };
    match ship_result {
        Ok(PathStorageV2ShipResult::Shipped(outcome)) => {
            let latency_ms = ship_started.elapsed().as_millis() as u64;
            task_context.ship_stats.record_with_lane_detail_and_stages(
                stats_lane,
                ShipAttemptOutcome::Ok,
                latency_ms,
                None,
                None,
                None,
                outcome.events_shipped as u32,
                outcome.bytes_shipped,
                false,
                None,
            );
            task_context.ship_stats.record_events_and_bytes_shipped(
                stats_lane,
                outcome.events_shipped as u32,
                outcome.bytes_shipped,
                latency_ms,
            );
            if let Some(failures) = task_context.tracker.record_success() {
                tracing::info!(
                    failures,
                    "Storage-v2 shipping recovered after consecutive failures"
                );
            }
            result.events_shipped = outcome.events_shipped;
            result.bytes_shipped = outcome.bytes_shipped;
            if outcome.has_more {
                result.rerun_priority = Some(result.job.priority);
            } else {
                result.reconciled_to_head = true;
            }
            tracing::info!(
                path = %result.job.path.display(),
                provider = result.job.provider,
                lane,
                bytes_shipped = outcome.bytes_shipped,
                events_shipped = outcome.events_shipped,
                "Shipped storage-v2 source envelope"
            );
        }
        Ok(PathStorageV2ShipResult::Current) => {
            result.reconciled_to_head = true;
        }
        Ok(PathStorageV2ShipResult::WaitingOnClaim) => {
            return finish_path_task(result, task_started);
        }
        Ok(PathStorageV2ShipResult::Held(delay)) => {
            // Come back when the claim window or import budget hold closes.
            // OpenCode's DB only returns Held for historical candidates after
            // recent/live ones have been processed, so defer it on Scan rather
            // than holding a Live retry slot.
            result.local_retry_priority = Some(
                if result.job.priority == WorkPriority::Live
                    && is_opencode_database_job(&result.job)
                {
                    WorkPriority::Scan
                } else {
                    result.job.priority
                },
            );
            result.local_retry_after = Some(delay);
            return finish_path_task(result, task_started);
        }
        Ok(PathStorageV2ShipResult::Continue) => {
            result.rerun_priority = Some(result.job.priority);
        }
        Err(error) => {
            if let Some(deferred) = error.chain().find_map(|cause| {
                cause.downcast_ref::<crate::state::source_epoch::RotationDeferred>()
            }) {
                // The source used its hourly epoch budget: hold it until its
                // oldest epoch ages out, like a claim window. Scan priority,
                // so a braked source never holds a live retry slot.
                if crate::state::source_epoch::note_rotation_deferred(deferred) {
                    tracing::warn!(
                        path = %result.job.path.display(),
                        provider = result.job.provider,
                        epochs_last_hour = deferred.epochs_last_hour,
                        retry_after_secs = deferred.retry_after.as_secs(),
                        "Source keeps opening new epochs; holding its next rotation"
                    );
                }
                result.local_retry_priority = Some(WorkPriority::Scan);
                result.local_retry_after = Some(deferred.retry_after);
                return finish_path_task(result, task_started);
            }
            if crate::state::db::is_fatal_sqlite_storage_error(&error) {
                conn.discard();
                task_context.db_pool.clear_idle();
                result.had_fatal_db_error = true;
            }
            if let Some(blocked) =
                error.downcast_ref::<crate::storage_v2_shipper::StorageV2SourceBlocked>()
            {
                if blocked.newly_blocked {
                    task_context.ship_stats.record_with_lane_detail_and_stages(
                        stats_lane,
                        ShipAttemptOutcome::PayloadRejected,
                        ship_started.elapsed().as_millis() as u64,
                        Some(409),
                        Some("storage_v2_source_blocked"),
                        Some(&blocked.to_string()),
                        0,
                        0,
                        false,
                        None,
                    );
                    tracing::warn!(
                        path = %result.job.path.display(),
                        provider = result.job.provider,
                        source_epoch = %blocked.source_epoch,
                        kind = blocked.kind,
                        detail = blocked.detail,
                        "Storage-v2 source quarantined; automatic retries stopped"
                    );
                } else {
                    tracing::debug!(
                        path = %result.job.path.display(),
                        provider = result.job.provider,
                        source_epoch = %blocked.source_epoch,
                        "Skipped already-quarantined storage-v2 source without a network attempt"
                    );
                }
                return finish_path_task(result, task_started);
            }
            if error
                .downcast_ref::<crate::storage_v2_shipper::StorageV2PreparationError>()
                .is_some()
            {
                tracing::warn!(
                    path = %result.job.path.display(),
                    provider = result.job.provider,
                    error = %error,
                    "Storage-v2 source preparation failed; retrying locally"
                );
                let retry_priority = preparation_retry_priority(result.job.priority, &error);
                result.local_retry_priority = Some(retry_priority);
                result.local_retry_after = Some(local_retry_delay(retry_priority));
                return finish_path_task(result, task_started);
            }
            let backpressure = error.chain().find_map(|cause| {
                cause.downcast_ref::<crate::shipping::client::StorageV2Backpressure>()
            });
            let is_import_budget = backpressure.is_some_and(|bp| bp.import_budget_reached);
            let (outcome, http_status, error_kind) = classify_storage_v2_ship_error(&error);
            task_context.ship_stats.record_with_lane_detail_and_stages(
                stats_lane,
                outcome,
                ship_started.elapsed().as_millis() as u64,
                http_status,
                Some(error_kind),
                Some(&error.to_string()),
                0,
                0,
                backpressure.is_some() && !is_import_budget,
                None,
            );
            if let Some(backpressure) = backpressure {
                if !backpressure.import_budget_reached {
                    task_context
                        .limiter
                        .observe_backpressure(Some(backpressure.retry_after));
                }
            }
            if crate::shipping::client::is_connect_error(&error) {
                result.had_connect_error = true;
            }
            if is_import_budget {
                tracing::debug!(
                    path = %result.job.path.display(),
                    provider = result.job.provider,
                    lane,
                    retry_after_secs = backpressure.map(|value| value.retry_after.as_secs_f64()),
                    "Imported history paused at tenant import budget"
                );
                if result.job.priority == WorkPriority::Live {
                    result.local_retry_priority = Some(WorkPriority::Scan);
                }
            } else if task_context
                .client
                .host_link()
                .explains_failure(&format!("{error:#}"))
            {
                tracing::debug!(
                    path = %result.job.path.display(),
                    provider = result.job.provider,
                    lane,
                    error = %error,
                    retry_after_secs = backpressure.map(|value| value.retry_after.as_secs_f64()),
                    "Storage-v2 POST deferred during Runtime Host update"
                );
            } else if task_context.tracker.record_error() {
                tracing::warn!(
                    path = %result.job.path.display(),
                    provider = result.job.provider,
                    lane,
                    error = %error,
                    backpressure_reason = backpressure.map(|value| value.reason.as_str()),
                    "Storage-v2 ship failed; durable cursor remains unchanged"
                );
            }
            let retry_after = backpressure
                .map(|value| {
                    if value.import_budget_reached {
                        value.retry_after
                    } else {
                        storage_v2_backpressure_retry_delay(
                            result.job.priority,
                            value.retry_after,
                            task_context.client.host_link().is_updating(),
                        )
                    }
                })
                .unwrap_or_else(|| {
                    let base = local_retry_delay(result.job.priority);
                    crate::state::pending_source_envelope::next_unblocked_wake_delay_for_path(
                        &conn,
                        &result.job.path,
                    )
                    .ok()
                    .flatten()
                    .map(|persisted| persisted.max(base))
                    .unwrap_or(base)
                });
            result.local_retry_after = Some(retry_after);
            if backpressure.is_none() && result.job.priority == WorkPriority::Live {
                result.local_retry_priority = Some(WorkPriority::Retry);
            }
        }
    }
    finish_path_task(result, task_started)
}

pub(super) fn classify_storage_v2_ship_error(
    error: &anyhow::Error,
) -> (ShipAttemptOutcome, Option<u16>, &'static str) {
    if let Some(backpressure) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::shipping::client::StorageV2Backpressure>())
    {
        if backpressure.import_budget_reached {
            return (
                ShipAttemptOutcome::RetryableClientError,
                Some(503),
                crate::import_history::BUDGET_REACHED_CODE,
            );
        }
        if backpressure.reason == "rate_limited" {
            return (ShipAttemptOutcome::RateLimited, Some(429), "rate_limited");
        }
        return (
            ShipAttemptOutcome::RetryableClientError,
            Some(503),
            "storage_lane_busy",
        );
    }
    if crate::shipping::client::is_connect_error(error) {
        return (
            ShipAttemptOutcome::ConnectError,
            None,
            "storage_v2_connect_failed",
        );
    }
    if let Some(http_error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::shipping::client::StorageV2HttpError>())
    {
        return match http_error.status {
            500..=599 => (
                ShipAttemptOutcome::ServerError,
                Some(http_error.status),
                "storage_v2_server_error",
            ),
            429 => (ShipAttemptOutcome::RateLimited, Some(429), "rate_limited"),
            413 => (
                ShipAttemptOutcome::PayloadTooLarge,
                Some(413),
                "payload_too_large",
            ),
            status => (
                ShipAttemptOutcome::RetryableClientError,
                Some(status),
                "storage_v2_ship_failed",
            ),
        };
    }
    (
        ShipAttemptOutcome::RetryableClientError,
        None,
        "storage_v2_ship_failed",
    )
}

/// The lane a failed preparation retries on.
///
/// A failed preparation drops to the 5 s retry lane, so a source that cannot
/// be prepared does not spin on the live lane. Lock contention is not such a
/// source: it passes, and each attempt already waited out the busy timeout,
/// so a live job retries it on the live lane at the live retry delay.
pub(super) fn preparation_retry_priority(
    priority: WorkPriority,
    error: &anyhow::Error,
) -> WorkPriority {
    if priority == WorkPriority::Live && crate::state::db::is_sqlite_lock_contention(error) {
        WorkPriority::Live
    } else {
        WorkPriority::Retry
    }
}

pub(super) fn finish_path_task(mut result: PathTaskResult, started: Instant) -> PathTaskResult {
    result.processing_elapsed = started.elapsed();
    result
}

impl DaemonState {
    pub(super) fn on_path_task_done(
        &mut self,
        task_result: Option<Result<Option<PathTaskResult>, tokio::task::JoinError>>,
    ) -> Result<()> {
        {
            match task_result {
                Some(Ok(Some(result))) => {
                    let retry_path = result.job.path.clone();
                    let retry_provider = result.job.provider;
                    let reconciled_to_head = result.reconciled_to_head
                        && result.rerun_priority.is_none()
                        && result.local_retry_after.is_none();
                    if result.local_retry_after.is_some() {
                        self.scheduler.complete_without_rerun(&retry_path);
                    } else {
                        self.scheduler.complete(&retry_path, result.rerun_priority);
                    }
                    if let Some(delay) = result.local_retry_after {
                        let priority = result.local_retry_priority.unwrap_or(result.job.priority);
                        self.deferred_retries.insert(
                            retry_path.clone(),
                            DeferredRetry {
                                due_at: Instant::now() + delay,
                                provider: retry_provider,
                                priority,
                                observation: result.job.observation.clone(),
                            },
                        );
                    }
                    // Checking an unchanged source head advances reconciliation
                    // without creating a new upload receipt.
                    if reconciled_to_head || result.events_shipped > 0 || result.bytes_shipped > 0 {
                        self.shipping_progress.record_progress(Instant::now());
                        self.consecutive_fatal_db_errors = 0;
                    }
                    if result.had_fatal_db_error {
                        self.task_context.db_pool.clear_idle();
                        // Probe both the daemon's long-lived connection and a fresh
                        // pooled connection to our own shipper DB (never a third-party
                        // provider DB like OpenCode/Cursor): in a WAL/SHM unlink split-brain
                        // `self.conn` can keep reading its deleted sidecars while newly opened
                        // connections fail with SQLITE_CORRUPT / SQLITE_IOERR.
                        let probe_shipper_db =
                            |conn: &rusqlite::Connection| -> rusqlite::Result<()> {
                                conn.query_row(
                                    "SELECT count(*) FROM pending_source_envelope",
                                    [],
                                    |row| row.get::<_, i64>(0),
                                )?;
                                conn.query_row(
                                    "SELECT count(*) FROM session_phase_state",
                                    [],
                                    |row| row.get::<_, i64>(0),
                                )?;
                                Ok(())
                            };
                        let local_db_probe = probe_shipper_db(&self.conn)
                            .map_err(anyhow::Error::from)
                            .and_then(|()| {
                                let mut fresh = self.task_context.db_pool.get()?;
                                let res = probe_shipper_db(&fresh).map_err(anyhow::Error::from);
                                if res.is_err() {
                                    fresh.discard();
                                }
                                res
                            });
                        if let Err(probe_anyhow) = local_db_probe {
                            if crate::state::db::is_fatal_sqlite_storage_error(&probe_anyhow) {
                                self.consecutive_fatal_db_errors += 1;
                                tracing::error!(
                                    consecutive_fatal_db_errors = self.consecutive_fatal_db_errors,
                                    threshold = FATAL_DB_ERROR_EXIT_THRESHOLD,
                                    error = %probe_anyhow,
                                    "Local shipper database failed runtime storage probe"
                                );
                                if self.consecutive_fatal_db_errors >= FATAL_DB_ERROR_EXIT_THRESHOLD
                                {
                                    anyhow::bail!(
                                        "local state database became unreadable at runtime ({probe_anyhow}); exiting for supervisor restart"
                                    );
                                }
                            }
                        }
                    }
                    if result.had_connect_error {
                        if self.offline.record_connect_error() {
                            self.shipping_progress.reset_after_sleep(Instant::now());
                            tracing::warn!(
                                threshold = OFFLINE_CONNECT_FAILURE_THRESHOLD,
                                "Connection error threshold reached while processing {} — entering offline mode",
                                result.job.path.display()
                            );
                        } else {
                            tracing::warn!(
                                consecutive_connect_errors =
                                    self.offline.consecutive_connect_failures,
                                threshold = OFFLINE_CONNECT_FAILURE_THRESHOLD,
                                "Connection error while processing {}; keeping local shipping active",
                                result.job.path.display()
                            );
                        }
                    } else if result.events_shipped > 0 || result.bytes_shipped > 0 {
                        self.last_ship_at = Some(chrono::Utc::now().to_rfc3339());
                        crate::state::source_inventory::invalidate_recent_epoch_progress();
                        self.settled_scan_cache.invalidate_path(&retry_path);
                        if let Some(duration) = self.offline.mark_online() {
                            self.last_runtime_truth_signature = None;
                            self.settled_scan_cache.invalidate_all();
                            tracing::info!(
                                "Back online after {:.0}s — resuming shipping",
                                duration.as_secs_f64()
                            );
                        }
                    }
                    if reconciled_to_head
                        && !self.scheduler.has_path(&retry_path)
                        && !self.deferred_retries.contains_key(&retry_path)
                    {
                        self.settled_scan_cache.record_settled(
                            retry_path.clone(),
                            retry_provider,
                            result.settled_stamp,
                            result.settled_claim_generation,
                        );
                        if let Some(open) = self.open_history_reconciliation.as_mut() {
                            open.remaining_paths.remove(&retry_path);
                        }
                    } else {
                        self.settled_scan_cache.invalidate_path(&retry_path);
                    }
                    maybe_seal_history_reconciliation(
                        &mut self.conn,
                        &mut self.open_history_reconciliation,
                        &self.scheduler,
                        &self.deferred_retries,
                        self.discovery_tasks.is_empty(),
                    );
                }
                Some(Err(e)) => {
                    return Err(anyhow::anyhow!("path task failed: {}", e));
                }
                None => {}
                Some(Ok(None)) => {}
            }
        }
        Ok(())
    }

    pub(super) async fn on_watcher_event(
        &mut self,
        config: &ConnectConfig,
        first_event: WatcherEvent,
        phase_projection_timer: std::pin::Pin<&mut tokio::time::Sleep>,
    ) {
        let outcome = handle_live_transcript_file_events(
            &mut self.watcher,
            first_event,
            &self.providers,
            &self.managed_state_dirs,
            &self.agent_control_dirs,
            &self.conn,
            &mut self.transcript_wake_rx,
            &mut self.scheduler,
            &mut self.latest_transcript_wake_observed,
            &mut self.deferred_retries,
            &mut self.in_flight,
            &self.task_context,
            &mut self.shipping_progress,
            self.offline.is_offline,
            archive_repair_is_paused(config.archive_repair_mode),
            &mut self.hot_sources,
        )
        .await;
        for path in &outcome.transcript_paths {
            self.settled_scan_cache.invalidate_path(path);
        }
        if outcome.scope_changed {
            self.on_scope_tick();
        }
        if outcome.outbox_or_wal_changed {
            self.on_outbox_tick(config, phase_projection_timer, true);
        }
        let managed_state_changes = outcome.managed_state_changes;
        if !managed_state_changes.is_empty() {
            if let Some(helm_live) = &self.antigravity_helm_live {
                helm_live.notify_if_state_paths_changed(&managed_state_changes);
            }
            self.settled_scan_cache
                .invalidate_for_managed_changes(&managed_state_changes);
            let requires_discovery = managed_state_changes_require_full_reconciliation(
                &self.last_managed_observations,
                &managed_state_changes,
            );
            if requires_discovery {
                // A watcher burst can contain many transient paths while
                // a provider is writing one session. Queue one bounded
                // full walk; the observation tick starts it after the
                // burst instead of starting one walk per event batch.
                self.projection_generation = self.projection_generation.saturating_add(1);
                self.pending_full_reconciliation = true;
                tracing::debug!(
                    event_count = managed_state_changes.len(),
                    "Queued managed state discovery for coalesced observation"
                );
            } else {
                tracing::debug!(
                    event_count = managed_state_changes.len(),
                    "Managed state or ownership claims changed; bounded periodic observation owns refresh"
                );
            }
        }
    }

    pub(super) fn on_failed_ship_retry_tick(&mut self, config: &ConnectConfig) {
        let mut queued_retries = 0usize;
        match queue_storage_v2_pending_retry_paths(
            &mut self.scheduler,
            &self.conn,
            config.archive_repair_mode,
            &mut self.deferred_retries,
        ) {
            Ok(queued) => queued_retries = queued_retries.saturating_add(queued),
            Err(error) => tracing::warn!(
                error = %error,
                "Immutable storage-v2 retry error"
            ),
        }
        // Copied Cursor bytes are only needed until the host receipts
        // them; nothing deleted them before, so they grew to 8.5GB of
        // a 9.7GB local database. Run one bounded batch in the existing
        // single-flight maintenance worker, after retry queueing above
        // makes owed envelopes visible to the safety predicate. Never
        // put this writer on the event-loop connection: even a bounded
        // batch must not pause live transcript scheduling.
        // An empty drain is the common case once the backlog is gone, and its
        // eligibility scan is not cheap: on cinder (51k epochs, 303k drained
        // rows, 2026-10-13) it took ~6% of a core at the 30 s retry cadence
        // and found nothing. After an empty pass, wait CURSOR_DRAIN_IDLE_BACKOFF;
        // the only cost is reclaiming receipted bytes a few minutes later.
        let drain_due = self
            .cursor_drain_idle_until
            .lock()
            .map(|until| until.is_none_or(|until| Instant::now() >= until))
            .unwrap_or(true);
        if drain_due && self.storage_maintenance_tasks.is_empty() {
            let db_path = self.projection_db_path.clone();
            let idle_until = std::sync::Arc::clone(&self.cursor_drain_idle_until);
            self.storage_maintenance_tasks.spawn_blocking(move || {
                let result = crate::state::db::open_connection(&db_path).and_then(|conn| {
                    crate::state::cursor_store_records::drain_receipted_cursor_records(&conn)
                });
                let backoff = match result {
                    Ok(0) => Some(Instant::now() + CURSOR_DRAIN_IDLE_BACKOFF),
                    Ok(drained) => {
                        tracing::info!(
                            drained,
                            "drained bounded batch of receipted Cursor records"
                        );
                        None
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "Cursor record drain error");
                        None
                    }
                };
                if let Ok(mut until) = idle_until.lock() {
                    *until = backoff;
                }
            });
        }
        if queued_retries > 0 {
            tracing::debug!(
                queued_retries,
                "Queued durable retry paths on periodic refill"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shipping::client::{StorageV2Backpressure, StorageV2HttpError};

    #[test]
    fn classify_storage_v2_ship_error_distinguishes_5xx_429_413_and_backpressure() {
        let internal_503 = anyhow::Error::new(StorageV2HttpError {
            status: 503,
            status_text: "503 Service Unavailable".to_string(),
            body: r#"{"detail":{"code":"internal","message":"catalog operation failed"}}"#
                .to_string(),
        });
        assert_eq!(
            classify_storage_v2_ship_error(&internal_503),
            (
                ShipAttemptOutcome::ServerError,
                Some(503),
                "storage_v2_server_error"
            )
        );

        let rate_limited = anyhow::Error::new(StorageV2Backpressure {
            lane: "live".to_string(),
            retry_after: Duration::from_secs(5),
            restart_code: None,
            import_budget_reached: false,
            reason: "rate_limited".to_string(),
        });
        assert_eq!(
            classify_storage_v2_ship_error(&rate_limited),
            (ShipAttemptOutcome::RateLimited, Some(429), "rate_limited")
        );

        let lane_busy = anyhow::Error::new(StorageV2Backpressure {
            lane: "live".to_string(),
            retry_after: Duration::from_secs(5),
            restart_code: None,
            import_budget_reached: false,
            reason: "storage_lane_busy".to_string(),
        });
        assert_eq!(
            classify_storage_v2_ship_error(&lane_busy),
            (
                ShipAttemptOutcome::RetryableClientError,
                Some(503),
                "storage_lane_busy"
            )
        );

        let too_large = anyhow::Error::new(StorageV2HttpError {
            status: 413,
            status_text: "413 Payload Too Large".to_string(),
            body: "too large".to_string(),
        });
        assert_eq!(
            classify_storage_v2_ship_error(&too_large),
            (
                ShipAttemptOutcome::PayloadTooLarge,
                Some(413),
                "payload_too_large"
            )
        );
    }
}
