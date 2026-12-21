//! Ship command — one-shot session shipping and single-file shipping.
//!
//! One transcript lane, storage-v2. A Runtime Host that cannot accept it gets a
//! refusal that names the problem and the fix; there is no second protocol to
//! fall back to, and shipping nothing quietly would lose Source-tier history.

use std::time::{Duration, Instant};

use crate::config::ShipperConfig;
use crate::cursor_store::{is_cursor_harness_provider, is_cursor_store_database_path};
use crate::discovery;
use crate::opencode_db;
use crate::pipeline::compressor::CompressionAlgo;
use crate::shipping::client::ShipperClient;
use crate::state::db::open_db;
use crate::storage_v2_wire::require_storage_v2_cutover;

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

pub fn detect_provider_for_file(
    path: &std::path::Path,
    provider_override: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(p) = provider_override {
        return Ok(p.to_lowercase());
    }

    let providers = discovery::get_providers();
    if let Some(p) = discovery::provider_for_path(path, &providers) {
        return Ok(p.to_string());
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());

    match ext.as_deref() {
        Some("jsonl") => Ok("claude".to_string()),
        Some("json") => Ok("antigravity".to_string()),
        _ => anyhow::bail!(
            "Unable to determine provider for {} (use --provider)",
            path.display()
        ),
    }
}

/// Most 429/503 answers a one-shot ship waits out for one envelope.
const ONE_SHOT_BACKPRESSURE_ATTEMPTS: u32 = 8;
/// Longest single pause, the same cap the daemon's lane windows use.
const ONE_SHOT_BACKPRESSURE_MAX_PAUSE: Duration = Duration::from_secs(30);

/// How long to wait before resending after `error`, or None when the error is
/// not backpressure or the attempt budget is spent. Honors the host's
/// `Retry-After` (carried by `StorageV2Backpressure`); a bare 503/429 with no
/// typed body backs off 1 s, 2 s, 3 s and so on.
fn backpressure_pause(error: &anyhow::Error, attempt: u32) -> Option<Duration> {
    if attempt > ONE_SHOT_BACKPRESSURE_ATTEMPTS {
        return None;
    }
    let typed = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::shipping::client::StorageV2Backpressure>());
    let pause = match typed {
        Some(backpressure) => backpressure.retry_after,
        None => {
            let text = format!("{error:#}");
            if text.contains("returned 503") || text.contains("returned 429") {
                Duration::from_secs(u64::from(attempt))
            } else {
                return None;
            }
        }
    };
    Some(pause.min(ONE_SHOT_BACKPRESSURE_MAX_PAUSE))
}

async fn ship_path_storage_v2(
    conn: &mut rusqlite::Connection,
    client: &ShipperClient,
    capabilities: &crate::storage_v2_wire::StorageV2Capabilities,
    path: &std::path::Path,
    provider: &str,
    session_id_override: Option<&str>,
    require_reply_evidence: bool,
    request_timeout: Duration,
) -> anyhow::Result<(usize, bool)> {
    let mut events_shipped = 0usize;
    let mut backpressure_attempts = 0u32;
    loop {
        let (prepared, is_history) =
            if provider == "opencode" && opencode_db::is_opencode_database_path(path) {
                match crate::storage_v2_shipper::prepare_next_opencode_envelope_outcome(
                    conn,
                    capabilities,
                    path,
                )? {
                    crate::storage_v2_shipper::OpenCodePreparationOutcome::Envelope {
                        prepared,
                        is_history,
                    } => (prepared, is_history),
                    crate::storage_v2_shipper::OpenCodePreparationOutcome::Current
                    | crate::storage_v2_shipper::OpenCodePreparationOutcome::RetryAfter(_)
                    | crate::storage_v2_shipper::OpenCodePreparationOutcome::Held(_) => {
                        return Ok((events_shipped, false));
                    }
                }
            } else if is_cursor_harness_provider(provider) && is_cursor_store_database_path(path) {
                let is_history = crate::import_history::is_wal_db_history("repair", path);
                if is_history && crate::import_history::hold_remaining().is_some() {
                    return Ok((events_shipped, false));
                }
                let prepared = {
                    let _shrink = crate::media_redaction::ImageShrinkScope::enter(is_history);
                    crate::storage_v2_shipper::prepare_next_cursor_envelope_outcome(
                        conn,
                        capabilities,
                        path,
                    )?
                };
                match prepared {
                    crate::storage_v2_shipper::CursorPreparationOutcome::Envelope(prepared) => {
                        (prepared, is_history)
                    }
                    crate::storage_v2_shipper::CursorPreparationOutcome::Continue => continue,
                    crate::storage_v2_shipper::CursorPreparationOutcome::Current
                    | crate::storage_v2_shipper::CursorPreparationOutcome::WaitingOnClaim => {
                        return Ok((events_shipped, false));
                    }
                }
            } else if provider == "cursor_acp" {
                let is_history = crate::import_history::is_history("repair", path);
                if is_history && crate::import_history::hold_remaining().is_some() {
                    return Ok((events_shipped, false));
                }
                let prepared = {
                    let _shrink = crate::media_redaction::ImageShrinkScope::enter(is_history);
                    crate::storage_v2_shipper::prepare_next_cursor_acp_envelope(
                        conn,
                        capabilities,
                        path,
                    )?
                };
                let Some(prepared) = prepared else {
                    return Ok((events_shipped, false));
                };
                (prepared, is_history)
            } else {
                let is_history = crate::import_history::is_history("repair", path);
                if is_history && crate::import_history::hold_remaining().is_some() {
                    return Ok((events_shipped, false));
                }
                let prepared = {
                    let _shrink = crate::media_redaction::ImageShrinkScope::enter(is_history);
                    crate::storage_v2_shipper::prepare_next_envelope(
                        conn,
                        capabilities,
                        path,
                        provider,
                        session_id_override,
                    )?
                };
                let Some(prepared) = prepared else {
                    return Ok((events_shipped, false));
                };
                (prepared, is_history)
            };
        if require_reply_evidence && !prepared.has_reply_evidence {
            let discarded = crate::state::pending_source_envelope::discard_unattempted(
                conn,
                prepared.source_epoch,
                &prepared.envelope.expected_envelope_id,
            )?;
            if discarded {
                return Ok((events_shipped, true));
            }
            // Another sender already attempted this durable intent. It is now
            // the retry authority and cannot be discarded by a product gate.
        }
        let history_client;
        let effective_client = if is_history {
            history_client = client.for_history_import();
            &history_client
        } else {
            client
        };
        let outcome = match crate::storage_v2_shipper::ship_prepared_envelope(
            conn,
            effective_client,
            capabilities,
            prepared,
            "repair",
            request_timeout,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                let hit_import_budget = is_history
                    && (crate::import_history::hold_remaining().is_some()
                        || error.chain().any(|cause| {
                            cause
                                .downcast_ref::<crate::shipping::client::StorageV2Backpressure>()
                                .is_some_and(|bp| bp.import_budget_reached)
                        }));
                if hit_import_budget {
                    tracing::info!(
                        path = %path.display(),
                        provider,
                        "Runtime Host import budget reached; pausing older history in one-shot ship"
                    );
                    return Ok((events_shipped, false));
                }
                // The daemon keeps a refused envelope and retries it after the
                // host's Retry-After. A one-shot ship does the same, bounded:
                // the envelope is durable, so the next loop turn re-prepares
                // and resends the exact bytes.
                backpressure_attempts += 1;
                match backpressure_pause(&error, backpressure_attempts) {
                    Some(pause) => {
                        tracing::warn!(
                            attempt = backpressure_attempts,
                            pause_ms = pause.as_millis() as u64,
                            error = %error,
                            "Runtime Host asked the shipper to back off; retrying the same envelope"
                        );
                        tokio::time::sleep(pause).await;
                        continue;
                    }
                    None => return Err(error),
                }
            }
        };
        backpressure_attempts = 0;
        events_shipped += outcome.events_shipped;
        if !outcome.has_more {
            return Ok((events_shipped, false));
        }
    }
}

// ---------------------------------------------------------------------------
// cmd_ship — scan all providers and ship new events
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn cmd_ship(
    url: Option<&str>,
    token: Option<&str>,
    db_path: Option<&std::path::Path>,
    workers: usize,
    json_output: bool,
    algo: CompressionAlgo,
    max_batch_bytes: Option<u64>,
    machine_name: Option<&str>,
) -> anyhow::Result<()> {
    let start = Instant::now();

    let config = ShipperConfig::from_env()?.with_overrides(
        url,
        token,
        db_path,
        if workers > 0 { Some(workers) } else { None },
        machine_name,
        max_batch_bytes,
    );
    config.enforce_transport()?;
    crate::pipeline::compressor::set_machine_name(&config.machine_name);

    if !json_output {
        eprintln!("Shipping to: {}", config.api_url);
    }

    let mut conn = open_db(config.db_path.as_deref())?;
    // Settle the import scope before reading any history: discovery applies it,
    // and a machine that never chose gets its first-run answer (from now on)
    // here, not after its whole archive was shipped.
    let import_scope = crate::config::resolve_import_scope(&conn)?;
    if !json_output {
        eprintln!(
            "Import scope: {} (change it with `longhouse machine scope`)",
            import_scope.describe()
        );
    }
    let client = ShipperClient::with_compression(&config, algo)?;
    let negotiated = client
        .negotiate_storage_v2_at_startup(&config.machine_name)
        .await?;
    let capabilities = require_storage_v2_cutover(negotiated, &config.api_url)?;

    let providers = discovery::get_providers();
    let all_files = discovery::discover_all_files(&providers);
    let mut files_shipped = 0usize;
    let mut events_shipped = 0usize;
    for (path, provider) in &all_files {
        let (events, _) = ship_path_storage_v2(
            &mut conn,
            &client,
            &capabilities,
            path,
            provider,
            None,
            false,
            Duration::from_secs(config.timeout_seconds),
        )
        .await?;
        if events > 0 {
            files_shipped += 1;
            events_shipped += events;
        }
    }

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": "ok",
                "protocol": "storage-v2",
                "files_scanned": all_files.len(),
                "files_shipped": files_shipped,
                "events_shipped": events_shipped,
                "total_seconds": start.elapsed().as_secs_f64(),
            }))?
        );
    } else {
        println!(
            "Shipped {} events from {} files",
            events_shipped, files_shipped
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// cmd_ship_file — ship a single explicit file
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub async fn cmd_ship_file(
    path: &std::path::Path,
    provider_override: Option<&str>,
    url: Option<&str>,
    token: Option<&str>,
    db_path: Option<&std::path::Path>,
    json_output: bool,
    algo: CompressionAlgo,
    max_batch_bytes: Option<u64>,
    session_id_override: Option<&str>,
    require_reply_evidence: bool,
    replay: bool,
    machine_name: Option<&str>,
) -> anyhow::Result<()> {
    if !path.exists() {
        anyhow::bail!("File not found: {}", path.display());
    }

    let provider = detect_provider_for_file(path, provider_override)?;

    let config = ShipperConfig::from_env()?.with_overrides(
        url,
        token,
        db_path,
        None,
        machine_name,
        max_batch_bytes,
    );
    config.enforce_transport()?;
    crate::pipeline::compressor::set_machine_name(&config.machine_name);

    if !json_output {
        eprintln!("Shipping file: {}", path.display());
        eprintln!("Provider: {}", provider);
    }

    let mut conn = open_db(config.db_path.as_deref())?;
    let client = ShipperClient::with_compression(&config, algo)?;
    let negotiated = client
        .negotiate_storage_v2_at_startup(&config.machine_name)
        .await?;
    // Settle the lane before touching durable state: rewinding for a replay the
    // host cannot accept would leave the local cursor behind for nothing.
    let capabilities = require_storage_v2_cutover(negotiated, &config.api_url)?;

    if replay {
        match crate::storage_v2_shipper::replay_file_source(&mut conn, path, &provider)? {
            Some(epoch) => tracing::info!(
                path = %path.display(),
                source_epoch = %epoch,
                "Opened a replacement epoch for replay; the host retires the old epoch's events"
            ),
            None => tracing::info!(
                path = %path.display(),
                "Source was never shipped; nothing to rewind"
            ),
        }
    }

    let (events_shipped, reply_evidence_pending) = ship_path_storage_v2(
        &mut conn,
        &client,
        &capabilities,
        path,
        &provider,
        session_id_override,
        require_reply_evidence,
        Duration::from_secs(config.timeout_seconds),
    )
    .await?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": "ok",
                "protocol": "storage-v2",
                "file": path.display().to_string(),
                "provider": provider,
                "events_shipped": events_shipped,
                "reply_evidence_pending": reply_evidence_pending,
            }))?
        );
    } else if reply_evidence_pending {
        println!("No new events with reply evidence");
    } else {
        println!("Shipped {} events", events_shipped);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::file_state::FileState;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;

    fn make_claude_file(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    const ONE_TURN: &str = concat!(
        r#"{"type":"user","uuid":"probe-1","timestamp":"2026-02-15T10:00:00Z","message":{"content":"hello"}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"probe-2","timestamp":"2026-02-15T10:00:01Z","message":{"content":[{"type":"text","text":"hi"}]}}"#,
        "\n",
    );

    fn spawn_http_response_server(
        status_line: &str,
        body: &str,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 8192];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                status_line,
                body.len(),
                body,
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{}", addr), handle)
    }

    fn assert_nothing_was_recorded(db_path: &std::path::Path, source: &std::path::Path) {
        let conn = open_db(Some(db_path)).unwrap();
        let file_str = source.to_string_lossy().to_string();
        let file_state = FileState::new(&conn);
        assert_eq!(file_state.get_offset(&file_str).unwrap(), 0);
    }

    /// A Runtime Host with no storage-v2 route answers 404 on the capability
    /// probe. There is no legacy lane left, so `ship --file` has to refuse by
    /// name rather than appear to succeed while shipping nothing.
    #[test]
    fn ship_file_refuses_a_runtime_host_without_storage_v2() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = make_claude_file(&dir, "aaaa1111-2222-3333-4444-555566667777.jsonl", ONE_TURN);
        let db_path = dir.path().join("engine.db");
        let (url, handle) = spawn_http_response_server("404 Not Found", "{}");

        let error = rt
            .block_on(cmd_ship_file(
                &file,
                Some("claude"),
                Some(&url),
                Some("test-token"),
                Some(&db_path),
                true,
                CompressionAlgo::Gzip,
                None,
                None,
                false,
                false,
                None,
            ))
            .expect_err("a host without storage-v2 must refuse, not ship nothing quietly");
        handle.join().unwrap();

        let message = format!("{error:#}");
        assert!(
            message.contains("too old for this Machine Agent"),
            "{message}"
        );
        assert!(
            message.contains("does not serve GET /api/agents/storage/v2/capabilities"),
            "{message}"
        );
        assert!(message.contains("upgrade the Runtime Host"), "{message}");
        assert!(
            message.contains(crate::storage_v2_wire::STORAGE_V2_MINIMUM_RUNTIME_HOST),
            "{message}"
        );
        assert!(message.contains("untouched on disk"), "{message}");
        assert_nothing_was_recorded(&db_path, &file);
    }

    /// A host that serves storage-v2 with `cutover: false` is the subtler half
    /// of the same problem: the route answers 200, so only the flag says the
    /// engine cannot ship here.
    #[test]
    fn ship_file_refuses_a_runtime_host_that_has_not_cut_over() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = make_claude_file(&dir, "cccc1111-2222-3333-4444-555566667777.jsonl", ONE_TURN);
        let db_path = dir.path().join("engine.db");
        let body = serde_json::to_string(&serde_json::json!({
            "protocol_version": 2,
            "cutover": false,
            "tenant_id": "tenant",
            "machine_id": "probe-machine",
            "ingest_path": "/api/agents/storage/v2/envelopes",
            "max_wire_body_bytes": 8 * 1024 * 1024,
            "max_raw_record_bytes": 4 * 1024 * 1024,
            "max_records": 1000,
            "media_claim_path": "/api/agents/storage/v2/media/claims",
            "media_upload_path_template": "/api/agents/storage/v2/media/{sha256}",
            "max_media_bytes": 32 * 1024 * 1024,
            "max_media_claims": 512,
            "range_kinds": ["byte_offset", "record_ordinal"],
            "lanes": ["live", "repair"],
            "lane_header": "X-Longhouse-Storage-Lane",
        }))
        .unwrap();
        let (url, handle) = spawn_http_response_server("200 OK", &body);

        let error = rt
            .block_on(cmd_ship_file(
                &file,
                Some("claude"),
                Some(&url),
                Some("test-token"),
                Some(&db_path),
                true,
                CompressionAlgo::Gzip,
                None,
                None,
                false,
                false,
                Some("probe-machine"),
            ))
            .expect_err("cutover=false must refuse, not silently ship nothing");
        handle.join().unwrap();

        let message = format!("{error:#}");
        assert!(message.contains("cutover=false"), "{message}");
        assert!(message.contains("upgrade the Runtime Host"), "{message}");
        assert_nothing_was_recorded(&db_path, &file);
    }

    /// Auth, upgrade-required and server failures are not "host too old", and
    /// none of them may open a second lane: every one is an error that leaves
    /// local state untouched.
    #[test]
    fn ship_file_capability_failures_never_fall_back_to_a_second_lane() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for status_line in [
            "401 Unauthorized",
            "426 Upgrade Required",
            "503 Service Unavailable",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file =
                make_claude_file(&dir, "bbbb1111-2222-3333-4444-555566667777.jsonl", ONE_TURN);
            let db_path = dir.path().join("engine.db");
            let (url, handle) = spawn_http_response_server(status_line, "{}");
            let result = rt.block_on(cmd_ship_file(
                &file,
                Some("claude"),
                Some(&url),
                Some("test-token"),
                Some(&db_path),
                true,
                CompressionAlgo::Gzip,
                None,
                None,
                false,
                false,
                None,
            ));
            handle.join().unwrap();
            assert!(result.is_err(), "{status_line} must not ship");
            assert_nothing_was_recorded(&db_path, &file);
        }
    }

    /// An unreachable Runtime Host used to be absorbed into the v1 spool and
    /// reported as success. With one lane there is nothing to absorb it into,
    /// so the transport error has to reach the caller as itself — and it must
    /// not be dressed up as the "host too old" refusal, which names a
    /// different fix.
    #[test]
    fn ship_file_surfaces_an_unreachable_host_as_a_transport_error() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = make_claude_file(&dir, "dddd1111-2222-3333-4444-555566667777.jsonl", ONE_TURN);
        let db_path = dir.path().join("engine.db");

        let error = rt
            .block_on(cmd_ship_file(
                &file,
                Some("claude"),
                Some("http://127.0.0.1:9"),
                Some("test-token"),
                Some(&db_path),
                true,
                CompressionAlgo::Gzip,
                None,
                None,
                false,
                false,
                None,
            ))
            .expect_err("an unreachable host must not report success");

        let message = format!("{error:#}");
        assert!(
            message.contains("storage-v2 capability request failed"),
            "{message}"
        );
        assert!(
            !message.contains("too old for this Machine Agent"),
            "{message}"
        );
        assert_nothing_was_recorded(&db_path, &file);
    }

    /// A Runtime Host that answers 503 `storage_worker_unavailable` with a
    /// Retry-After, then accepts the same envelope, must not fail a one-shot
    /// ship: the daemon retries it, so `ship --file` does too.
    #[test]
    fn one_shot_ship_retries_a_503_then_succeeds() {
        use crate::shipping::client::StorageV2Backpressure;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0_u8; 65536];
                let _ = stream.read(&mut buf);
                let receipt = format!(
                    r#"{{"v":2,"envelope_id":"{0}","object_hash":"{0}","commit_seq":"1","raw_state":"durable","render_state":"ready","media_state":"complete","missing_media_hashes":[]}}"#,
                    "a".repeat(64)
                );
                let (status, extra, body) = if index == 0 {
                    (
                        "503 Service Unavailable",
                        "Retry-After: 0\r\n",
                        r#"{"detail":{"code":"storage_worker_unavailable","message":"Storage-v2 render worker failed; retry the same envelope.","details":{}}}"#.to_string(),
                    )
                } else {
                    ("200 OK", "", receipt)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
                seen.push(status);
            }
            seen
        });
        let config = crate::config::ShipperConfig {
            api_url: format!("http://{address}"),
            ..Default::default()
        };
        let client = ShipperClient::with_compression(&config, CompressionAlgo::Gzip).unwrap();
        let envelope_id = "a".repeat(64);
        let receipt = rt.block_on(async {
            let mut attempt = 0u32;
            loop {
                let result = client
                    .ship_storage_v2_body(
                        crate::storage_v2_wire::STORAGE_V2_ENVELOPES_PATH,
                        "repair",
                        b"{}".to_vec(),
                        crate::storage_v2_wire::StorageV2BodyEncoding::Identity,
                        &envelope_id,
                        Some(Duration::from_secs(5)),
                    )
                    .await;
                match result {
                    Ok(receipt) => break receipt,
                    Err(error) => {
                        attempt += 1;
                        let pause = backpressure_pause(&error, attempt)
                            .unwrap_or_else(|| panic!("503 must be backpressure: {error:#}"));
                        assert!(error
                            .chain()
                            .any(|c| c.downcast_ref::<StorageV2Backpressure>().is_some()));
                        tokio::time::sleep(pause).await;
                    }
                }
            }
        });
        assert_eq!(receipt.commit_seq, "1");
        assert_eq!(
            server.join().unwrap(),
            vec!["503 Service Unavailable", "200 OK"]
        );
    }

    #[test]
    fn backpressure_pause_is_bounded_and_ignores_other_errors() {
        let bare = anyhow::anyhow!("storage-v2 envelope POST returned 503 Service Unavailable: x");
        assert_eq!(backpressure_pause(&bare, 3), Some(Duration::from_secs(3)));
        assert_eq!(
            backpressure_pause(&bare, ONE_SHOT_BACKPRESSURE_ATTEMPTS + 1),
            None
        );
        assert_eq!(
            backpressure_pause(&anyhow::anyhow!("storage-v2 envelope POST returned 422"), 1),
            None
        );
    }

    #[test]
    fn one_shot_ship_marks_history_shrinks_images_and_stops_cleanly_at_import_budget() {
        use base64::Engine as _;
        use image::ImageEncoder as _;

        let _hold_guard = crate::import_history::hold_test_guard();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();

        // Build a noisy 1400x400 PNG (~1.7 MB, well under the 4 MB raw-record
        // cap after base64) so ImageShrinkScope downscales and recompresses it.
        let (w, h) = (1400u32, 400u32);
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut pixels = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            pixels.push((state & 0xff) as u8);
            pixels.push(((state >> 8) & 0xff) as u8);
            pixels.push(((state >> 16) & 0xff) as u8);
        }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixels, w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        let original_png_len = png.len();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let old_with_image = make_claude_file(
            &dir,
            "11111111-2222-3333-4444-555555555501.jsonl",
            &format!(
                r#"{{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{b64}"}}}}]}}}}"#,
            ),
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&old_with_image)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        let old_second =
            make_claude_file(&dir, "11111111-2222-3333-4444-555555555502.jsonl", ONE_TURN);
        let recent_file =
            make_claude_file(&dir, "11111111-2222-3333-4444-555555555503.jsonl", ONE_TURN);
        let three_days_ago = std::time::SystemTime::now() - Duration::from_secs(3 * 86_400);
        for old_path in [&old_with_image, &old_second] {
            std::fs::File::options()
                .write(true)
                .open(old_path)
                .unwrap()
                .set_modified(three_days_ago)
                .unwrap();
        }

        // Mock server:
        // 1. POST /media/claims -> reports the shrunk media sha256 as needed
        // 2. PUT /media/{sha} -> returns 503 import_budget_reached
        // 3. POST /envelopes (for recent_file) -> returns 200 OK receipt
        // Note: old_second must be skipped with 0 network requests while held!
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut log: Vec<(String, String, usize)> = Vec::new();
            let mut accepted_envelopes = 0usize;
            while accepted_envelopes == 0 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let header_end = loop {
                    let read = stream.read(&mut buf).unwrap();
                    assert!(read > 0);
                    raw.extend_from_slice(&buf[..read]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                let first_line = headers.lines().next().unwrap_or("").to_string();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(k, _)| k.trim() == "content-length")
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while raw.len() - body_start < content_length {
                    let read = stream.read(&mut buf).unwrap();
                    assert!(read > 0);
                    raw.extend_from_slice(&buf[..read]);
                }
                let body = &raw[body_start..body_start + content_length];
                log.push((first_line.clone(), headers.clone(), body.len()));

                let response = if first_line.contains("/media/claims") {
                    let claim: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let needed: Vec<String> = claim["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["sha256"].as_str().unwrap().to_string())
                        .collect();
                    let resp_body = serde_json::json!({
                        "needed": needed,
                        "present": [],
                        "rejected": []
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                } else if first_line.starts_with("put ") {
                    let resp_body = r#"{"detail":{"code":"historical_admission_paused","details":{"reason":"import_budget_reached"}}}"#;
                    format!(
                        "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 900\r\nX-Longhouse-Storage-Admission-State: import_budget_reached\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                } else {
                    accepted_envelopes += 1;
                    let env: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let envelope_id = env["expected_envelope_id"].as_str().unwrap();
                    let resp_body = serde_json::json!({
                        "v": 2,
                        "envelope_id": envelope_id,
                        "object_hash": "a".repeat(64),
                        "commit_seq": "1",
                        "raw_state": "durable",
                        "render_state": "ready",
                        "media_state": "complete",
                        "missing_media_hashes": []
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    )
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
            log
        });

        let mut conn = open_db(Some(&dir.path().join("engine.db"))).unwrap();
        let config = ShipperConfig {
            api_url: format!("http://{addr}"),
            ..Default::default()
        };
        let client = ShipperClient::with_compression(&config, CompressionAlgo::Gzip).unwrap();
        let capabilities = crate::storage_v2_wire::StorageV2Capabilities {
            protocol_version: 2,
            cutover: true,
            tenant_id: "tenant".to_string(),
            machine_id: "machine".to_string(),
            ingest_path: "/api/agents/storage/v2/envelopes".to_string(),
            max_wire_body_bytes: 32 * 1024 * 1024,
            max_raw_record_bytes: 4 * 1024 * 1024,
            max_records: 1_000,
            media_claim_path: "/api/agents/storage/v2/media/claims".to_string(),
            media_upload_path_template: "/api/agents/storage/v2/media/{sha256}".to_string(),
            max_media_bytes: 32 * 1024 * 1024,
            max_media_claims: 512,
            range_kinds: vec!["byte_offset".to_string(), "record_ordinal".to_string()],
            lanes: vec!["live".to_string(), "repair".to_string()],
            lane_header: crate::storage_v2_wire::STORAGE_V2_LANE_HEADER.to_string(),
            envelope_content_encodings: vec![],
            envelope_record_encodings: vec!["utf8".to_string(), "base64".to_string()],
            source_resume_path: None,
            host_render: false,
            render_item_facts: false,
        };

        let started = Instant::now();
        let (old_events, _) = rt
            .block_on(ship_path_storage_v2(
                &mut conn,
                &client,
                &capabilities,
                &old_with_image,
                "claude",
                None,
                false,
                Duration::from_secs(5),
            ))
            .expect("import_budget_reached must stop cleanly in one-shot ship");
        assert_eq!(old_events, 0);
        assert!(crate::import_history::hold_remaining().is_some());

        // Second history file is skipped immediately while held.
        let (second_events, _) = rt
            .block_on(ship_path_storage_v2(
                &mut conn,
                &client,
                &capabilities,
                &old_second,
                "claude",
                None,
                false,
                Duration::from_secs(5),
            ))
            .expect("held history file must skip cleanly");
        assert_eq!(second_events, 0);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "one-shot ship must not sleep on import_budget_reached"
        );

        // Recent (<24h) file still ships without the history marker.
        let (recent_events, _) = rt
            .block_on(ship_path_storage_v2(
                &mut conn,
                &client,
                &capabilities,
                &recent_file,
                "claude",
                None,
                false,
                Duration::from_secs(5),
            ))
            .expect("recent file must still ship while history is held");
        assert!(recent_events > 0);

        let log = server.join().unwrap();
        let put = log
            .iter()
            .find(|(line, _, _)| line.starts_with("put "))
            .expect("expected a media PUT for the historical image");
        assert!(
            put.1.contains("x-longhouse-import: history\r\n"),
            "historical media PUT must carry X-Longhouse-Import: history"
        );
        assert!(
            put.2 < original_png_len / 2,
            "historical inline image must be shrunk before upload ({} vs original {})",
            put.2,
            original_png_len
        );
        let env_post = log
            .iter()
            .find(|(line, _, _)| line.contains("/envelopes"))
            .expect("expected envelope POST for recent file");
        assert!(
            !env_post.1.contains("x-longhouse-import: history\r\n"),
            "recent file must not carry history marker"
        );
    }
}
