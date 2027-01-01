//! The control WebSocket: connect, reconnect with backoff, heartbeat and
//! readiness frames, and the per-connection receive loop.

use super::*;

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) async fn recover_all_console_turns(
    config: &ShipperConfig,
    include_unrecorded_spawns: bool,
) {
    match crate::codex_exec::recover_codex_exec_turns(&config.machine_name, config.db_path.clone())
        .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Codex Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Failed to reconcile Codex Console turn claims"),
    }
    match crate::cursor_print::recover_cursor_print_turns(
        &config.machine_name,
        config.db_path.clone(),
    )
    .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Cursor Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Failed to reconcile Cursor Console turn claims"),
    }
    match crate::opencode_run::recover_opencode_run_turns(
        &config.machine_name,
        config.db_path.clone(),
    )
    .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered OpenCode Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "Failed to reconcile OpenCode Console turn claims")
        }
    }
    match crate::claude_print::recover_claude_print_turns(
        &config.machine_name,
        config.db_path.clone(),
    )
    .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Claude Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Failed to reconcile Claude Console turn claims"),
    }
    match crate::pi_print::recover_pi_print_turns(&config.machine_name, config.db_path.clone())
        .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Pi Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Failed to reconcile Pi Console turn claims"),
    }
    match crate::omp_print::recover_omp_print_turns(&config.machine_name, config.db_path.clone())
        .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered OMP Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Failed to reconcile OMP Console turn claims"),
    }
    let agy_result = if include_unrecorded_spawns {
        crate::antigravity_acp::recover_antigravity_acp_turns(
            &config.machine_name,
            config.db_path.clone(),
        )
        .await
    } else {
        crate::antigravity_acp::recover_antigravity_acp_turns_with_mode(
            &config.machine_name,
            config.db_path.clone(),
            false,
        )
        .await
    };
    match agy_result {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Antigravity Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "Failed to reconcile Antigravity Console turn claims")
        }
    }
    match crate::cursor_acp::recover_cursor_acp_turns(&config.machine_name, config.db_path.clone())
        .await
    {
        Ok(count) if count > 0 => {
            tracing::info!(count, "Recovered Cursor ACP Console turn monitors")
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "Failed to reconcile Cursor ACP Console turn claims")
        }
    }
}

pub fn spawn_control_channel(
    config: ShipperConfig,
    status: ControlChannelStatus,
    host_link: crate::host_link::HostLink,
) -> Option<JoinHandle<()>> {
    if config.api_token.as_deref().unwrap_or("").trim().is_empty() {
        status.set_disabled();
        tracing::debug!("Machine control channel disabled because no device token is configured");
        return None;
    }
    status.set_disconnected(None, None, None, None);

    Some(tokio::spawn(async move {
        recover_all_console_turns(&config, true).await;
        // Periodically retry recovery so claims skipped during a transient
        // process-inventory or lock outage are reconciled without waiting for
        // another daemon restart. Every adapter skips turns this daemon
        // already owns, and periodic passes skip startup-only unrecorded
        // spawn heuristics. Tied to this task via AbortOnDrop so shutdown
        // stops it cleanly.
        let retry_config = config.clone();
        let _retry_guard = AbortOnDrop(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // initial pass already ran above
            loop {
                interval.tick().await;
                recover_all_console_turns(&retry_config, false).await;
            }
        }));
        crate::provider_models_refresh::spawn_background_refresh_loop();
        run_reconnect_loop(config, status, host_link).await;
    }))
}

pub(super) async fn run_reconnect_loop(
    config: ShipperConfig,
    status: ControlChannelStatus,
    host_link: crate::host_link::HostLink,
) {
    let mut backoff = Duration::from_secs(1);
    let mut last_error: Option<String> = None;
    let mut outage_started: Option<Instant> = None;
    let Some(receipt_db_path) = config
        .db_path
        .clone()
        .or_else(|| crate::config::get_agent_db_path().ok())
    else {
        tracing::error!("Managed control cannot start without a durable command receipt path");
        return;
    };
    let receipt_store = Some(Arc::new(DurableCommandReceiptStore::for_db_path(
        &receipt_db_path,
    )));
    let mut completed_commands = CompletedCommandCache::new(
        COMPLETED_COMMAND_CACHE_CAPACITY,
        Duration::from_secs(COMPLETED_COMMAND_CACHE_TTL_SECS),
    )
    .with_durable_receipts(receipt_store);
    let mut host_link_changed = host_link.subscribe();
    let mut device_taken = false;
    loop {
        let _ = host_link_changed.borrow_and_update().clone();
        let serving_generation_before = host_link.serving_generation();
        let runtime_epoch_before = host_link.snapshot().runtime_epoch;
        let connected_before = status.snapshot().last_connected_at;
        let result = run_once(
            &config,
            &mut completed_commands,
            &status,
            &host_link,
            device_taken,
        )
        .await;
        if let Some(taken) = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<DeviceTaken>())
        {
            // Newest wins: the other agent keeps the device, and this one asks
            // now and then whether it is free instead of taking it back.
            if !device_taken {
                tracing::error!(
                    machine = %config.machine_name,
                    reason = %taken.0,
                    "Another Machine Agent connected to the Runtime Host as this machine; this \
                     one stops taking commands and checks every {} s whether the machine is free",
                    DEVICE_TAKEN_RECHECK.as_secs()
                );
            }
            device_taken = true;
            status.set_disconnected(
                None,
                Some("device_taken"),
                Some(&taken.to_string()),
                Some(DEVICE_TAKEN_RECHECK.as_secs()),
            );
            tokio::time::sleep(DEVICE_TAKEN_RECHECK).await;
            continue;
        }
        // Only a channel the host accepted means the machine is free again; a
        // failed connect says nothing about the other agent.
        if device_taken && status.snapshot().last_connected_at != connected_before {
            tracing::info!("Machine control channel is this agent's again");
            device_taken = false;
        }
        let connected_during_attempt = status.snapshot().last_connected_at != connected_before;
        let runtime_epoch_changed = host_link.snapshot().runtime_epoch != runtime_epoch_before;
        if runtime_epoch_changed {
            backoff = Duration::from_secs(1);
            outage_started = None;
        }
        let serving_evidence = host_link.serving_generation() > serving_generation_before;
        let reconnect_delay = if serving_evidence {
            outage_started = None;
            Duration::ZERO
        } else if host_link.is_updating() {
            Duration::from_millis(
                CONTROL_UPDATE_RETRY_MILLIS.saturating_sub(100) + rand::rng().random_range(0..=200),
            )
        } else if connected_during_attempt {
            outage_started = Some(Instant::now());
            backoff = Duration::from_secs(1);
            backoff
        } else {
            outage_started.get_or_insert_with(Instant::now);
            backoff
        };

        match result {
            Ok(()) => {
                tracing::info!("Machine control channel disconnected");
                status.set_disconnected(None, None, None, Some(reconnect_delay.as_secs()));
                last_error = None;
            }
            Err(err) => {
                let error_chain = format_error_chain(&err);
                status.set_disconnected(
                    None,
                    Some("connect_failed"),
                    Some(error_chain.as_str()),
                    Some(reconnect_delay.as_secs()),
                );
                if host_link.is_updating() || last_error.as_deref() == Some(error_chain.as_str()) {
                    tracing::debug!(error = %error_chain, "Machine control channel connection failed");
                } else {
                    tracing::warn!(error = %error_chain, "Machine control channel connection failed");
                    last_error = Some(error_chain);
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(reconnect_delay) => {}
            _ = async {
                loop {
                    if host_link.serving_generation() > serving_generation_before {
                        break;
                    }
                    if host_link_changed.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                backoff = Duration::from_secs(1);
                outage_started = None;
                continue;
            }
        }
        let outage_elapsed = outage_started
            .map(|started| started.elapsed())
            .unwrap_or(Duration::ZERO);
        backoff = if serving_evidence {
            Duration::from_secs(1)
        } else {
            next_reconnect_backoff(reconnect_delay, outage_elapsed)
        };
    }
}

pub(super) fn next_reconnect_backoff(current: Duration, outage_elapsed: Duration) -> Duration {
    let max_backoff = if outage_elapsed < Duration::from_secs(CONTROL_RECONNECT_SHORT_WINDOW_SECS) {
        Duration::from_secs(CONTROL_RECONNECT_SHORT_MAX_BACKOFF_SECS)
    } else {
        Duration::from_secs(CONTROL_RECONNECT_SUSTAINED_MAX_BACKOFF_SECS)
    };
    (current * 2).min(max_backoff)
}

pub(super) fn format_error_chain(err: &anyhow::Error) -> String {
    err.chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Close code the Runtime Host sends when another connection holds this
/// device: a newer one replaced this channel, or this channel asked to yield
/// and the device was taken.
pub(super) const CLOSE_DEVICE_TAKEN: u16 = 4409;

/// How often an agent that another one replaced asks whether the device is free.
pub(super) const DEVICE_TAKEN_RECHECK: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(60)
};

/// Another Machine Agent holds this device's control channel on the Runtime
/// Host. Retrying at once would take it back, and the two would trade the
/// channel (and the user's commands) back and forth.
#[derive(Debug)]
pub(super) struct DeviceTaken(pub String);

impl std::fmt::Display for DeviceTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "another Machine Agent holds this device's control channel: {}",
            self.0
        )
    }
}

impl std::error::Error for DeviceTaken {}

pub(super) async fn run_once(
    config: &ShipperConfig,
    completed_commands: &mut CompletedCommandCache,
    status: &ControlChannelStatus,
    host_link: &crate::host_link::HostLink,
    yield_to_connected: bool,
) -> Result<()> {
    let ws_url = control_ws_url(
        &config.api_url,
        crate::plaintext_http::opt_in_enabled(&crate::config::get_machine_dir()?, &config.api_url),
    )?;
    status.set_disconnected(Some(&ws_url), None, None, None);
    // The device token rides the handshake. Plain ws:// to a Tailscale
    // address is safe only while Tailscale is up, so that is checked before
    // every connect; a refusal is logged and retried on the reconnect backoff.
    crate::shipping::client::check_tailscale_route(&config.api_url).await?;
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .context("building control websocket request")?;
    if let Some(token) = config.api_token.as_deref() {
        request.headers_mut().insert(
            "X-Agents-Token",
            HeaderValue::from_str(token).context("invalid X-Agents-Token header")?,
        );
    }

    // One id per connect attempt; the server logs it beside the handshake.
    let handshake_request_id = crate::request_id::mint();
    tracing::info!(request_id = %handshake_request_id, url = %ws_url, "connecting machine control websocket");
    request.headers_mut().insert(
        crate::request_id::REQUEST_ID_HEADER,
        HeaderValue::from_str(&handshake_request_id).context("invalid request id header")?,
    );

    // Probed before the socket opens: the host gives a new connection seconds to
    // say hello, and the probes read caches and run provider CLIs.
    let capabilities = capabilities_snapshot().await;
    let (mut stream, _) = tokio::time::timeout(
        Duration::from_secs(if host_link.is_updating() {
            CONTROL_UPDATE_CONNECT_TIMEOUT_SECS
        } else {
            CONTROL_CONNECT_TIMEOUT_SECS
        }),
        connect_async(request),
    )
    .await
    .map_err(|_| anyhow!("timed out connecting machine control websocket {ws_url}"))?
    .with_context(|| format!("connecting machine control websocket {ws_url}"))?;
    // What the host has been told. The model list is most of the bytes (82 KB of
    // 84 on one workstation, 2026-12-31), and on a congested uplink a hello that size
    // outlasted the host's wait for it, so the machine could not connect at
    // all. It follows as a readiness update once the host has answered.
    let mut last_capabilities = capabilities.clone();
    last_capabilities["provider_models"] = json!({});
    let hello = json!({
        "type": "hello",
        "schema_version": 1,
        "device_id": config.machine_name,
        "machine_name": config.machine_name,
        "engine_build": build_identity::COMMIT_SHORT,
        // supports[] says what this engine can drive. Readiness says whether
        // the machine can actually do it right now, and why not when it
        // cannot -- the reason the browser previously never received.
        "supports": last_capabilities["supports"].clone(),
        "provider_readiness": last_capabilities["provider_readiness"].clone(),
        // Set after another agent took this device: connect only if it is free.
        "yield": yield_to_connected,
    });
    send_control_message(
        &mut stream,
        Message::Text(hello.to_string().into()),
        "machine control hello",
        status,
    )
    .await?;
    status.set_connected(&ws_url);
    tracing::info!("Machine control channel connected to {ws_url}");

    let heartbeat_interval = Duration::from_secs(HEARTBEAT_INTERVAL_SECS);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut next_heartbeat_due = Instant::now() + heartbeat_interval;
    enum FileEvent {
        Reply(String, Message, bool),
        Done(String),
    }
    let prepare_permits = preview::prepare_permits().clone();
    let stream_permits = preview::stream_permits().clone();
    let (file_tx, mut file_rx) = mpsc::channel::<FileEvent>(24);
    let (command_result_tx, mut command_result_rx) = mpsc::unbounded_channel::<(String, Value)>();
    let (live_preview_tx, mut live_preview_rx) =
        mpsc::channel::<String>(super::live_previews::LIVE_PREVIEW_QUEUE_CAPACITY);
    let _live_preview_guard = super::live_previews::register_sender(live_preview_tx);
    let (report_tx, mut report_rx) = mpsc::channel::<super::reports::Report>(1);
    let mut report_link: Option<super::reports::LinkGuard> = None;
    let mut reports_sent: u64 = 0;
    let mut unanswered_report: Option<tokio::sync::oneshot::Sender<Value>> = None;
    let mut last_heard = Instant::now();
    let mut in_flight_commands: HashSet<String> = HashSet::new();
    // Hello is a snapshot; without a refresh, signing in to a provider or
    // installing its CLI after connect stayed invisible until a reconnect.
    let mut readiness_refresh = tokio::time::interval(Duration::from_secs(READINESS_REFRESH_SECS));
    readiness_refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    readiness_refresh.tick().await;
    let (capabilities_tx, mut capabilities_rx) = mpsc::unbounded_channel::<Value>();
    let mut capabilities_probe_in_flight = false;
    let mut after_hello = Some(capabilities);
    let mut host_link_changed = host_link.subscribe();
    let mut last_serving_generation = host_link.serving_generation();
    // Serving evidence means "reconnect" only when it names a Runtime Host
    // other than the one this socket reached. The host announces its epoch
    // right after hello; until then, evidence from elsewhere (the shipper's
    // HTTP replies) waits for that announcement instead of dropping a channel
    // that was just made, which put every fresh connect through a second one
    // and failed sends landing in the gap (engine-compat, 2026-12-07).
    let mut connection_epoch: Option<String> = None;
    let mut unconfirmed_serving_epoch: Option<Option<String>> = None;

    loop {
        tokio::select! {
            biased;
            message = stream.next() => {
                let Some(message) = message else {
                    break;
                };
                let message = message.context("reading machine control websocket message")?;
                last_heard = Instant::now();
                let text = match message {
                    Message::Text(text) => text,
                    Message::Close(frame) => {
                        if let Some(taken) = frame
                            .as_ref()
                            .filter(|frame| u16::from(frame.code) == CLOSE_DEVICE_TAKEN)
                        {
                            return Err(DeviceTaken(taken.reason.to_string()).into());
                        }
                        if frame.as_ref().is_some_and(|frame| frame.code == CloseCode::Restart)
                            && !host_link.has_valid_claim()
                        {
                            host_link.observe_default_restart_claim();
                        }
                        tracing::info!(?frame, "Machine control channel received close frame");
                        break;
                    }
                    Message::Ping(payload) => {
                        send_control_message(
                            &mut stream,
                            Message::Pong(payload),
                            "machine control pong",
                            status,
                        )
                        .await?;
                        continue;
                    }
                    _ => {
                        continue;
                    }
                };
                let frame: Value = serde_json::from_str(&text).context("parsing machine control frame")?;
                match frame.get("type").and_then(Value::as_str) {
                    Some(kind @ ("host.lifecycle" | "hello_ack")) => {
                        let serving = if kind == "host.lifecycle" {
                            host_link.observe_lifecycle_value(&frame);
                            frame.get("state").and_then(Value::as_str) == Some("serving")
                        } else {
                            frame.get("admission").and_then(Value::as_str) == Some("open")
                        };
                        let epoch = frame
                            .get("runtime_epoch")
                            .and_then(Value::as_str)
                            .filter(|epoch| !epoch.is_empty());
                        if let (true, Some(epoch)) = (serving, epoch) {
                            let seen = unconfirmed_serving_epoch.take().flatten();
                            if seen.as_deref().is_some_and(|seen| seen != epoch) {
                                tracing::info!(
                                    socket_epoch = epoch,
                                    serving_epoch = ?seen,
                                    "Machine control channel reached a Runtime Host that is no longer serving; reconnecting"
                                );
                                break;
                            }
                            connection_epoch = Some(epoch.to_string());
                            last_serving_generation = host_link.serving_generation();
                        }
                        if kind == "hello_ack" {
                            if let Some(capabilities) = after_hello.take() {
                                let _ = capabilities_tx.send(capabilities);
                            }
                            report_link = Some(super::reports::linked_through(report_tx.clone()));
                        }
                        continue;
                    }
                    Some("machine_report_ack") => {
                        // An answer to a report this engine stopped waiting for
                        // is not the answer to the one after it.
                        if frame["report_id"].as_u64() == Some(reports_sent) {
                            if let Some(answer) = unanswered_report.take() {
                                let _ = answer.send(frame);
                            }
                        }
                        continue;
                    }
                    Some("command") => {}
                    _ => {
                        tracing::debug!(
                            "Ignoring machine control frame type={:?}",
                            frame.get("type")
                        );
                        continue;
                    }
                }
                let command_id = frame
                    .get("command_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if command_id.is_empty() {
                    let result = command_error("", "invalid_command", "command_id is required");
                    send_control_message(
                        &mut stream,
                        Message::Text(result.to_string().into()),
                        "machine control command result",
                        status,
                    )
                    .await?;
                    continue;
                }
                if frame["command_type"] == "session.file_stream" {
                    if in_flight_commands.contains(&command_id) {
                        tracing::debug!(command_id, "Ignoring duplicate in-flight session.file_stream");
                        continue;
                    }
                    let Ok(prepare_permit) = prepare_permits.clone().try_acquire_owned() else {
                        let error = command_error(&command_id, "busy", "Transfer busy");
                        send_control_message(&mut stream, Message::Text(error.to_string().into()), "busy", status).await?;
                        continue;
                    };
                    in_flight_commands.insert(command_id.clone());
                    let tx = file_tx.clone();
                    let stream_permits = stream_permits.clone();
                    let db = crate::state::db::resolve_db_path(config.db_path.as_deref());
                    let api_url = config.api_url.clone();
                    let api_token = config.api_token.clone();
                    tokio::spawn(async move {
                        let cid = command_id.clone();
                        let prepared = tokio::time::timeout(
                            Duration::from_secs(12),
                            tokio::task::spawn_blocking(move || {
                                let _prepare_permit = prepare_permit;
                                let Ok(db_path) = db else {
                                    return (
                                        Message::Text(command_error(&cid, "unavailable", "File unavailable").to_string().into()),
                                        None,
                                    );
                                };
                                preview::prepare_file_stream(&frame, &db_path, &api_url, api_token.as_deref())
                            }),
                        )
                        .await;
                        match prepared {
                            Ok(Ok((reply, Some(upload)))) => {
                                let Ok(stream_permit) = stream_permits.try_acquire_owned() else {
                                    let err = command_error(&command_id, "busy", "Transfer busy");
                                    let _ = tx
                                        .send(FileEvent::Reply(
                                            command_id,
                                            Message::Text(err.to_string().into()),
                                            false,
                                        ))
                                        .await;
                                    return;
                                };
                                if tx
                                    .send(FileEvent::Reply(command_id.clone(), reply, true))
                                    .await
                                    .is_ok()
                                {
                                    upload.run(stream_permit).await;
                                }
                                let _ = tx.send(FileEvent::Done(command_id)).await;
                            }
                            Ok(Ok((reply, None))) => {
                                let _ = tx.send(FileEvent::Reply(command_id, reply, false)).await;
                            }
                            Ok(Err(_)) | Err(_) => {
                                let err = command_error(&command_id, "unavailable", "File unavailable");
                                let _ = tx
                                    .send(FileEvent::Reply(
                                        command_id,
                                        Message::Text(err.to_string().into()),
                                        false,
                                    ))
                                    .await;
                            }
                        }
                    });
                    continue;
                }
                if !command_requires_restart_fence(&frame) {
                    if let Some(result) = completed_commands.get(&command_id) {
                        send_control_message(
                            &mut stream,
                            Message::Text(result.to_string().into()),
                            "machine control command result",
                            status,
                        )
                        .await?;
                        continue;
                    }
                }
                if in_flight_commands.contains(&command_id) {
                    tracing::debug!(command_id, "Ignoring duplicate in-flight machine control command");
                    continue;
                }

                in_flight_commands.insert(command_id.clone());
                let tx = command_result_tx.clone();
                let config = config.clone();
                let durable_receipts = completed_commands.durable_receipts.clone();
                tokio::spawn(async move {
                    let mut task_cache = CompletedCommandCache::new(0, Duration::ZERO)
                        .with_durable_receipts(durable_receipts);
                    let result = handle_command_frame(frame.clone(), &mut task_cache, &config).await;
                    // A Claude send whose turn had not opened yet names its
                    // row in a second result, once Claude Code writes it.
                    let late = super::follow_ups::late_transcript_event(&frame, &result);
                    let _ = tx.send((command_id, result));
                    if let Some(late) = late {
                        late.await;
                    }
                });
            }
            Some((command_id, result)) = command_result_rx.recv() => {
                in_flight_commands.remove(&command_id);
                completed_commands.insert(command_id, result.clone());
                send_control_message(
                    &mut stream,
                    Message::Text(result.to_string().into()),
                    "machine control command result",
                    status,
                )
                .await?;
            }
            _ = super::follow_ups::ready() => {
                let mut frames = super::follow_ups::take().into_iter();
                while let Some(frame) = frames.next() {
                    if let Some(command_id) = frame.get("command_id").and_then(Value::as_str) {
                        // A replay of the command gets the result with its row.
                        completed_commands.insert(command_id.to_string(), frame.clone());
                    }
                    let sent = send_control_message(
                        &mut stream,
                        Message::Text(frame.to_string().into()),
                        "machine control follow-up result",
                        status,
                    )
                    .await;
                    if let Err(error) = sent {
                        // Sent after the reconnect instead.
                        super::follow_ups::requeue(std::iter::once(frame).chain(frames).collect());
                        return Err(error);
                    }
                }
            }
            _ = heartbeat.tick() => {
                // The host answers every heartbeat, so silence means this
                // connection is gone even if the socket has not noticed, as
                // after a network change.
                if last_heard.elapsed() > Duration::from_secs(CONTROL_SILENCE_TIMEOUT_SECS) {
                    return Err(anyhow!(
                        "the Runtime Host sent nothing for {CONTROL_SILENCE_TIMEOUT_SECS} s"
                    ));
                }
                if unconfirmed_serving_epoch.is_some() {
                    // The host never named its epoch on this socket, so the
                    // serving evidence cannot be matched to it: reconnect.
                    break;
                }
                let now = Instant::now();
                let lateness = now.saturating_duration_since(next_heartbeat_due);
                status.record_heartbeat_lateness(lateness);
                if lateness.as_millis() > CONTROL_HEARTBEAT_LATE_WARN_MS {
                    tracing::warn!(
                        lateness_ms = duration_millis_u64(lateness),
                        heartbeat_interval_secs = HEARTBEAT_INTERVAL_SECS,
                        "Machine control heartbeat delayed; executor stall suspected"
                    );
                }
                next_heartbeat_due = now + heartbeat_interval;
                send_control_message(
                    &mut stream,
                    Message::Text(heartbeat_frame().to_string().into()),
                    "machine control heartbeat",
                    status,
                )
                .await?;
            }
            Some(event) = file_rx.recv() => {
                match event {
                    FileEvent::Reply(command_id, msg, keep_in_flight) => {
                        if !keep_in_flight {
                            in_flight_commands.remove(&command_id);
                        }
                        send_control_message(&mut stream, msg, "session file preview", status).await?;
                    }
                    FileEvent::Done(command_id) => {
                        in_flight_commands.remove(&command_id);
                    }
                }
            }
            changed = host_link_changed.changed() => {
                if changed.is_err() {
                    break;
                }
                let serving_generation = host_link.serving_generation();
                if serving_generation > last_serving_generation {
                    let serving_epoch = host_link.snapshot().runtime_epoch;
                    match connection_epoch.as_deref() {
                        Some(epoch) if serving_epoch.as_deref() == Some(epoch) => {}
                        Some(_) => break,
                        None => unconfirmed_serving_epoch = Some(serving_epoch),
                    }
                    last_serving_generation = serving_generation;
                }
            }
            _ = async {
                tokio::select! {
                    _ = readiness_refresh.tick() => {}
                    _ = crate::sign_in::readiness_refresh_now().notified() => {}
                }
            }, if !capabilities_probe_in_flight => {
                capabilities_probe_in_flight = true;
                let tx = capabilities_tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(capabilities_snapshot().await);
                });
            }
            Some(capabilities) = capabilities_rx.recv() => {
                capabilities_probe_in_flight = false;
                if let Some(frame) = readiness_update_frame(&last_capabilities, &capabilities) {
                    send_control_message(
                        &mut stream,
                        Message::Text(frame.to_string().into()),
                        "machine control readiness update",
                        status,
                    )
                    .await?;
                    last_capabilities = capabilities;
                }
            }
            Some(report) = report_rx.recv(), if report_link.is_some() => {
                reports_sent += 1;
                let frame = report.frame(reports_sent);
                unanswered_report = Some(report.answer);
                send_control_message(
                    &mut stream,
                    Message::Binary(frame.into()),
                    "machine report",
                    status,
                )
                .await?;
            }
            Some(preview_frame) = live_preview_rx.recv() => {
                // Lowest priority on the control WS: ephemeral previews never
                // starve inbound commands, command results, or heartbeats.
                send_control_message(
                    &mut stream,
                    Message::Text(preview_frame.into()),
                    "machine control live preview",
                    status,
                )
                .await?;
            }
        }
    }

    Ok(())
}

pub(super) async fn send_control_message<S>(
    stream: &mut S,
    message: Message,
    context: &'static str,
    status: &ControlChannelStatus,
) -> Result<()>
where
    S: Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(CONTROL_WRITE_TIMEOUT_SECS),
        stream.send(message),
    )
    .await
    .map_err(|_| anyhow!("timed out sending {context}"))?
    .with_context(|| format!("sending {context}"))?;
    let elapsed = started.elapsed();
    status.record_write_elapsed(elapsed);
    if elapsed > Duration::from_secs(1) {
        tracing::warn!(
            context,
            elapsed_ms = duration_millis_u64(elapsed),
            "Machine control websocket send was slow"
        );
    }
    Ok(())
}

pub(super) fn heartbeat_frame() -> Value {
    json!({"type": "heartbeat"})
}

pub(super) async fn capabilities_snapshot() -> Value {
    // File reads only, but some caches are megabytes of JSON: off the reactor.
    let provider_models = tokio::task::spawn_blocking(|| {
        crate::provider_models::snapshot(&crate::provider_models::Roots::from_env())
    })
    .await
    .unwrap_or_else(|_| json!({}));
    json!({
        "supports": control_supports(),
        "provider_readiness": provider_readiness_snapshot().await,
        "provider_models": provider_models,
    })
}

/// The frame to send when supports or readiness changed since the last one
/// the Runtime Host saw; `None` when nothing changed.
pub(super) fn readiness_update_frame(previous: &Value, current: &Value) -> Option<Value> {
    if previous == current {
        return None;
    }
    Some(json!({
        "type": "readiness_update",
        "supports": current["supports"].clone(),
        "provider_readiness": current["provider_readiness"].clone(),
        "provider_models": current["provider_models"].clone(),
    }))
}
