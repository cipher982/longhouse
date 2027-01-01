//! Daemon loop handlers for periodic upkeep: pruning, update checks, the disk
//! guard, flight samples and OpenCode title refresh.

use super::*;

impl DaemonState {
    pub(super) fn on_opencode_title_refresh_done(
        &mut self,
        opencode_title_refresh_result: Option<Result<Result<()>, tokio::task::JoinError>>,
    ) {
        match opencode_title_refresh_result {
            Some(Ok(Ok(()))) | None => {}
            Some(Ok(Err(err))) => tracing::warn!(error = %err, "OpenCode title refresh failed"),
            Some(Err(err)) => tracing::warn!(error = %err, "OpenCode title refresh task failed"),
        }
    }

    pub(super) fn on_flight_sample_tick(&mut self, config: &ConnectConfig) {
        if let Some(recorder) = self.flight_recorder.as_ref() {
            record_flight_sample(
                recorder,
                &self.outbox_dir,
                &self.runtime_events_outbox_dir,
                &self.latest_runtime_event_outbox,
                &self.control_channel_status,
                &self.ship_stats,
                &config.shipper_config.machine_name,
                self.in_flight.len(),
                self.scheduler.has_pending_work(),
                self.deferred_retries.len(),
                self.offline.is_offline(),
            );
        }
    }

    pub(super) async fn on_disk_guard_tick(&mut self, config: &ConnectConfig) {
        if let Some(guard) = self.disk_guard.as_mut() {
            let outcome = guard.tick(&disk_guard_sessions(&self.last_managed_observations));
            if let Some((title, body)) = outcome.notify.as_ref() {
                crate::disk_guard::notify_desktop(title, body);
            }
            for steer in outcome.steers {
                let shipper_config = config.shipper_config.clone();
                tokio::spawn(async move {
                    if let Err(error) = crate::control_channel::steer_local_session(
                        &shipper_config,
                        &steer.provider,
                        &steer.session_id,
                        &steer.text,
                    )
                    .await
                    {
                        tracing::info!(
                            session_id = %steer.session_id,
                            provider = %steer.provider,
                            %error,
                            "Disk guard could not steer session"
                        );
                    }
                });
            }
        }
    }

    pub(super) async fn on_update_check_tick(&mut self) {
        // Spawned, not awaited. A download runs for as long as the
        // transfer takes, and awaiting it here would stop shipping,
        // heartbeat, and control work for that whole window.
        //
        // Runtime Host reachability is deliberately not consulted:
        // `offline` describes the Longhouse transport, which says
        // nothing about whether GitHub is reachable, and gating on it
        // would hide a stale machine whose own Runtime Host is down.
        //
        // The timer ticks every `UPDATE_RETRY_INTERVAL`; a check runs at
        // startup and after that only when the last one says it is owed, so a
        // failed check retries in minutes and a completed one waits hours.
        let startup = !std::mem::replace(&mut self.update_checked_since_start, true);
        let client = self.update_http_client.clone();
        tokio::task::spawn(async move {
            if startup
                || crate::update::check_due(
                    crate::update::read_status().as_ref(),
                    chrono::Utc::now(),
                )
            {
                crate::update::run_check_tick(&client).await;
            }
        });
    }

    pub(super) fn on_prune_tick(&mut self) {
        if self.daily_maintenance_tasks.is_empty() {
            let db_path = self.projection_db_path.clone();
            let runtime_inbox = self.runtime_events_outbox_dir.clone();
            let status_dir = self
                .runtime_events_outbox_dir
                .parent()
                .map(crate::status_slot::status_slot_dir);
            self.daily_maintenance_tasks.spawn_blocking(move || {
                crate::state::recover::run_daily_storage_maintenance(&db_path);
                compact_finished_console_logs();
                prune_execution_journal(&runtime_inbox);
                if let Some(status_dir) = status_dir {
                    let removed = crate::status_slot::prune_stale_lock_files(
                        &status_dir,
                        Duration::from_secs(3600),
                    );
                    if removed > 0 {
                        tracing::info!(
                            removed,
                            "Daily prune: removed stale status-slot lock files"
                        );
                    }
                }
            });
        }
    }
}

/// Give freed memory back to the system, on a thread of its own.
///
/// glibc keeps a heap per thread and returns almost nothing freed inside one.
/// Transcript jobs run on dozens of pool threads, so the agent of a 48-core
/// machine held 2.5 GB (2027-01-01). A reproduction held 604 MB with 11 MB in
/// use; this took it to 281 MB at 5 ms a call and no measurable CPU. Capping the
/// number of heaps saved less and cost half again the CPU during a backlog.
pub(super) fn return_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim has no preconditions and takes glibc's own locks.
    tokio::task::spawn_blocking(|| unsafe { libc::malloc_trim(0) });
}

fn prune_execution_journal(inbox: &Path) {
    match crate::execution_journal::prune_settled(inbox, chrono::Utc::now()) {
        Ok(0) => {}
        Ok(removed) => tracing::info!(removed, "Daily prune: removed delivered journal events"),
        Err(error) => tracing::warn!(%error, "Daily prune: execution journal error"),
    }
}

/// Compress finished Console runs' stdout logs (`console_log_retention`).
fn compact_finished_console_logs() {
    let (Ok(agent_dir), Ok(claims)) = (
        crate::config::get_agent_dir(),
        crate::turn_claims::default_registry(),
    ) else {
        return;
    };
    let report = crate::console_log_retention::compact_finished_console_logs(
        &agent_dir,
        &claims,
        std::time::SystemTime::now(),
    );
    if report.compacted_files > 0 || report.failed_files > 0 {
        tracing::info!(
            compacted_files = report.compacted_files,
            failed_files = report.failed_files,
            bytes_before = report.bytes_before,
            bytes_after = report.bytes_after,
            "Daily maintenance: compressed finished Console run logs"
        );
    }
}
