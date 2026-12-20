//! Daemon loop handlers that talk to the Runtime Host: heartbeats, machine
//! presence and connection recovery.

use super::*;

impl DaemonState {
    pub(super) fn on_heartbeat_post_done(
        &mut self,
        heartbeat_post_result: Option<Result<HeartbeatPostResult, tokio::task::JoinError>>,
    ) {
        match heartbeat_post_result {
            Some(Ok(result)) => {
                self.heartbeat_transport.record_send_metrics(
                    result.reason,
                    result.metrics.raw_bytes,
                    result.metrics.wire_bytes,
                    result.metrics.latency_ms,
                );
                let local_join_delay_ms = result
                    .join_elapsed_ms
                    .saturating_sub(result.task_elapsed_ms);
                if result.task_elapsed_ms > 1_000 || local_join_delay_ms > 1_000 {
                    if self.host_link.is_updating() {
                        tracing::debug!(
                            reason = result.reason,
                            task_elapsed_ms = result.task_elapsed_ms,
                            join_elapsed_ms = result.join_elapsed_ms,
                            local_join_delay_ms,
                            "Heartbeat POST was delayed during Runtime Host update"
                        );
                    } else {
                        tracing::warn!(
                            reason = result.reason,
                            task_elapsed_ms = result.task_elapsed_ms,
                            join_elapsed_ms = result.join_elapsed_ms,
                            local_join_delay_ms,
                            "Heartbeat POST was slow"
                        );
                    }
                }
                self.acknowledged_machine_evidence
                    .record_send_result(&result.result, &result.sent_evidence_identities);
                if let Some(evidence) = self
                    .last_status_projection
                    .as_ref()
                    .and_then(|projection| projection.payload.machine_evidence.as_ref())
                {
                    self.acknowledged_machine_evidence
                        .prune_to_current(&evidence.candidate_identities);
                } else {
                    self.acknowledged_machine_evidence.prune_to_current(&[]);
                }
                match result.result {
                    Ok(ack) => {
                        let evidence_was_refused = self.heartbeat_transport.evidence_refused();
                        let evidence_changed = self.heartbeat_transport.record_evidence_ack(
                            ack.evidence_ack.as_deref(),
                            ack.evidence_refused.as_deref(),
                        );
                        let evidence_refused = self.heartbeat_transport.evidence_refused();
                        let recovered = self
                            .heartbeat_transport
                            .record_success(chrono::Utc::now().to_rfc3339());
                        tracing::debug!(
                            reason = result.reason,
                            task_elapsed_ms = result.task_elapsed_ms,
                            join_elapsed_ms = result.join_elapsed_ms,
                            evidence_state = %self.heartbeat_transport.evidence_state,
                            "Runtime truth snapshot sent after local process/control change"
                        );
                        if evidence_changed && evidence_refused {
                            tracing::warn!(
                                reason = result.reason,
                                evidence_state = %self.heartbeat_transport.evidence_state,
                                "Heartbeat machine evidence was refused"
                            );
                        } else if evidence_was_refused
                            && self.heartbeat_transport.evidence_state == "applied"
                        {
                            tracing::info!("Heartbeat machine evidence recovered");
                        }
                        if recovered {
                            tracing::info!("Heartbeat POST recovered");
                        }
                        self.last_runtime_truth_signature = Some(result.signature.clone());
                        if self
                            .pending_truth_heartbeat
                            .as_ref()
                            .is_some_and(|pending| pending.signature == result.signature)
                        {
                            self.pending_truth_heartbeat = None;
                        }
                    }
                    Err(err) => {
                        let error = heartbeat::bounded_heartbeat_error(&err);
                        let transitioned = self
                            .heartbeat_transport
                            .record_failure(chrono::Utc::now().to_rfc3339(), &error);
                        if self
                            .pending_truth_heartbeat
                            .as_ref()
                            .is_some_and(|pending| pending.signature == result.signature)
                        {
                            self.pending_truth_heartbeat = None;
                        }
                        // The failed send did not deliver this truth: forget it, so the
                        // next projection retries it (after the 1 s window) instead of
                        // waiting for the 60 s periodic heartbeat.
                        if self.last_runtime_truth_signature.as_deref()
                            == Some(result.signature.as_str())
                        {
                            self.last_runtime_truth_signature = None;
                        }
                        if self.host_link.explains_failure(&error) {
                            tracing::debug!(
                                reason = result.reason,
                                error = %error,
                                retry_after_secs = result.metrics.retry_after
                                    .map(|delay| delay.as_secs_f64()),
                                "Heartbeat POST deferred during Runtime Host update"
                            );
                        } else if transitioned {
                            tracing::warn!(
                                reason = result.reason,
                                error = %error,
                                "Heartbeat POST failed"
                            );
                        } else {
                            tracing::debug!(
                                reason = result.reason,
                                error = %error,
                                "Heartbeat POST remains degraded"
                            );
                        }
                    }
                }
                publish_heartbeat_transport_status(
                    &self.heartbeat_transport,
                    &mut self.last_status_projection,
                    serde_json::to_value(self.control_channel_status.snapshot()).ok(),
                    &self.managed_reconciliation,
                    &mut self.shipping_progress,
                    self.offline.is_offline(),
                    &self.host_link,
                    &mut self.status_file,
                );
            }
            Some(Err(err)) => {
                let error = heartbeat::bounded_heartbeat_error(&err.to_string());
                let transitioned = self
                    .heartbeat_transport
                    .record_failure(chrono::Utc::now().to_rfc3339(), &error);
                if self.host_link.explains_failure(&error) {
                    tracing::debug!(error = %error, "Heartbeat POST task deferred during Runtime Host update");
                } else if transitioned {
                    tracing::warn!(error = %error, "Heartbeat POST task failed");
                } else {
                    tracing::debug!(error = %error, "Heartbeat POST task remains degraded");
                }
                publish_heartbeat_transport_status(
                    &self.heartbeat_transport,
                    &mut self.last_status_projection,
                    serde_json::to_value(self.control_channel_status.snapshot()).ok(),
                    &self.managed_reconciliation,
                    &mut self.shipping_progress,
                    self.offline.is_offline(),
                    &self.host_link,
                    &mut self.status_file,
                );
            }
            None => {}
        }
    }

    pub(super) fn on_host_link_poll_done(
        &mut self,
        host_link_poll_result: Option<Result<Result<()>, tokio::task::JoinError>>,
    ) {
        match host_link_poll_result {
            Some(Ok(Ok(()))) | None => {}
            Some(Ok(Err(error))) => {
                tracing::debug!(%error, "Runtime Host admission poll failed");
            }
            Some(Err(error)) => {
                tracing::debug!(%error, "Runtime Host admission poll task failed");
            }
        }
    }

    pub(super) fn update_connectivity(&mut self, failed_at: Option<Instant>) {
        let was_offline = self.offline.is_offline();
        let recovered = self
            .offline
            .update(&self.host_link_changed.borrow(), failed_at);
        if !was_offline && self.offline.is_offline() {
            self.shipping_progress.reset_after_sleep(Instant::now());
            tracing::warn!(
                threshold = OFFLINE_CONNECT_FAILURE_THRESHOLD,
                "Connection error threshold reached, entering offline mode"
            );
        }
        if let Some(duration) = recovered {
            self.shipping_progress.reset_after_sleep(Instant::now());
            self.last_runtime_truth_signature = None;
            self.settled_scan_cache.invalidate_all();
            tracing::info!(
                "Back online after {:.0}s, resuming shipping",
                duration.as_secs_f64()
            );
        }
        let serving_generation = self.host_link.serving_generation();
        let generation_changed = serving_generation > self.last_serving_generation;
        if generation_changed {
            self.last_serving_generation = serving_generation;
            let now = Instant::now();
            for retry in self.deferred_retries.values_mut() {
                retry.due_at = now;
            }
            self.runtime_outbox_consecutive_failures = 0;
            self.runtime_outbox_retry_after = None;
            self.adaptive_limiter.reset_backpressure_cooldown();
            self.outbox_timer.reset_immediately();
        }
        if generation_changed || recovered.is_some() {
            self.failed_ship_retry_timer.reset_immediately();
            self.heartbeat_timer.reset_immediately();
            self.pending_truth_heartbeat = None;
        }
    }

    pub(super) fn on_truth_heartbeat_due(&mut self) {
        if let Some(pending) = self.pending_truth_heartbeat.take() {
            if !self.offline.is_offline()
                && runtime_truth_changed(
                    self.last_runtime_truth_signature.as_deref(),
                    &pending.signature,
                )
            {
                let now = Instant::now();
                self.heartbeat_transport
                    .record_attempt(chrono::Utc::now().to_rfc3339());
                publish_heartbeat_transport_status(
                    &self.heartbeat_transport,
                    &mut self.last_status_projection,
                    serde_json::to_value(self.control_channel_status.snapshot()).ok(),
                    &self.managed_reconciliation,
                    &mut self.shipping_progress,
                    self.offline.is_offline(),
                    &self.host_link,
                    &mut self.status_file,
                );
                spawn_heartbeat_post(
                    &mut self.heartbeat_post_tasks,
                    self.client.clone(),
                    pending.payload,
                    pending.signature.clone(),
                    "runtime_truth_change",
                    &mut self.acknowledged_machine_evidence,
                );
                self.last_truth_heartbeat_at = Some(now);
                self.last_runtime_truth_signature = Some(pending.signature);
            }
        }
    }

    pub(super) fn on_heartbeat_tick(&mut self) {
        let Some(projection) = self.last_status_projection.as_mut() else {
            tracing::debug!(
                "Skipping periodic heartbeat until the startup managed observation scan completes"
            );
            return;
        };
        let offline = self.offline.is_offline();
        let send = !offline && self.heartbeat_post_tasks.is_empty();
        if send {
            self.heartbeat_transport
                .record_attempt(chrono::Utc::now().to_rfc3339());
        }
        projection.set_heartbeat_transport(self.heartbeat_transport.clone());
        projection.set_host_link(self.host_link.snapshot());
        heartbeat::write_status_file(
            projection,
            serde_json::to_value(self.control_channel_status.snapshot()).ok(),
            &self.managed_reconciliation,
            &mut self.shipping_progress,
            offline,
            &mut self.status_file,
        );
        if send {
            let payload = projection.payload.clone();
            let signature = runtime_truth_signature(&payload);
            self.last_runtime_truth_signature = Some(signature.clone());
            self.pending_truth_heartbeat = None;
            spawn_heartbeat_post(
                &mut self.heartbeat_post_tasks,
                self.client.clone(),
                payload,
                signature,
                "periodic_heartbeat",
                &mut self.acknowledged_machine_evidence,
            );
        } else if !offline {
            tracing::debug!(
                "Skipping periodic heartbeat while a heartbeat POST is still in flight"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn offline_recovery_requires_open_admission() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = crate::config::ShipperConfig {
            api_url: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        };
        let client = ShipperClient::with_compression(
            &config,
            crate::pipeline::compressor::CompressionAlgo::Gzip,
        )
        .unwrap();
        let link = client.host_link();
        link.observe_serving_evidence(Some("same"));
        let mut changed = link.subscribe();
        let mut state = OfflineState::default();
        let mut tasks = JoinSet::new();
        for _ in 0..OFFLINE_CONNECT_FAILURE_THRESHOLD {
            state.update(&changed.borrow(), Some(Instant::now()));
        }
        assert!(state.is_offline());

        for admission in ["invalid", "draining", "open"] {
            state.poll_if_needed(&client, &link.snapshot(), &mut tasks);
            let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /api/health "));
            // The next tick can run while the server is still holding the first response.
            state.poll_if_needed(&client, &link.snapshot(), &mut tasks);
            assert_eq!(tasks.len(), 1);
            let body = if admission == "invalid" {
                "invalid JSON".to_string()
            } else {
                serde_json::json!({"runtime": {"epoch": "same", "admission": admission}})
                    .to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            let poll = tasks.join_next().await.unwrap().unwrap();
            assert_eq!(poll.is_err(), admission == "invalid");
            let recovered = state.update(&changed.borrow_and_update(), None);
            assert_eq!(recovered.is_some(), admission == "open");
            assert_eq!(state.is_offline(), admission != "open");
        }
        state.poll_if_needed(&client, &link.snapshot(), &mut tasks);
        assert!(tasks.is_empty());
    }

    #[test]
    fn offline_recovery_counts_only_consecutive_failures() {
        let link = crate::host_link::HostLink::new();
        let mut state = OfflineState::default();
        let failed_at = Instant::now();
        for _ in 0..OFFLINE_CONNECT_FAILURE_THRESHOLD {
            state.update(&link.snapshot(), Some(failed_at));
        }
        assert!(state.is_offline());

        link.record_heartbeat_ack(Some(120));
        // A new failure beats the queued recovery notification to the daemon.
        let recovered = state.update(&link.snapshot(), Some(Instant::now()));
        assert!(recovered.is_some());
        assert!(!state.is_offline());
        assert_eq!(state.consecutive_connect_failures, 1);
        // Neither that delayed notification nor old errors can change the new streak.
        assert!(state.update(&link.snapshot(), None).is_none());
        for _ in 0..OFFLINE_CONNECT_FAILURE_THRESHOLD {
            state.update(&link.snapshot(), Some(failed_at));
        }
        link.note_runtime_epoch(Some("new"));
        state.update(&link.snapshot(), None);
        assert_eq!(state.consecutive_connect_failures, 1);
        link.observe_serving_evidence(Some("new"));
        state.update(&link.snapshot(), None);
        assert_eq!(state.consecutive_connect_failures, 0);
    }
}
