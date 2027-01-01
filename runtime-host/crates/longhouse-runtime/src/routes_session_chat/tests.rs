use std::fs;

use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use super::managed_token::{MANAGED_SESSION_SCOPE_HOOK, MANAGED_SESSION_TOKEN_LIFETIME_SECS};
use super::*;

#[test]
fn claude_attach_uses_the_managed_launcher_and_its_conversation_lock() {
    let command = super::console::build_managed_local_attach_command(
        "claude_channel_bridge",
        "22222222-2222-4222-8222-222222222222",
        "/project",
    );
    assert!(
        command.ends_with(
            "; exec longhouse claude --resume 22222222-2222-4222-8222-222222222222'"
        ),
        "{command}"
    );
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
        json!({"path": "/home/david/git/other", "project": "other", "git_repo": "github.com/x/other"}),
        json!({"path": "/home/david/git/longhouse", "project": "longhouse", "git_repo": "git@github.com:cipher982/longhouse.git"}),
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
#[allow(dead_code)] // The engine uses the rest.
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
    let unknown = describe_directed_input_delivery(&json!({
        "id": 1,
        "input_receipt": {
            "status": "failed",
            "intent": "steer",
            "error_json": json!({"code": "delivery_unknown", "delivery_unknown": true}).to_string(),
        }
    }));
    assert_eq!(unknown["state"], "unknown");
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
fn delivery_of_a_steer_is_not_the_agent_reading_it() {
    let steer = |extra: serde_json::Value| {
        let mut receipt = json!({"status": "delivered", "intent": "steer"});
        for (k, v) in extra.as_object().unwrap() {
            receipt[k] = v.clone();
        }
        delivery_of(receipt)
    };
    assert_eq!(steer(json!({})), "waiting_for_agent");
    assert_eq!(steer(json!({"durable_event_id": "e1"})), "delivered");
    assert_eq!(steer(json!({"steer_closed_at": "2026-12-22T20:20:00Z"})), "unread");
    // A command the provider answered never becomes a transcript row.
    assert_eq!(steer(json!({"command": {"name": "goal", "ran": true}})), "delivered");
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
        None,
        true,
        Some("gpt-6.3-astra"),
        true,
        Some("high"),
    ));
    // Whitespace / case-normalized identical model and effort does not block steer.
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        None,
        true,
        Some("  GPT-6.3-ASTRA "),
        true,
        Some("high"),
    ));
    // Changing model blocks steer so a new turn starts with the new model.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        None,
        true,
        Some("gpt-6.3-sol"),
        false,
        None,
    ));
    // Explicitly clearing model when one is running blocks steer.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        None,
        true,
        None,
        false,
        None,
    ));
    // Changing effort blocks steer.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        None,
        false,
        None,
        true,
        Some("low"),
    ));
    // Absent model and effort with no diverged thread config never block steer.
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        None,
        false,
        None,
        false,
        None,
    ));
    // A thread config PATCHed to a new model or effort while the turn runs
    // blocks steer even when the send omits `model`/`effort`.
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        Some(&json!({ "model": "gpt-6.3-sol", "effort": "high" })),
        false,
        None,
        false,
        None,
    ));
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        Some(&json!({ "model": null, "effort": "high" })),
        false,
        None,
        false,
        None,
    ));
    assert!(inputs::console_request_changes_active_turn_config(
        &turn,
        Some(&json!({ "model": "gpt-6.3-astra", "effort": "low" })),
        false,
        None,
        false,
        None,
    ));
    assert!(!inputs::console_request_changes_active_turn_config(
        &turn,
        Some(&json!({ "model": "gpt-6.3-astra", "effort": "high" })),
        false,
        None,
        false,
        None,
    ));
}

const BENCH_DEVICE: &str = "bench-device";
const BENCH_TOKEN: &str = "zdt_input_bench_token_owner1_cubews_0123456789";

/// One Console session with a running turn, on a real catalog and a fake
/// machine that records every command it is sent.
struct ConsoleBench {
    _tenant: crate::context::TenantContext,
    root: std::path::PathBuf,
    state: AppState,
    session_id: String,
    thread_id: String,
    run_id: String,
    commands: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
}

async fn create_bench_session(state: &AppState) -> (String, String) {
    let session_id = Uuid::new_v4().to_string();
    let thread_id = Uuid::new_v4().to_string();
    state
        .catalog
        .call(
            "session.console.create.v2",
            json!({"session": {
                "session_id": session_id,
                "thread_id": thread_id,
                "owner_id": 1,
                "provider": "claude",
                "device_id": BENCH_DEVICE,
                "machine_name": BENCH_DEVICE,
                "cwd": "/tmp",
                "started_at": Utc::now().to_rfc3339(),
            }}),
        )
        .await
        .unwrap();
    (session_id, thread_id)
}

fn bench_request(
    client_request_id: &str,
    automated: bool,
) -> super::inputs::NormalizedInputRequest {
    super::inputs::NormalizedInputRequest {
        text: "also run the tests".to_string(),
        intent: INPUT_INTENT_AUTO.to_string(),
        client_request_id: client_request_id.to_string(),
        report_id: None,
        model_specified: false,
        model: None,
        effort_specified: false,
        effort: None,
        automated,
    }
}

async fn json_response(resp: Response) -> (StatusCode, Value) {
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

impl ConsoleBench {
    async fn open(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "longhouse-input-{name}-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = crate::control_dispatch::tests::make_test_tenant(&root, "bench");
        let state = tenant.app_state();
        state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({"email": "owner@example.com", "provider": "test", "provider_user_id": null}),
            )
            .await
            .unwrap();
        let commands = state
            .control_registry
            .connect_fake_machine(
                1,
                BENCH_DEVICE,
                &[
                    "claude.turn_start",
                    "claude.turn_steer",
                    "claude.turn_interrupt",
                    "claude.send",
                    "claude.steer",
                ],
            )
            .await;
        let (session_id, thread_id) = create_bench_session(&state).await;
        let started = state
            .catalog
            .call(
                "session.console.turn.enqueue.v2",
                json!({"turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "fix the login test",
                    "client_request_id": "first",
                    "created_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        let bench = Self {
            _tenant: tenant,
            root,
            state,
            session_id,
            thread_id,
            run_id: started["turn"]["run_id"].as_str().unwrap().to_string(),
            commands,
        };
        bench.settle("active").await;
        bench
    }

    async fn settle(&self, turn_state: &str) {
        let updated = self
            .state
            .catalog
            .call(
                "session.console.turn.update.v2",
                json!({"turn": {
                    "run_id": self.run_id,
                    "session_id": self.session_id,
                    "thread_id": self.thread_id,
                    "owner_id": 1,
                    "provider": "claude",
                    "device_id": BENCH_DEVICE,
                    "state": turn_state,
                    "updated_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        assert_eq!(updated["applied"], true, "{updated}");
    }

    async fn send(&self, req: &super::inputs::NormalizedInputRequest) -> (StatusCode, Value) {
        let session = load_owned_session(&self.state, &self.session_id, 1)
            .await
            .unwrap();
        json_response(
            super::inputs::handle_unified_session_input(&self.state, &session, 1, req, None).await,
        )
        .await
    }

    fn steers(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c["command_type"] == CONSOLE_TURN_STEER_COMMAND)
            .map(|c| c["command_id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Answer the first steer the machine is sent.
    async fn answer_steer(&self, reply: Value) {
        self.answer(CONSOLE_TURN_STEER_COMMAND, 0, reply).await;
    }

    async fn answer(&self, kind: &str, index: usize, reply: Value) -> Value {
        for _ in 0..500 {
            let cmd = self
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c["command_type"] == kind)
                .nth(index)
                .cloned();
            if let Some(cmd) = cmd {
                let id = cmd["command_id"].as_str().unwrap();
                assert!(
                    self.state
                        .control_registry
                        .resolve_command_result(1, BENCH_DEVICE, id, reply)
                        .await
                );
                return cmd;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the machine was never sent {kind} ({index})");
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("bench").join("live.db")).unwrap()
    }

    /// Receipts and Console turns this session has besides its first turn.
    fn stored(&self) -> (i64, i64) {
        self.db()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM live_session_input_receipts \
                         WHERE session_id = ?1 AND client_request_id != 'first'), \
                        (SELECT COUNT(*) FROM live_console_turns \
                         WHERE session_id = ?1 AND run_id IS NOT ?2)",
                [&self.session_id, &self.run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn close(self) {
        let root = self.root.clone();
        drop(self);
        let _ = fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn queued_helm_images_reach_the_machine_intact_or_fail_without_sending() {
    let bench = ConsoleBench::open("helm-images").await;
    let state = &bench.state;
    let (sid, tid) = create_bench_session(state).await;
    let run = Uuid::new_v4();
    let now = Utc::now().to_rfc3339();
    let until = (Utc::now() + chrono::Duration::minutes(1)).to_rfc3339();
    // A Helm run at a turn boundary with a live send grant.
    bench.db().execute_batch(&format!(r#"
        UPDATE live_session_catalog SET origin_kind='managed' WHERE session_id='{sid}';
        INSERT INTO live_session_runs (id, thread_id, provider, started_at)
            VALUES ('{run}', '{tid}', 'claude', datetime('now'));
        INSERT INTO live_session_connections
            (run_id, adapter_connection_id, lease_generation, control_plane, acquisition_kind,
             acquired_at, last_health_at, can_send_input, control_observed_at, control_lease_ttl_ms,
             control_granted_ops_json, control_valid_until)
            VALUES ('{run}', 'conn', 'gen', 'test', 'spawned_control', datetime('now'),
                    datetime('now'), 1, datetime('now'), 60000, '["send_input"]', datetime('now','+1 minute'));
        INSERT INTO live_session_state (session_id, updated_at, activity_run_id, activity_sources_json)
            VALUES ('{sid}', datetime('now'), '{run}', json_object('claude_hook', json_object(
                'provider', 'claude', 'kind', 'idle', 'observed_at', '{now}',
                'valid_until', '{until}', 'received_at', '{now}')));
        CREATE TRIGGER require_complete_images BEFORE INSERT ON live_session_input_receipts
        WHEN NEW.session_id='{sid}' AND (SELECT count(*) FROM live_session_input_attachments
                                        WHERE input_receipt_id=NEW.id) != 2
        BEGIN SELECT RAISE(ABORT, 'receipt visible before both images'); END;
    "#)).unwrap();
    let mut session = load_owned_session(state, &sid, 1).await.unwrap();
    assert!(
        !session.is_console() && session.capability_available("send"),
        "{:?}",
        session.session_state
    );
    assert_eq!(session.session_state.activity.state, "quiescent", "{:?}", session.session_state);
    let mut req = bench_request("photo", false);
    req.intent = INPUT_INTENT_FOLLOW_UP.to_string();
    req.text.clear();
    let files = ["one", "two"].map(|name| InputUpload {
        filename: Some(format!("{name}.png")),
        mime_type: "image/png".into(),
        data: [b"\x89PNG\r\n\x1a\n".as_slice(), name.as_bytes()].concat(),
    });
    let uploads = InputUploads::build(&req.text, &req.intent, files.to_vec());
    let submit = || inputs::handle_unified_session_input(state, &session, 1, &req, Some(&uploads));
    let (a, b) = tokio::join!(submit(), submit());
    let (_, queued) = json_response(a).await;
    assert_eq!(queued["outcome"], "queued", "{queued}");
    let rid = queued["live_input_id"].as_str().unwrap();
    assert_eq!(json_response(b).await.1["live_input_id"], rid);
    let db = bench.db();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM live_session_input_attachments",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 2,
        "the duplicate did not leave a second upload group"
    );
    let mut previous_id = Value::Null;
    for i in 0..2 {
        let (sent, cmd) = tokio::join!(
            input_drain::wake_next_queued_input(state, &sid),
            bench.answer(
                MANAGED_CONTROL_COMMAND_SEND_TEXT,
                i,
                steer_error("turn_active")
            )
        );
        assert!(!sent);
        assert_ne!(previous_id, cmd["command_id"]);
        previous_id = cmd["command_id"].clone();
        let payload = &cmd["payload"];
        assert_eq!(payload["text"], "");
        assert_eq!(payload["client_request_id"], "photo");
        let refs = payload["attachments"].as_array().unwrap();
        assert_eq!(refs.len(), files.len());
        for (reference, file) in refs.iter().zip(&files) {
            assert_eq!(reference["sha256"], sha256_hex_bytes(&file.data));
            let id = reference["id"].as_str().unwrap();
            assert_eq!(
                reference["blob_url"],
                format!("/api/agents/sessions/{sid}/inputs/{rid}/attachments/{id}/blob")
            );
        }
    }
    // A partial group on a later claim cannot turn into a different prompt.
    db.execute(
        "DELETE FROM live_session_input_attachments WHERE original_filename='one.png'",
        [],
    )
    .unwrap();
    assert!(!input_drain::wake_next_queued_input(state, &sid).await);
    let status: String = db
        .query_row(
            "SELECT status FROM live_session_input_receipts WHERE id=?1",
            [rid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(bench.commands.lock().unwrap().len(), 2);
    drop(db);

    // The turn ends between the steer and the worker's fresh read. Requeue
    // changes the receipt intent to auto, while the digest still covers steer.
    session.session_state.activity.state = "thinking".into();
    req.client_request_id = "steer-photos".into();
    req.text = " compare both images ".into();
    req.intent = INPUT_INTENT_STEER.into();
    let uploads = InputUploads::build(&req.text, &req.intent, files.to_vec());
    let (reply, refused) = tokio::join!(
        inputs::handle_unified_session_input(state, &session, 1, &req, Some(&uploads)),
        bench.answer(MANAGED_CONTROL_COMMAND_STEER_TEXT, 0, steer_error("turn_active"))
    );
    assert_eq!(json_response(reply).await.1["outcome"], "queued");
    let (sent, retry) = tokio::join!(
        input_drain::wake_next_queued_input(state, &sid),
        bench.answer(MANAGED_CONTROL_COMMAND_SEND_TEXT, 2, json!({"ok":true}))
    );
    assert!(sent);
    for key in ["text", "client_request_id", "attachments"] {
        assert_eq!(retry["payload"][key], refused["payload"][key]);
    }
    bench.close();
}

fn steer_error(code: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": "test"}})
}

#[tokio::test]
async fn a_steer_whose_outcome_is_unknown_is_never_sent_again() {
    let bench = ConsoleBench::open("unknown").await;
    let req = bench_request("c-1", false);
    let ((status, _), ()) = tokio::join!(
        bench.send(&req),
        bench.answer_steer(steer_error("steer_outcome_unknown"))
    );
    assert_eq!(status, INPUT_OUTCOME_UNKNOWN_STATUS);

    // Neither while the turn runs nor after it ended.
    for ended in [false, true] {
        if ended {
            bench.settle("completed").await;
        }
        let (status, body) = bench.send(&req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["outcome"], "unknown");
    }
    assert_eq!(bench.steers().len(), 1);
    assert_eq!(bench.stored(), (1, 0), "one receipt and no turn");
    bench.close();
}

#[tokio::test]
async fn concurrent_steers_with_one_id_send_one_command() {
    let bench = ConsoleBench::open("concurrent").await;
    let req = bench_request("c-1", false);
    let ((first_status, first), (second_status, second), ()) = tokio::join!(
        bench.send(&req),
        bench.send(&req),
        bench.answer_steer(json!({"ok": true, "result": {"exit_code": 0}}))
    );
    assert_eq!(first_status, StatusCode::OK, "{first}");
    assert_eq!(second_status, StatusCode::OK, "{second}");
    assert_eq!(first["live_input_id"], second["live_input_id"]);
    assert!(first["outcome"] == "sent" || second["outcome"] == "sent");
    assert_eq!(bench.steers().len(), 1);

    let (_, replay) = bench.send(&req).await;
    assert_eq!(replay["outcome"], "sent");
    assert_eq!(bench.steers().len(), 1);
    assert_eq!(bench.stored(), (1, 0));
    bench.close();
}

#[tokio::test]
async fn a_steer_the_ended_turn_refused_becomes_one_queued_turn() {
    let bench = ConsoleBench::open("refused").await;
    let req = bench_request("c-1", true);
    let ((status, body), ()) = tokio::join!(
        bench.send(&req),
        bench.answer_steer(steer_error("turn_ended"))
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "queued");

    let (status, replay) = bench.send(&req).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["turn"]["turn_id"], body["turn"]["turn_id"]);
    assert_eq!(replay["live_input_id"], body["live_input_id"]);
    assert_eq!(bench.steers().len(), 1);
    assert_eq!(bench.stored(), (1, 1));
    bench.close();
}

#[tokio::test]
async fn an_agents_message_with_an_unknown_steer_is_delivered_at_most_once() {
    let bench = ConsoleBench::open("directed").await;
    let now = Utc::now();
    let clip = json!({"claude_print": {
        "provider": "claude",
        "kind": "running",
        "observed_at": now.to_rfc3339(),
        "received_at": now.to_rfc3339(),
        "valid_until": (now + chrono::Duration::minutes(5)).to_rfc3339(),
    }});
    bench
        .db()
        .execute(
            "INSERT INTO live_session_state \
             (session_id, updated_at, activity_run_id, activity_kind, activity_sources_json) \
             VALUES (?1, datetime('now'), ?2, 'running', ?3) \
             ON CONFLICT (session_id) DO UPDATE SET \
                 activity_run_id = excluded.activity_run_id, \
                 activity_kind = excluded.activity_kind, \
                 activity_sources_json = excluded.activity_sources_json",
            [&bench.session_id, &bench.run_id, &clip.to_string()],
        )
        .unwrap();
    let (sender_id, _) = create_bench_session(&bench.state).await;
    let sender = load_owned_session(&bench.state, &sender_id, 1)
        .await
        .unwrap();
    let message = || async {
        json_response(
            super::interactions::create_directed_input_for_actor(
                &bench.state,
                1,
                &sender,
                &bench.session_id,
                "please rebase",
                "di-1",
                None,
            )
            .await,
        )
        .await
    };
    let ((status, first), ()) = tokio::join!(
        message(),
        bench.answer_steer(steer_error("steer_outcome_unknown"))
    );
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(
        bench.stored(),
        (1, 0),
        "no follow-up behind an unknown steer"
    );

    let (_, again) = message().await;
    assert_eq!(again["id"], first["id"]);
    assert_eq!(bench.steers().len(), 1);
    assert_eq!(bench.stored(), (1, 0));
    bench.close();
}

#[tokio::test]
async fn done_with_a_running_turn_is_a_conflict_that_advises_stop() {
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    let bench = ConsoleBench::open("done").await;
    bench
        .state
        .catalog
        .call(
            "auth.device.create.v2",
            json!({
                "owner_id": 1,
                "token_id": Uuid::new_v4().hyphenated().to_string(),
                "device_id": BENCH_DEVICE,
                "token_hash": crate::routes_auth::sha256_hex(BENCH_TOKEN),
            }),
        )
        .await
        .unwrap();
    let app = crate::build_router(bench.state.clone(), false);
    let patch = |done: bool| {
        let app = app.clone();
        let uri = format!("/api/agents/sessions/{}/preferences", bench.session_id);
        async move {
            let resp = app
                .oneshot(
                    HttpRequest::builder()
                        .method("PATCH")
                        .uri(uri)
                        .header("x-agents-token", BENCH_TOKEN)
                        .header("content-type", "application/json")
                        .body(Body::from(json!({ "done": done }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            json_response(resp).await
        }
    };
    let (status, body) = patch(true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let detail = body.get("detail").unwrap_or(&body);
    assert_eq!(detail["code"], "session_has_live_work");
    assert_eq!(detail["live_work"], json!(["turn_running"]));
    assert!(detail["message"]
        .as_str()
        .unwrap()
        .contains("Stop it first"));

    bench.settle("completed").await;
    let (status, body) = patch(true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = patch(false).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let reopen = HttpRequest::builder()
        .method("PATCH")
        .uri(format!("/api/timeline/sessions/{}/preferences", bench.session_id))
        .header("content-type", "application/json")
        .body(Body::from(json!({"done":false}).to_string()))
        .unwrap();
    let (status, body) = json_response(app.clone().oneshot(reopen).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(app);
    bench.close();
}

#[tokio::test]
async fn patched_thread_config_queues_auto_send_and_rejects_explicit_steer_mid_turn() {
    let bench = ConsoleBench::open("patch-mid-turn").await;

    // Simulate the web composer's immediate PATCH when the user switches model
    // while a turn is already running.
    let patched = bench
        .state
        .catalog
        .call(
            "session.console.config.update.v2",
            json!({"config": {
                "session_id": bench.session_id,
                "owner_id": 1,
                "model": "claude-opus-5-5",
                "effort": "high",
                "updated_at": (Utc::now() + chrono::Duration::seconds(2)).to_rfc3339(),
            }}),
        )
        .await
        .unwrap();
    assert_eq!(patched["found"], true, "{patched}");

    // An `auto` send that omits `model`/`effort` (because the client already
    // persisted them via PATCH) must queue a fresh turn, never steer the
    // running turn on the old model.
    let auto_req = bench_request("after-patch-auto", false);
    let (status, body) = bench.send(&auto_req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "queued", "{body}");
    assert_eq!(
        bench.steers().len(),
        0,
        "mid-turn auto send after config PATCH must not steer the old model"
    );
    // Settling the active turn promotes the queued turn, which must carry
    // the PATCHed model and effort.
    bench.settle("completed").await;
    let cur = bench
        .state
        .catalog
        .call(
            "session.console.turn.current.v2",
            json!({
                "session_id": bench.session_id,
                "owner_id": 1,
                "include_parked": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(cur["turn"]["provider_config"]["model"], "claude-opus-5-5", "{cur}");
    assert_eq!(cur["turn"]["provider_config"]["effort"], "high", "{cur}");

    // Re-open an active turn bench to verify explicit `steer` conflicts.
    bench.close();
    let bench = ConsoleBench::open("patch-mid-turn-steer").await;
    bench
        .state
        .catalog
        .call(
            "session.console.config.update.v2",
            json!({"config": {
                "session_id": bench.session_id,
                "owner_id": 1,
                "model": "claude-opus-5-5",
                "effort": "high",
                "updated_at": (Utc::now() + chrono::Duration::seconds(2)).to_rfc3339(),
            }}),
        )
        .await
        .unwrap();

    // An explicit `steer` while config differs (either via PATCH or inline)
    // must be rejected with 409 `steer_config_mismatch`.
    let mut explicit_steer = bench_request("after-patch-steer", false);
    explicit_steer.intent = INPUT_INTENT_STEER.to_string();
    let (status, body) = bench.send(&explicit_steer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let detail = body.get("detail").unwrap_or(&body);
    assert_eq!(detail["code"], "steer_config_mismatch");
    assert_eq!(bench.steers().len(), 0);

    // Inline model change on an explicit steer is also rejected with 409.
    let mut inline_steer = bench_request("inline-model-steer", false);
    inline_steer.intent = INPUT_INTENT_STEER.to_string();
    inline_steer.model_specified = true;
    inline_steer.model = Some("claude-sonnet-4-5".to_string());
    let (status, body) = bench.send(&inline_steer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let detail = body.get("detail").unwrap_or(&body);
    assert_eq!(detail["code"], "steer_config_mismatch");
    assert_eq!(bench.steers().len(), 0);

    bench.close();
}

/// The incident of 2026-12-31: a deploy restarted the host, a laptop took 74 s
/// to reconnect, and its running session read "Machine offline" and offered to
/// start again elsewhere.
#[tokio::test]
async fn a_dropped_machine_reconnects_before_it_is_offline_and_keeps_its_work_until_then() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let root = std::env::temp_dir().join(format!("longhouse-link-{}", Uuid::new_v4().simple()));
    let tenant = crate::control_dispatch::tests::make_test_tenant(&root, "link");
    let state = tenant.app_state();
    state
        .catalog
        .call(
            "auth.single_tenant.ensure.v2",
            json!({"email": "owner@example.com", "provider": "test", "provider_user_id": null}),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::build_router(state.clone(), false);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let connect = async |device: &str| {
        let url = format!("ws://{addr}/api/agents/control/ws");
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let hello = json!({"type": "hello", "device_id": device, "machine_name": device,
            "supports": ["claude.turn_start"], "provider_readiness": {"claude": {"state": "ready"}}});
        ws.send(WsMsg::Text(hello.to_string().into()))
            .await
            .unwrap();
        loop {
            let WsMsg::Text(frame) = ws.next().await.unwrap().unwrap() else {
                continue;
            };
            if serde_json::from_str::<Value>(&frame).unwrap()["type"] == "hello_ack" {
                return ws;
            }
        }
    };
    let origin = connect(BENCH_DEVICE).await;
    let _other = connect("other").await;
    let (session_id, _) = create_bench_session(&state).await;

    let reaches = async |expected: &str| {
        for _ in 0..500 {
            let session = load_owned_session(&state, &session_id, 1).await.unwrap();
            if session.session_state.host.state == expected {
                return session.session_state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the session's machine never read {expected}");
    };
    let http = reqwest::Client::new();
    let move_to_other = async || {
        let response = http
            .post(format!(
                "http://{addr}/api/sessions/{session_id}/continuations"
            ))
            .json(&json!({"target_device_id": "other", "target_cwd": "/tmp",
                "message": "carry on", "client_request_id": Uuid::new_v4().to_string()}))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };

    reaches("online").await;
    let mut pages = state.catalog.subscribe_events().unwrap();
    drop(origin);
    let dropped = reaches("reconnecting").await;
    assert!(
        pages.recv().await.is_some(),
        "an open page is told about the drop"
    );
    let blocked = &dropped.control.as_ref().unwrap().actions.start_turn;
    assert_eq!(blocked.reason.as_deref(), Some("machine_reconnecting"));
    assert_eq!(
        dropped.presentation.access.as_ref().unwrap().label,
        "Reconnecting"
    );
    let (status, refused) = move_to_other().await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["detail"]["code"], "origin_machine_reconnecting",
        "{refused}"
    );

    // Nobody writes anything when the grace runs out.
    let db = rusqlite::Connection::open(root.join("link").join("live.db")).unwrap();
    db.execute(
        "UPDATE machine_presence SET measured_at = datetime(measured_at, '-121 seconds') \
         WHERE device_id = ?1",
        [BENCH_DEVICE],
    )
    .unwrap();
    let gone = reaches("offline").await;
    let blocked = &gone.control.as_ref().unwrap().actions.start_turn;
    assert_eq!(blocked.reason.as_deref(), Some("machine_offline"));
    // Past the gate: what stops it now is that this session has no history to take.
    let (_, allowed) = move_to_other().await;
    assert_eq!(allowed["detail"]["code"], "native_resume_unavailable", "{allowed}");

    // A host that is stopping did not lose its machines: the row stays open for
    // the next process, which starts the grace.
    let _back = connect(BENCH_DEVICE).await;
    reaches("online").await;
    state.lifecycle.cancel.cancel();
    while state.control_registry.connected_count().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let open: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM machine_presence WHERE state = 'connected'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open, 2);

    server.abort();
    drop(tenant);
    let _ = std::fs::remove_dir_all(&root);
}
