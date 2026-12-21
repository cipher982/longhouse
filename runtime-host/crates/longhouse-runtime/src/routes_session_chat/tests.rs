use std::fs;

use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use super::managed_token::{MANAGED_SESSION_SCOPE_HOOK, MANAGED_SESSION_TOKEN_LIFETIME_SECS};
use super::*;

#[test]
fn claude_attach_uses_the_managed_launcher_and_its_conversation_lock() {
    // The hermetic reattach harness reads this same command fixture.
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../server/zerg/qa/provider_adapters/claude_attach.json"
    ))
    .unwrap();
    let command = super::console::build_managed_local_attach_command(
        "claude_channel_bridge",
        fixture["session_id"].as_str().unwrap(),
        "/project",
    );
    let exec = fixture["exec"].as_str().unwrap();
    assert!(command.ends_with(&format!("; {exec}'")), "{command}");
    assert!(!command.contains(fixture["provider_session_id"].as_str().unwrap()));
    assert!(!command.contains("LONGHOUSE_"));
}

#[test]
fn machine_control_capability_names_match_engine_manifest() {
    assert_eq!(
        machine_control_capability_for_command("codex", MANAGED_CONTROL_COMMAND_SEND_TEXT)
            .as_deref(),
        Some("codex.send")
    );
    assert_eq!(
        machine_control_capability_for_command("codex", MANAGED_CONTROL_COMMAND_STEER_TEXT)
            .as_deref(),
        Some("codex.steer")
    );
    assert_eq!(
        machine_control_capability_for_command("claude", MANAGED_CONTROL_COMMAND_INTERRUPT)
            .as_deref(),
        Some("claude.interrupt")
    );
}

fn build_multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    files: &[(&str, &str, &str, &[u8])],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in fields {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n").as_bytes(),
        );
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    for (field, filename, ct, bytes) in files {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n\
                 Content-Type: {ct}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

#[test]
fn router_registers_all_routes_without_path_conflicts() {
    // Constructing the Router panics immediately if Axum detects any route/param conflict.
    let _r: Router<AppState> = router();
}

#[test]
fn multipart_parser_and_attachment_validation_enforce_bounds_mime_and_signatures() {
    let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake";
    let jpeg_bytes: &[u8] = b"\xff\xd8\xff\xe0fakejpeg";
    let gif_bytes: &[u8] = b"GIF89a\x01\x00\x01\x00";
    let webp_bytes: &[u8] = b"RIFF\x10\x00\x00\x00WEBPVP8 ";

    let boundary = "----LonghouseBoundary123";
    let ct = format!("multipart/form-data; boundary={boundary}");

    // Valid upload with 4 allowed image formats
    let body = build_multipart_body(
        boundary,
        &[
            ("text", "inspect these"),
            ("intent", "auto"),
            ("client_request_id", "req-001"),
        ],
        &[
            ("attachments", "../../evil/a.png", "image/png", png_bytes),
            ("attachments", "b.jpg", "image/jpeg", jpeg_bytes),
            ("attachments", "c.gif", "image/gif", gif_bytes),
            ("attachments", "d.webp", "image/webp", webp_bytes),
        ],
    );
    let parsed = parse_multipart_input(&ct, &body).expect("valid multipart must parse");
    assert_eq!(
        parsed.fields.get("text").map(String::as_str),
        Some("inspect these")
    );
    assert_eq!(
        parsed.fields.get("client_request_id").map(String::as_str),
        Some("req-001")
    );
    assert_eq!(parsed.files.len(), 4);
    // Filename traversal stripped down to basename
    assert_eq!(parsed.files[0].filename.as_deref(), Some("a.png"));
    assert!(validate_uploaded_attachments(&parsed.files).is_ok());

    // Digest determinism check
    let u1 = InputUploads::build("inspect these", "auto", parsed.files.clone());
    let u2 = InputUploads::build("inspect these", "auto", parsed.files);
    assert_eq!(u1.payload_digest, u2.payload_digest);
    assert_eq!(u1.console_digest, u2.console_digest);
    assert_eq!(u1.payload_digest.len(), 64);

    // Reject > 4 attachments
    let too_many: Vec<InputUpload> = (0..5)
        .map(|i| InputUpload {
            filename: Some(format!("{i}.png")),
            mime_type: "image/png".to_string(),
            data: png_bytes.to_vec(),
        })
        .collect();
    let err = validate_uploaded_attachments(&too_many).unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert_eq!(err.1, "too_many_attachments");

    // Reject 0 attachments
    let err_empty = validate_uploaded_attachments(&[]).unwrap_err();
    assert_eq!(err_empty.0, StatusCode::BAD_REQUEST);
    assert_eq!(err_empty.1, "empty_attachments");

    // Reject disallowed MIME (SVG / HTML)
    let svg = vec![InputUpload {
        filename: Some("x.svg".to_string()),
        mime_type: "image/svg+xml".to_string(),
        data: b"<svg/>".to_vec(),
    }];
    let err_mime = validate_uploaded_attachments(&svg).unwrap_err();
    assert_eq!(err_mime.0, StatusCode::BAD_REQUEST);
    assert_eq!(err_mime.1, "unsupported_attachment_type");

    // Reject magic-byte signature mismatch -> 415
    let spoofed = vec![InputUpload {
        filename: Some("fake.jpg".to_string()),
        mime_type: "image/jpeg".to_string(),
        data: png_bytes.to_vec(),
    }];
    let err_sig = validate_uploaded_attachments(&spoofed).unwrap_err();
    assert_eq!(err_sig.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(err_sig.1, "attachment_signature_mismatch");

    // Reject > 2 MiB attachment
    let mut big = png_bytes.to_vec();
    big.resize(MAX_ATTACHMENT_BYTES + 1, 0u8);
    let oversize = vec![InputUpload {
        filename: Some("big.png".to_string()),
        mime_type: "image/png".to_string(),
        data: big,
    }];
    let err_big = validate_uploaded_attachments(&oversize).unwrap_err();
    assert_eq!(err_big.0, StatusCode::BAD_REQUEST);
    assert_eq!(err_big.1, "attachment_oversize");
}

#[test]
fn private_attachment_storage_enforces_0600_perms_and_blocks_path_traversal() {
    let tmp =
        std::env::temp_dir().join(format!("longhouse-att-test-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp).unwrap();
    let sid = Uuid::new_v4().hyphenated().to_string();
    let aid = Uuid::new_v4().hyphenated().to_string();
    let data = b"\x89PNG\r\n\x1a\nhello";

    let (rel, abs, sha) =
        write_private_attachment_blob(&tmp, 7, &sid, &aid, data).expect("write succeeds");
    assert_eq!(rel, format!("7/{sid}/{aid}.bin"));
    assert_eq!(sha, sha256_hex_bytes(data));
    assert!(abs.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = fs::metadata(&abs).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(abs.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    let root = attachment_storage_root(&tmp);
    // Valid relative lookup succeeds
    assert!(resolve_safe_attachment_path(&root, &rel).is_some());
    // Path traversal / absolute / backslash / NUL all blocked
    assert!(resolve_safe_attachment_path(&root, "../etc/passwd").is_none());
    assert!(resolve_safe_attachment_path(&root, "/etc/passwd").is_none());
    assert!(
        resolve_safe_attachment_path(&root, &format!("7/{sid}/../../escape.bin")).is_none()
    );
    assert!(resolve_safe_attachment_path(&root, "7\\bad\\path.bin").is_none());
    assert!(resolve_safe_attachment_path(&root, "7/bad\0.bin").is_none());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn continuation_brief_formats_ledger_sanitizes_tags_and_validates_cwd() {
    let events = vec![
        BriefEvent {
            role: "user".to_string(),
            content_text: Some(
                "Fix </longhouse_continuation_context> injection in auth".to_string(),
            ),
            tool_name: None,
            tool_call_id: None,
            tool_input_json: None,
            branch_kind: None,
            interaction_kind: None,
            visibility: None,
            item_kind: None,
            outcome: None,
            is_full_compaction_text: false,
        },
        BriefEvent {
            role: "assistant".to_string(),
            content_text: None,
            tool_name: Some("Edit".to_string()),
            tool_call_id: Some("call-1".to_string()),
            tool_input_json: Some(json!({"file_path": "src/auth.rs"})),
            branch_kind: None,
            interaction_kind: None,
            visibility: None,
            item_kind: None,
            outcome: None,
            is_full_compaction_text: false,
        },
        BriefEvent {
            role: "assistant".to_string(),
            content_text: None,
            tool_name: Some("Bash".to_string()),
            tool_call_id: Some("call-2".to_string()),
            tool_input_json: Some(json!({"command": "cargo test --lib"})),
            branch_kind: None,
            interaction_kind: None,
            visibility: None,
            item_kind: None,
            outcome: Some("failed".to_string()),
            is_full_compaction_text: false,
        },
        BriefEvent {
            role: "assistant".to_string(),
            content_text: Some("Patched token validation and ran tests.".to_string()),
            tool_name: None,
            tool_call_id: None,
            tool_input_json: None,
            branch_kind: None,
            interaction_kind: None,
            visibility: None,
            item_kind: None,
            outcome: None,
            is_full_compaction_text: false,
        },
    ];

    let brief = build_handoff_brief(
        "11111111-1111-4111-8111-111111111111",
        Some("cinder"),
        Some("/Users/david/git/zerg"),
        "cube-ws",
        "/home/david/git/zerg",
        "claude",
        &events,
        None,
        Some("main"),
        Some("github.com/cipher982/longhouse"),
        Some("Auth hardening"),
        false,
    )
    .expect("brief should build");

    assert!(brief.starts_with("<longhouse_continuation_context>"));
    assert!(brief.ends_with("</longhouse_continuation_context>"));
    assert!(brief.contains("&lt;/longhouse_continuation_context&gt;"));
    assert!(brief.contains("src/auth.rs"));
    assert!(brief.contains("[failed] cargo test --lib"));
    assert!(brief.contains("[Initial user request]"));
    assert!(brief.contains("[Assistant]"));
    assert_eq!(brief_digest(&brief).len(), 64);
    assert!(estimate_tokens(&brief) > 20);

    assert!(validate_target_cwd("/work/repo").is_ok());
    assert!(validate_target_cwd("~/git/zerg").is_ok());
    assert!(validate_target_cwd("relative/path").is_err());
    assert!(validate_target_cwd("/work/../secret").is_err());
    assert!(validate_target_cwd("/work/bad\x07char").is_err());

    let ws = vec![
        json!({"cwd": "/home/david/git/other", "project": "other", "git_repo": "github.com/x/other"}),
        json!({"cwd": "/home/david/git/longhouse", "project": "longhouse", "git_repo": "git@github.com:cipher982/longhouse.git"}),
    ];
    assert_eq!(
        resolve_default_target_cwd(
            Some("/Users/david/git/longhouse"),
            Some("https://github.com/cipher982/longhouse"),
            Some("longhouse"),
            &ws
        ),
        "/home/david/git/longhouse"
    );
}

#[test]
fn permission_decision_shaping_and_managed_session_token_scoping() {
    // Pending decision
    let pending = shape_permission_decision(&json!({ "resolved": false }));
    assert_eq!(pending["resolved"], false);
    assert!(pending["decision"].is_null());

    // Resolved allow
    let allow = shape_permission_decision(&json!({
        "resolved": true,
        "decision": "allow",
        "reason": "Longhouse allow",
    }));
    assert_eq!(allow["resolved"], true);
    assert_eq!(allow["decision"], "allow");
    assert_eq!(allow["reason"], "Longhouse allow");

    // Managed session token round-trip & audience/scope enforcement
    let sid = "22222222-2222-4222-8222-222222222222";
    let secret = "unit-test-secret-0123456789";
    let tok = issue_managed_session_token(
        42,
        sid,
        Some("zerg"),
        Some("cinder"),
        MANAGED_SESSION_SCOPE_HOOK,
        "tenant-a",
        secret,
    )
    .expect("mint hook token");
    assert!(tok.starts_with("zst_"));

    let now = Utc::now().timestamp();
    let parsed = validate_managed_session_token(&tok, "tenant-a", secret, now)
        .expect("valid token must pass");
    assert_eq!(parsed.owner_id, 42);
    assert_eq!(parsed.session_id, sid);
    assert_eq!(parsed.scope, "hook");
    assert_eq!(parsed.device_id.as_deref(), Some("cinder"));

    // Wrong tenant audience fails closed
    assert!(validate_managed_session_token(&tok, "tenant-b", secret, now).is_none());
    // Wrong signing secret fails closed
    assert!(validate_managed_session_token(&tok, "tenant-a", "wrong-secret", now).is_none());
    // Expired token fails closed
    assert!(validate_managed_session_token(
        &tok,
        "tenant-a",
        secret,
        now + MANAGED_SESSION_TOKEN_LIFETIME_SECS + 10
    )
    .is_none());
}

#[test]
fn slash_commands_a_provider_runs_mid_turn_go_now() {
    for mode in ["helm", "console"] {
        let runs = |text: &str| slash_command_runs_mid_turn("codex", mode, text);
        assert!(runs("/goal clear"));
        assert!(runs("  /goal Clear "));
        assert!(runs("/goal pause"));
        assert!(runs("/rename Proof run"));
        assert!(runs("/model gpt-6"));
        assert!(runs("/stop"));
        // Bare pickers and refusals are not controls; setting or resuming a
        // goal, compacting or a review may start a turn.
        assert!(!runs("/rename"));
        assert!(!runs("/model"));
        assert!(!runs("/goal ship the fix"));
        assert!(!runs("/goal resume"));
        assert!(!runs("/compact"));
        assert!(!runs("/review the diff"));
        assert!(!runs("/goalclear"));
        assert!(!runs("//goal clear"));
        assert!(!runs("goal clear"));
    }
    assert!(slash_command_runs_mid_turn("Codex", "helm", "/goal clear"));
    assert!(!slash_command_runs_mid_turn("codex", "shadow", "/goal clear"));
}

/// The engine's parser, compiled in as it is, to hold the two equal.
#[path = "../../../../../engine/crates/longhouse-core/src/slash_input.rs"]
#[allow(dead_code)]
mod engine_slash_input;

#[test]
fn slash_command_parse_matches_the_engine() {
    for text in [
        "/goal clear",
        "  /goal   ship it  ",
        "/model",
        "/skill:review now",
        "/a.b-c_d x",
        "//goal clear",
        "/tmp/x is broken",
        "/",
        "/ goal",
        "goal clear",
        "",
        "/goal\tclear",
        "/日本 x",
    ] {
        let engine = engine_slash_input::command(text).map(|c| (c.name, c.args));
        let here = slash_command(text).map(|(n, a)| (n.to_string(), a.to_string()));
        assert_eq!(here, engine, "{text:?}");
    }
}

#[test]
fn slash_command_and_directed_input_delivery_helpers() {
    assert!(is_slash_command("/model sonnet"));
    assert!(is_slash_command("  /compact"));
    assert!(!is_slash_command("// not a command"));
    assert!(!is_slash_command("/tmp/file.txt"));
    assert!(!is_slash_command("hello world"));

    let env = render_directed_input_envelope(
        "33333333-3333-4333-8333-333333333333",
        "claude",
        "cinder",
        Some("cipher982/longhouse"),
        Some("main"),
        Some("Wave 4B"),
        99,
        "please check test output",
    );
    assert!(env.starts_with("[Longhouse directed input]\n"));
    assert!(env.contains("\"input_id\":99"));
    assert!(env.contains("\"untrusted_peer_input\":true"));

    let stored = describe_directed_input_delivery(&json!({"id": 1}));
    assert_eq!(stored["state"], "stored");
    let steered = describe_directed_input_delivery(&json!({
        "id": 1,
        "input_receipt": { "status": "delivered", "intent": "steer" }
    }));
    assert_eq!(steered["state"], "steered");
}

#[test]
fn command_ack_reports_whether_the_provider_answered() {
    let ran = super::inputs::command_reply(&json!({"command": "rename", "turn_started": false}))
        .unwrap();
    assert_eq!(ran["name"], "rename");
    assert_eq!(ran["ran"], true);
    assert_eq!(ran["turn_started"], false);

    let started =
        super::inputs::command_reply(&json!({"command": "goal", "turn_started": true})).unwrap();
    assert_eq!(started["ran"], true);
    assert_eq!(started["turn_started"], true);

    let typed = super::inputs::command_reply(&json!({"command": "goal"})).unwrap();
    assert_eq!(typed["name"], "goal");
    assert_eq!(typed["ran"], false);
    assert!(typed.get("turn_started").is_none());

    assert!(super::inputs::command_reply(&json!({"exit_code": 0})).is_none());
    assert!(super::inputs::command_reply(&json!({"command": " "})).is_none());
    assert_eq!(
        super::inputs::command_reply(&json!({"command": "goal", "turn_started": false})),
        Some(json!({"name": "goal", "ran": true, "turn_started": false}))
    );
}

#[test]
fn a_receipt_summary_carries_the_stored_command_answer() {
    let answer = json!({"name": "goal", "ran": true, "turn_started": false});
    let receipt = json!({
        "id": "r1", "session_id": "s1", "text": "/goal clear", "status": "delivered",
        "intent": "auto", "command": answer,
    });
    let summary = super::project_receipt_summary(&receipt, 1, None);
    assert_eq!(summary["command"], answer);
    let plain = json!({"id": "r2", "session_id": "s1", "text": "hi", "status": "delivered"});
    assert!(super::project_receipt_summary(&plain, 1, None)["command"].is_null());
}

#[test]
fn receipt_summary_keeps_the_turns_transcript_clock_start() {
    let summary = super::project_receipt_summary(
        &json!({
            "live_input_id": "receipt-1",
            "client_request_id": "web-1",
            "text": "fix it",
            "status": "delivered",
            "delivery_status": "delivered",
            "created_at": "2026-12-16T04:35:53Z",
            "turn": {
                "turn_id": "turn-1",
                "run_id": "run-1",
                "state": "active",
                "origin": "user",
                "is_fresh": true,
                "started_at": "2026-12-16T04:35:53Z",
                "transcript_started_at": "2026-12-16T04:35:52Z",
            },
        }),
        1,
        None,
    );
    assert_eq!(summary["turn"]["started_at"], "2026-12-16T04:35:53Z");
    assert_eq!(
        summary["turn"]["transcript_started_at"],
        "2026-12-16T04:35:52Z"
    );
}

#[test]
fn console_turn_receipt_carries_its_start_only_when_the_turn_began() {
    let starting = console_turn_receipt_json(
        &json!({
            "turn_id": "turn-1",
            "run_id": "run-1",
            "state": "starting",
            "created_at": "2026-12-16T04:35:53Z",
            "transcript_started_at": "2026-12-16T04:35:52Z",
        }),
        Some("receipt-1"),
    );
    assert_eq!(starting["started_at"], "2026-12-16T04:35:53Z");
    assert_eq!(starting["transcript_started_at"], "2026-12-16T04:35:52Z");

    let queued = console_turn_receipt_json(
        &json!({
            "turn_id": "turn-2",
            "run_id": null,
            "state": "queued",
            "created_at": "2026-12-16T04:30:00Z",
        }),
        Some("receipt-2"),
    );
    assert!(queued["started_at"].is_null());
}

#[test]
fn session_lock_manager_is_isolated_per_instance() {
    let mgr_a = SessionLockManager::default();
    let mgr_b = SessionLockManager::default();
    let sid = "44444444-4444-4444-8444-444444444444";

    assert!(mgr_a.acquire(sid, "holder-1", 60).is_some());
    assert!(mgr_a.acquire(sid, "holder-2", 60).is_none());
    // Separate tenant instance is completely independent
    assert!(mgr_b.acquire(sid, "holder-2", 60).is_some());
    // Wrong holder cannot release
    assert!(!mgr_a.release(sid, Some("holder-2")));
    // Correct holder releases cleanly
    assert!(mgr_a.release(sid, Some("holder-1")));
    assert!(mgr_a.get_lock_info(sid).is_none());
}

#[test]
fn a_launch_failure_is_not_delivered_offers_retry_and_says_why() {
    // OMP exited before it was ready: the run's terminal event carries
    // `provider_launch_failed` and OMP's words, and the message never reached
    // the transcript, so it reads as not delivered with Retry.
    let detail = "OMP exited (exit status: 3) before it was ready: error: model x is not configured";
    assert!(input_failure_retryable(Some("provider_launch_failed")));
    assert_eq!(
        input_failure_sentence(Some("provider_launch_failed"), Some("omp"), Some(detail)),
        detail
    );
}

#[test]
fn the_receipts_fingerprint_changes_when_a_turn_goes_stale() {
    let row = |state: &str, fresh: bool| {
        json!({"client_request_id": "c1", "status": "delivered",
               "turn": {"turn_id": "t1", "state": state, "is_fresh": fresh}})
    };
    let sig = |rows: &[serde_json::Value]| super::receipts_signature(rows);
    assert_eq!(sig(&[row("active", true)]), sig(&[row("active", true)]));
    // The input row shows a stale turn, so the page must read it.
    assert_ne!(sig(&[row("active", true)]), sig(&[row("active", false)]));
    assert_ne!(sig(&[row("active", true)]), sig(&[row("completed", true)]));
    assert_ne!(sig(&[row("active", true)]), sig(&[]));
}

fn delivery_of(receipt: serde_json::Value) -> String {
    let mut receipt = receipt;
    receipt["id"] = json!("r1");
    receipt["session_id"] = json!("s1");
    super::project_receipt_summary(&receipt, 1, None)["delivery"]
        .as_str()
        .unwrap()
        .to_string()
}

fn turn_receipt(status: &str, intent: &str, state: &str, fresh: bool) -> serde_json::Value {
    json!({"status": status, "intent": intent,
           "turn": {"turn_id": "t1", "state": state, "is_fresh": fresh}})
}

fn failed_with(code: &str) -> serde_json::Value {
    json!({"status": "failed", "error_json": json!({"code": code, "message": "m"}).to_string()})
}

#[test]
fn delivery_queued_waits_for_the_running_turn() {
    assert_eq!(delivery_of(json!({"status": "queued", "intent": "follow_up"})), "queued");
    assert_eq!(delivery_of(turn_receipt("queued", "auto", "queued", true)), "queued");
    assert_eq!(delivery_of(turn_receipt("delivering", "auto", "queued", true)), "queued");
}

#[test]
fn delivery_waiting_for_machine_is_the_saved_offline_rule() {
    let offline = json!({"status": "delivering",
        "error_json": json!({"code": "machine_unreachable"}).to_string()});
    assert_eq!(delivery_of(offline), "waiting_for_machine");
    let mut with_turn = turn_receipt("delivering", "auto", "starting", true);
    with_turn["error_json"] = json!({"code": "machine_unreachable"}).to_string().into();
    assert_eq!(delivery_of(with_turn), "waiting_for_machine");
}

#[test]
fn delivery_sending_is_a_receipt_being_handed_over() {
    assert_eq!(delivery_of(json!({"status": "delivering"})), "sending");
    // A steer has no provider to start, so it is sending, not starting.
    assert_eq!(delivery_of(turn_receipt("delivering", "steer", "active", true)), "sending");
    assert_eq!(delivery_of(turn_receipt("delivering", "auto", "draining", true)), "sending");
    // Runtime restarting: not settled, nothing to press.
    let mut draining = json!({"status": "delivering"});
    draining["error_json"] = json!({"code": "runtime_draining"}).to_string().into();
    assert_eq!(delivery_of(draining), "sending");
}

#[test]
fn delivery_starting_is_a_console_turn_that_does_not_hold_the_message_yet() {
    assert_eq!(delivery_of(turn_receipt("delivering", "auto", "starting", true)), "starting");
    assert_eq!(delivery_of(turn_receipt("delivering", "auto", "active", true)), "starting");
}

#[test]
fn delivery_delivered_is_the_provider_having_it() {
    assert_eq!(delivery_of(json!({"status": "delivered"})), "delivered");
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "active", true)), "delivered");
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "completed", true)), "delivered");
    // Stopped after delivery: the provider still has it.
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "cancelled", true)), "delivered");
    // In the transcript, whatever else the receipt says.
    let mut recorded = failed_with("delivery_unknown");
    recorded["durable_event_id"] = json!("e1");
    assert_eq!(delivery_of(recorded), "delivered");
}

#[test]
fn delivery_stale_is_a_quiet_console_turn_delivered_or_not() {
    assert_eq!(delivery_of(turn_receipt("delivering", "auto", "active", false)), "stale");
    // The provider has it, but web keeps the no-recent-signal caveat on it.
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "active", false)), "stale");
    assert_eq!(delivery_of(turn_receipt("queued", "auto", "queued", false)), "stale");
    // No is_fresh at all reads as not fresh.
    let no_fresh = json!({"status": "delivering",
        "turn": {"turn_id": "t1", "state": "draining"}});
    assert_eq!(delivery_of(no_fresh), "stale");
    // A turn that ended says nothing about staleness.
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "completed", false)), "delivered");
}

#[test]
fn delivery_unconfirmed_is_the_server_giving_up_on_the_machine() {
    for code in ["delivery_unknown", "provider_unknown", "input_receipt_unknown"] {
        assert_eq!(delivery_of(failed_with(code)), "unconfirmed", "{code}");
    }
}

#[test]
fn delivery_failed_includes_a_run_that_failed_before_the_transcript_recorded_it() {
    assert_eq!(delivery_of(failed_with("send_failed")), "failed");
    assert_eq!(delivery_of(turn_receipt("delivered", "auto", "failed", true)), "failed");
    assert_eq!(delivery_of(turn_receipt("failed", "auto", "active", true)), "failed");
    // Cancelled with an error is a failure the way web draws it today.
    let cancelled_err = json!({"status": "cancelled",
        "error_json": json!({"code": "cancelled"}).to_string()});
    assert_eq!(delivery_of(cancelled_err), "failed");
}

#[test]
fn delivery_cancelled_is_a_receipt_cancelled_with_no_error() {
    assert_eq!(delivery_of(json!({"status": "cancelled"})), "cancelled");
    assert_eq!(delivery_of(turn_receipt("cancelled", "auto", "completed", true)), "cancelled");
    // A cancelled receipt on a turn that still runs is not settled.
    assert_eq!(delivery_of(turn_receipt("cancelled", "auto", "active", true)), "unconfirmed");
}

#[test]
fn the_receipts_fingerprint_changes_with_the_delivery_phase() {
    let summary = |state: &str, fresh: bool| {
        super::project_receipt_summary(
            &json!({"id": "r1", "session_id": "s1", "client_request_id": "c1",
                    "status": "delivered",
                    "turn": {"turn_id": "t1", "state": state, "is_fresh": fresh}}),
            1,
            None,
        )
    };
    assert_ne!(
        super::receipts_signature(&[summary("active", true)]),
        super::receipts_signature(&[summary("active", false)])
    );
}

fn loaded_console_session(closed_at: Option<&str>, done_at: Option<&str>) -> LoadedSession {
    let sid = Uuid::new_v4();
    let row = json!({
        "facts": {
            "catalog": {
                "session_id": sid.hyphenated().to_string(),
                "provider": "claude",
                "origin_kind": "console",
                "device_id": "cube-ws",
                "closed_at": closed_at,
                "done_at": done_at,
                "last_console_result_at": "2026-12-16T01:00:00Z",
            },
            "heads": [],
        },
        "heads_truncated": false,
        "heads": [],
    });
    let proj = project_catalog_session_facts(&row, 1, "2026-12-17T00:00:00Z");
    LoadedSession {
        id: sid.hyphenated().to_string(),
        uuid: sid,
        provider: "claude".to_string(),
        device_id: Some("cube-ws".to_string()),
        device_name: Some("cube-ws".to_string()),
        cwd: None,
        project: None,
        git_repo: None,
        git_branch: None,
        summary_title: None,
        anchor_title: None,
        provider_session_id: None,
        checkpoint_run: None,
        primary_thread_id: None,
        command_family: Some("console_turn".to_string()),
        session_state: proj.session_state,
        ancestor_session_ids: vec![],
    }
}

#[test]
fn automated_input_rejects_closed_and_done_sessions_but_allows_open_console() {
    let open = loaded_console_session(None, None);
    assert_eq!(open.automated_input_block_reason(), None);
    assert!(require_agent_session_open_for_input(&open).is_ok());

    let done = loaded_console_session(None, Some("2026-12-16T02:00:00Z"));
    assert_eq!(
        done.automated_input_block_reason().map(|(code, _)| code),
        Some("session_done")
    );
    let err = require_agent_session_open_for_input(&done).unwrap_err();
    assert_eq!(err.status(), StatusCode::CONFLICT);

    let closed = loaded_console_session(Some("2026-12-16T02:00:00Z"), None);
    assert_eq!(
        closed.automated_input_block_reason().map(|(code, _)| code),
        Some("session_closed")
    );
    let err = require_agent_session_open_for_input(&closed).unwrap_err();
    assert_eq!(err.status(), StatusCode::CONFLICT);
}

#[test]
fn automated_input_source_resolution_and_wrapping() {
    let principal = AgentPrincipal {
        owner_id: 1,
        device_id: Some("cube-ws".to_string()),
        token_hash: None,
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::USER_AGENT,
        axum::http::HeaderValue::from_static("sauron-longhouse-ship-watch/1.0"),
    );

    assert_eq!(
        resolve_automated_input_source(Some("sauron:longhouse-ship-watch"), &headers, &principal),
        "sauron:longhouse-ship-watch"
    );
    assert_eq!(
        resolve_automated_input_source(Some("bad\"<tag>source"), &headers, &principal),
        "badtagsource"
    );
    assert_eq!(
        resolve_automated_input_source(None, &headers, &principal),
        "sauron-longhouse-ship-watch"
    );
    assert_eq!(
        resolve_automated_input_source(None, &HeaderMap::new(), &principal),
        "device:cube-ws"
    );

    let wrapped = wrap_automated_input_text("CI failed on main", "sauron:longhouse-ship-watch");
    assert_eq!(
        wrapped,
        "<automated source=\"sauron:longhouse-ship-watch\">\nCI failed on main\n</automated>"
    );
    // Idempotent: already-wrapped automated text is not double-wrapped.
    assert_eq!(
        wrap_automated_input_text(&wrapped, "sauron:longhouse-ship-watch"),
        wrapped
    );
    // Slash commands stay raw controls.
    assert_eq!(
        wrap_automated_input_text("/compact", "sauron:longhouse-ship-watch"),
        "/compact"
    );
    // A `//` literal is text: wrapped, with the escaping slash dropped, because
    // the downstream unescape only sees a literal that leads the text.
    assert_eq!(
        wrap_automated_input_text("//ttlit hello", "sauron:longhouse-ship-watch"),
        "<automated source=\"sauron:longhouse-ship-watch\">\n/ttlit hello\n</automated>"
    );
}

#[test]
fn session_input_request_distinguishes_absent_null_and_present_model_and_effort() {
    let absent: SessionInputRequest = serde_json::from_value(json!({
        "text": "hello",
        "client_request_id": "req-1",
    }))
    .unwrap();
    let (norm, _) = inputs::normalize_input_request_for_test(absent).unwrap();
    assert!(!norm.model_specified);
    assert_eq!(norm.model, None);
    assert!(!norm.effort_specified);
    assert_eq!(norm.effort, None);

    let explicit_null: SessionInputRequest = serde_json::from_value(json!({
        "text": "hello",
        "client_request_id": "req-2",
        "model": null,
        "effort": null,
    }))
    .unwrap();
    let (norm, _) = inputs::normalize_input_request_for_test(explicit_null).unwrap();
    assert!(norm.model_specified);
    assert_eq!(norm.model, None);
    assert!(norm.effort_specified);
    assert_eq!(norm.effort, None);

    let explicit_val: SessionInputRequest = serde_json::from_value(json!({
        "text": "hello",
        "client_request_id": "req-3",
        "model": "gpt-6.3-astra",
        "effort": "high",
    }))
    .unwrap();
    let (norm, _) = inputs::normalize_input_request_for_test(explicit_val).unwrap();
    assert!(norm.model_specified);
    assert_eq!(norm.model.as_deref(), Some("gpt-6.3-astra"));
    assert!(norm.effort_specified);
    assert_eq!(norm.effort.as_deref(), Some("high"));
}

#[test]
fn console_steer_config_change_detects_only_actual_model_or_effort_deltas() {
    let turn = json!({
        "turn_id": "t-1",
        "provider_config": {
            "model": "gpt-6.3-astra",
            "effort": "high",
        }
    });
    // Echoing the running turn's own model and effort does not block steer.
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        true,
        Some("gpt-6.3-astra"),
        true,
        Some("high"),
    ));
    // Whitespace / case-normalized identical model and effort does not block steer.
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        true,
        Some("  GPT-6.3-ASTRA "),
        true,
        Some("high"),
    ));
    // Changing model blocks steer so a new turn starts with the new model.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        true,
        Some("gpt-6.3-sol"),
        false,
        None,
    ));
    // Explicitly clearing model when one is running blocks steer.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        true,
        None,
        false,
        None,
    ));
    // Changing effort blocks steer.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        false,
        None,
        true,
        Some("low"),
    ));
    // Absent model and effort never block steer.
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        false,
        None,
        false,
        None,
    ));
}
