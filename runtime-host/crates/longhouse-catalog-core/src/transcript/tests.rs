use super::*;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use uuid::Uuid;

fn sample_render_spec(
    session_id: Uuid,
    gen_id: Uuid,
    records: Vec<RenderRecord>,
) -> RenderObjectSpec {
    RenderObjectSpec {
        format_version: 3,
        session_id,
        render_generation: gen_id,
        parser_revision: "parser-v5".to_string(),
        ordering_revision: "order-v2".to_string(),
        machine_id: "cinder".to_string(),
        provider: "claude".to_string(),
        opaque_source_id: "/tmp/session.jsonl".to_string(),
        source_epoch: Uuid::new_v4(),
        source_envelope_id: "a".repeat(64),
        records,
    }
}

#[test]
fn tool_presentation_covers_exact_mcp_codex_exec_and_shell_summary() {
    let bash = project_tool_presentation(
        Some("Bash"),
        Some(&json!({"command": "git status && cargo test", "description": "Check repo"})),
        Some("claude"),
    )
    .unwrap();
    assert_eq!(bash["label"], "Shell");
    assert_eq!(bash["tier"], "action");
    assert_eq!(bash["shell_summary"]["confidence"], "syntactic");
    assert_eq!(
        bash["shell_summary"]["operations"][0]["label"],
        "git status"
    );
    assert_eq!(
        bash["shell_summary"]["operations"][1]["label"],
        "cargo test"
    );

    // Dynamic/eval construct lowers confidence to "partial"
    let partial_bash = project_tool_presentation(
        Some("Bash"),
        Some(&json!({"command": "eval \"$CMD\" && git status"})),
        Some("claude"),
    )
    .unwrap();
    assert_eq!(partial_bash["shell_summary"]["confidence"], "partial");

    let ct = resolve_call_text(Some(&bash), &[], None);
    assert_eq!(ct.tool_intent.as_deref(), Some("Check repo"));
    assert_eq!(ct.tool_intent_source.as_deref(), Some("authored"));
    assert_eq!(ct.tool_target.as_deref(), Some("git status && cargo test"));

    // MCP namespace resolution
    let mcp = project_tool_presentation(
        Some("mcp__longhouse__search_sessions"),
        Some(&json!({"query": "rust"})),
        Some("claude"),
    )
    .unwrap();
    assert_eq!(mcp["disposition"], "generic");
    assert_eq!(mcp["mcp_namespace"], "longhouse");
    assert_eq!(mcp["label"], "search_sessions");
    assert_eq!(mcp["icon"], "O");

    // Codex exec single-child forwarded wrapper recedes
    let wrapper_src =
        r#"const out = await tools.read_file({file_path: "/repo/src/main.rs"}); text(out);"#;
    let codex = project_tool_presentation(
        Some("exec"),
        Some(&Value::String(wrapper_src.to_string())),
        Some("codex"),
    )
    .unwrap();
    assert_eq!(codex["wrapper_recedes"], true);
    assert_eq!(codex["tool_name"], "read_file");
    assert_eq!(codex["label"], "Read");
    assert_eq!(codex["rule_id"], "codex:exec:single-child:v1");
    let codex_text = resolve_call_text(Some(&codex), &[], None);
    assert_eq!(codex_text.tool_intent.as_deref(), Some("src/main.rs"));
    assert_eq!(codex_text.tool_intent_source.as_deref(), Some("derived"));
}

#[test]
fn noise_stripping_and_secret_redaction_preserve_code_and_mask_keys() {
    let raw = "Hello\n<system-reminder>secret prompt</system-reminder>\n`<system-reminder>keep</system-reminder>`\n\n\n\nWorld";
    let cleaned = strip_noise(raw);
    assert!(!cleaned.contains("secret prompt"));
    assert!(cleaned.contains("`<system-reminder>keep</system-reminder>`"));
    assert!(!cleaned.contains("\n\n\n"));

    let fake_ant = format!("{}{}", "sk-ant-", "12345678901234567890123456");
    let fake_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let fake_gh = format!("{}{}", "ghp_", "123456789012345678901234567890123456");
    let secret_text = format!("key={fake_ant} aws={fake_aws} gh={fake_gh}");
    let redacted = redact_secrets(&secret_text);
    assert!(redacted.contains("[ANTHROPIC_KEY]"));
    assert!(redacted.contains("[AWS_ACCESS_KEY]"));
    assert!(redacted.contains("[GITHUB_TOKEN]"));
    assert!(!redacted.contains(&fake_ant));
    assert!(!redacted.contains(&fake_aws));
    assert!(!redacted.contains(&fake_gh));
}

#[test]
fn branch_filtering_pagination_and_cursor_roundtrip() {
    let sid = Uuid::new_v4();
    let gid = Uuid::new_v4();
    let spec = sample_render_spec(
        sid,
        gid,
        vec![
            RenderRecord {
                event_id: "u1".into(),
                order_time_us: 1_700_000_001_000_000,
                source_position: 10,
                event_subordinal: 0,
                role: "user".into(),
                content_text: Some("first try".into()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                thread_id: None,
                branch_kind: None,
                parent_uuid: Some("root".into()),
                raw_record_ordinal: 0,
                interaction_kind: Some("durable_user_message".into()),
                item: None,
            },
            RenderRecord {
                event_id: "u2".into(),
                order_time_us: 1_700_000_002_000_000,
                source_position: 20,
                event_subordinal: 0,
                role: "user".into(),
                content_text: Some("second try (head)".into()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                thread_id: None,
                branch_kind: None,
                parent_uuid: Some("root".into()),
                raw_record_ordinal: 1,
                interaction_kind: Some("durable_user_message".into()),
                item: None,
            },
            RenderRecord {
                event_id: "a1".into(),
                order_time_us: 1_700_000_003_000_000,
                source_position: 30,
                event_subordinal: 0,
                role: "assistant".into(),
                content_text: Some("final answer".into()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                thread_id: None,
                branch_kind: None,
                parent_uuid: Some("u2".into()),
                raw_record_ordinal: 2,
                interaction_kind: None,
                item: None,
            },
        ],
    );
    let decoded = vec![DecodedRenderObject {
        spec,
        object_hash: "c".repeat(64),
        payload_hash: "d".repeat(64),
    }];

    // head mode drops superseded u1
    let head_page = project_render_events_page(
        sid, gid, &decoded, "start", "head", None, 10, 3, 0, None, false,
    );
    assert_eq!(head_page.events.len(), 2);
    assert_eq!(head_page.events[0]["event_id"], "u2");
    assert_eq!(head_page.events[1]["event_id"], "a1");
    assert_eq!(head_page.abandoned_events, 1);

    // all mode includes u1 marked abandoned
    let all_page = project_render_events_page(
        sid, gid, &decoded, "start", "all", None, 10, 3, 0, None, false,
    );
    assert_eq!(all_page.events.len(), 3);
    assert_eq!(all_page.events[0]["branch_kind"], "abandoned");

    // Pagination with limit=1 + cursor roundtrip
    let p1 = project_render_events_page(
        sid, gid, &decoded, "start", "head", None, 1, 3, 0, None, false,
    );
    assert_eq!(p1.events.len(), 1);
    assert!(p1.has_more);
    let tok = p1.next_cursor.as_deref().unwrap();
    let parsed_cur = decode_render_detail_cursor_token(tok).expect("cursor decodes");
    assert_eq!(parsed_cur.session_id, sid);
    assert_eq!(parsed_cur.render_generation, gid);

    let p2 = project_render_events_page(
        sid,
        gid,
        &decoded,
        "start",
        "head",
        Some(&parsed_cur),
        1,
        3,
        0,
        None,
        false,
    );
    assert_eq!(p2.events.len(), 1);
    assert_eq!(p2.events[0]["event_id"], "a1");
    assert!(!p2.has_more);
}

#[test]
fn lite_projection_slices_tool_bodies_and_deduplicates_presentations() {
    let long_out = (0..30)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long_cmd = "x".repeat(500);
    let pres = project_tool_presentation(
        Some("Bash"),
        Some(&json!({"command": long_cmd})),
        Some("claude"),
    )
    .unwrap();
    let proj = json!({
        "focus_session_id": "11111111-1111-1111-1111-111111111111",
        "items": [{
            "kind": "event",
            "session_id": "11111111-1111-1111-1111-111111111111",
            "timestamp": "2026-12-01T00:00:00+00:00",
            "event": {
                "id": "e1",
                "cursor": "cur1",
                "role": "assistant",
                "tool_name": "Bash",
                "tool_input_json": {"command": long_cmd},
                "tool_output_text": long_out,
                "tool_presentation": pres,
                "timestamp": "2026-12-01T00:00:00+00:00",
            }
        }]
    });
    let lite = lite_projection(&proj);
    assert_eq!(lite["detail"], "lite");
    let ev = &lite["items"][0]["event"];
    assert_eq!(ev["tool_input_truncated"], true);
    assert_eq!(ev["tool_output_truncated"], true);
    assert!(ev["tool_output_text"]
        .as_str()
        .unwrap()
        .contains("more lines"));
    let pref = ev["tool_presentation_ref"].as_str().unwrap();
    assert!(lite["tool_presentations"].get(pref).is_some());
}

#[test]
fn export_markdown_and_json() {
    let meta =
        json!({"id": "abc", "provider": "claude", "project": "zerg", "summary_title": "Test Run"});
    let events = vec![
        json!({"role": "user", "timestamp": "2026-12-01T00:00:00Z", "content_text": "check sk-ant-12345678901234567890123456"}),
        json!({"role": "assistant", "timestamp": "2026-12-01T00:00:01Z", "content_text": "done", "tool_name": "Bash", "tool_output_text": "ok"}),
    ];
    let md = format_transcript_markdown(&meta, &events);
    assert!(md.contains("# Test Run"));
    assert!(md.contains("[ANTHROPIC_KEY]"));
    assert!(md.contains("**Tool:** `Bash`"));

    let j = format_transcript_json_export(&meta, &events);
    assert_eq!(j["event_count"], 2);
}

#[test]
fn archive_gzip_compresses_repeated_jsonl_and_preserves_raw_digest() {
    use std::io::Read;

    let rows = b"{\"role\":\"user\",\"text\":\"hello\"}\n".repeat(4096);
    for raw in [&[][..], b"{}\n", rows.as_slice()] {
        let (sha, b64) = encode_jsonl_b64_gzip(raw);
        assert_eq!(sha, sha256_hex_bytes(raw));
        if raw.len() == rows.len() {
            assert!(b64.len() < raw.len() / 2);
        }
        let gzip = BASE64_STD.decode(b64).unwrap();
        let mut restored = Vec::new();
        flate2::read::GzDecoder::new(&gzip[..])
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, raw);
    }
}

#[test]
fn project_page_items_preserves_compaction_task_notif_pending_turn_end_and_api_error() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult {
        session_id: sid.to_string(),
        generation_id: Uuid::new_v4().to_string(),
        branch_mode: "head".to_string(),
        events: vec![
            json!({
                "event_id": "e-user",
                "served_id": "e-user",
                "cursor": "c1",
                "timestamp": "2026-11-14T10:00:00Z",
                "role": "user",
                "content_text": "hello",
                "raw_locator": {"source_position": 0, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-comp",
                "served_id": "e-comp",
                "cursor": "c2",
                "timestamp": "2026-11-14T10:00:05Z",
                "role": "system",
                "content_text": "Context microcompacted",
                "interaction_kind": "compaction_boundary",
                "item": {"compaction": {"key": "mc-1", "part": "marker", "kind": "micro", "tokens_saved": 42000, "derived": []}},
                "raw_locator": {"source_position": 10, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-notif",
                "served_id": "e-notif",
                "cursor": "c3",
                "timestamp": "2026-11-14T10:00:15Z",
                "role": "system",
                "content_text": "Agent done",
                "interaction_kind": "provider_notification",
                "raw_locator": {"source_position": 20, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-asst",
                "served_id": "e-asst",
                "cursor": "c4",
                "timestamp": "2026-11-14T10:00:18Z",
                "role": "assistant",
                "content_text": "All checked.",
                "raw_locator": {"source_position": 30, "event_subordinal": 0}
            }),
        ],
        total: 4,
        has_more: false,
        next_cursor: None,
        abandoned_events: 0,
    };
    let facts = vec![
        json!({
            "kind": "step.api_error",
            "at": "2026-11-14T10:00:10Z",
            "source_epoch": "ep-1",
            "source_position": 15,
            "payload": {"error": "529 Overloaded", "retry_attempt": 1, "max_retries": 4, "retry_in_ms": 4000}
        }),
        json!({
            "kind": "delegation.task_notification",
            "at": "2026-11-14T10:00:15Z",
            "source_epoch": "ep-1",
            "source_position": 20,
            "payload": {"task_id": "a1b2c3d", "status": "completed", "summary": "Audit done", "result": "Found 0 blockers"}
        }),
        json!({
            "kind": "step.usage",
            "at": "2026-11-14T10:00:16Z",
            "source_epoch": "ep-1",
            "source_position": 35,
            "payload": {
                "input_tokens": 100,
                "cache_read_input_tokens": 900,
                "output_tokens": 20,
                "context_tokens": 1000,
                "model": "claude-opus-5-5",
                "cost_usd": 0.02
            }
        }),
        json!({
            "kind": "step.usage",
            "at": "2026-11-14T10:00:17Z",
            "source_epoch": "ep-1",
            "source_position": 36,
            "payload": {
                "input_tokens": 50,
                "cache_read_input_tokens": 1050,
                "output_tokens": 10,
                "context_tokens": 1100
            }
        }),
        json!({
            "kind": "turn.duration",
            "at": "2026-11-14T10:00:18Z",
            "source_epoch": "ep-1",
            "source_position": 40,
            "payload": {"duration_ms": 18000, "pending_background_agents": 2}
        }),
    ];
    let (items, turn_ends) = project_page_items(
        sid,
        Some("claude"),
        false,
        false,
        Some(&page),
        "tail",
        None,
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
    );
    // 4 events + 1 spliced unattached api_error notice = 5 items
    assert_eq!(items.len(), 5);
    let comp = items.iter().find(|i| i["event"]["id"] == "e-comp").unwrap();
    assert_eq!(comp["event"]["compaction"]["kind"], json!("micro"));
    assert_eq!(comp["event"]["compaction"]["tokens_saved"], json!(42000));
    assert!(comp["event"]["item"].get("compaction").is_none());

    let notif = items
        .iter()
        .find(|i| i["event"]["id"] == "e-notif")
        .unwrap();
    assert_eq!(
        notif["event"]["task_notification"]["task_id"],
        json!("a1b2c3d")
    );

    let api_err = items
        .iter()
        .find(|i| i["event"]["id"] == "api_error:15")
        .unwrap();
    assert_eq!(
        api_err["event"]["interaction_kind"],
        json!("provider_notification")
    );
    assert_eq!(api_err["event"]["api_error"]["retry_attempt"], json!(1));

    let te = turn_ends
        .get("e-asst")
        .expect("turn end anchored on e-asst");
    assert_eq!(te["duration_ms"], json!(18000));
    assert_eq!(te["pending_background_agents"], json!(2));
    assert_eq!(te["pending_background"]["summary"], json!("2 agents"));
    assert_eq!(te["usage"]["calls"], json!(2));
    assert_eq!(te["usage"]["input_tokens"], json!(150));
    assert_eq!(te["usage"]["cache_read_input_tokens"], json!(1950));
    assert_eq!(te["usage"]["output_tokens"], json!(30));
    assert_eq!(te["usage"]["context_tokens"], json!(1100));
    assert_eq!(te["usage"]["model"], json!("claude-opus-5-5"));
    assert_eq!(te["usage"]["cost_usd"], json!(0.02));
}

#[test]
fn tool_error_prefix_can_end_inside_a_utf8_character() {
    assert!(!projection::has_structured_failure(Some(
        "0123456789界 text"
    )));
    assert!(projection::has_structured_failure(Some(
        "[Tool Error] failed"
    )));
}

/// A Longhouse send's transcript row names the send's request id in the same
/// read that serves the row, so a client retires its own copy of the send on
/// that row instead of drawing the message twice until the receipt poll lands.
#[test]
fn project_page_items_stamps_linked_send_request_id_on_its_user_row() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult {
        session_id: sid.to_string(),
        generation_id: Uuid::new_v4().to_string(),
        branch_mode: "head".to_string(),
        events: vec![
            json!({
                "event_id": "e-sent",
                "served_id": "e-sent",
                "cursor": "c1",
                "timestamp": "2026-12-16T10:00:00Z",
                "role": "user",
                "content_text": "also try to remove backups",
                "raw_locator": {"source_position": 0, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-typed",
                "served_id": "e-typed",
                "cursor": "c2",
                "timestamp": "2026-12-16T10:00:05Z",
                "role": "user",
                "content_text": "typed in the terminal",
                "raw_locator": {"source_position": 10, "event_subordinal": 0}
            }),
        ],
        total: 2,
        has_more: false,
        next_cursor: None,
        abandoned_events: 0,
    };
    let receipts = vec![
        json!({"client_request_id": "req-1", "durable_event_id": "e-sent", "origin": "user", "attachments": []}),
        json!({"client_request_id": "req-unlinked", "durable_event_id": null, "origin": "user", "attachments": []}),
    ];
    let origins = input_origins_by_event(&receipts);
    assert_eq!(origins.len(), 1);
    let (items, _) = project_page_items(
        sid,
        Some("codex"),
        false,
        false,
        Some(&page),
        "tail",
        None,
        &[],
        &[],
        &[],
        None,
        &origins,
    );
    let sent = items.iter().find(|i| i["event"]["id"] == "e-sent").unwrap();
    assert_eq!(
        sent["event"]["input_origin"]["client_request_id"],
        json!("req-1")
    );
    assert_eq!(
        sent["event"]["input_origin"]["authored_via"],
        json!("longhouse")
    );
    let typed = items
        .iter()
        .find(|i| i["event"]["id"] == "e-typed")
        .unwrap();
    assert!(typed["event"]["input_origin"].is_null());
}
