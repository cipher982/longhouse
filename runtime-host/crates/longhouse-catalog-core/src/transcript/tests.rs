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
fn cursor_harness_task_delegation_is_an_agent_row_for_cursor_and_grok() {
    let input =
        json!({"description": "look around", "prompt": "find it", "subagent_type": "explore"});
    for provider in ["cursor", "grok", "Grok"] {
        let task = project_tool_presentation(Some("Task"), Some(&input), Some(provider)).unwrap();
        assert_eq!(
            task["rule_id"],
            json!("cursor:task:delegation"),
            "{provider}"
        );
        assert_eq!(task["label"], json!("Agent"), "{provider}");
    }
    let other = project_tool_presentation(Some("Task"), Some(&input), Some("claude")).unwrap();
    assert_ne!(other["rule_id"], json!("cursor:task:delegation"));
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

    // Nothing in the script names a call: the row says so, and shows no code.
    let raw = codex_exec("const rows = await query()\nconsole.log(rows)");
    assert_eq!(raw["label"], "Script");
    let raw_text = resolve_call_text(Some(&raw), &[], None);
    assert_eq!(raw_text.tool_intent.as_deref(), Some("Running a script"));
    assert_eq!(raw_text.tool_target, None);
    let done = raw_text.finished();
    assert_eq!(done.tool_intent.as_deref(), Some("Ran a script"));
}

fn codex_exec(source: &str) -> Value {
    project_tool_presentation(Some("exec"), Some(&json!(source)), Some("codex")).unwrap()
}

fn ran(command: &str, started: i64, ended: i64, process: i64) -> Value {
    json!({"kind": "tool.executed", "at": "2026-12-20T12:00:00Z", "source_position": started,
        "payload": {"command": command, "cwd": "/repo", "started_at_ms": started,
            "completed_at_ms": ended, "process_id": process.to_string()}})
}

/// Scripts as (id, start, end, source) and their served rows' call text.
fn codex_rows(
    scripts: &[(&str, i64, Option<i64>, &str)],
    facts: &[Value],
) -> Vec<(Value, CallText)> {
    let mut rows = Vec::new();
    for (id, start, end, _) in scripts {
        let row = |role, tool_name, at_ms| ScriptRow {
            role,
            tool_name,
            tool_call_id: Some(id),
            at_ms: Some(at_ms),
        };
        rows.push(row("assistant", Some("exec"), *start));
        rows.extend(end.map(|end| row("tool", None, end)));
    }
    let evidence = codex_script_evidence(rows, facts, true);
    scripts
        .iter()
        .map(|(id, _, _, source)| {
            let shown = project_recorded_tool_presentation(
                Some("exec"),
                Some(&json!(source)),
                Some("codex"),
                evidence.get(*id),
            )
            .unwrap();
            let text = resolve_call_text(Some(&shown), &[], None);
            (shown, text)
        })
        .collect()
}

#[test]
fn a_codex_script_reads_as_the_commands_codex_recorded() {
    let rows = codex_rows(
        &[
            ("one", 1_000, Some(2_000), "text(await eval(load('sh'))(sha))"),
            ("loop", 3_000, Some(4_000), "for (const c of cmds) await tools.exec_command({cmd: c})"),
            ("mixed", 5_000, Some(6_000),
             "await tools.exec_command({cmd: `git show ${sha}`}); await tools.view_image({path: '/a.png'})"),
            ("poll", 7_000, Some(8_000), "text(await eval(load('poll'))(4123))"),
            ("quiet", 9_500, Some(9_900), "text(await eval(load('poll'))(4123))"),
        ],
        &[
            // Written out of order, and one twice.
            ran("make test", 5_100, 9_000, 4123),
            ran("cd /repo && make check", 990, 1_900, 1),
            ran("ls src", 3_100, 3_200, 2),
            ran("git status", 3_300, 3_400, 3),
            ran("git status", 3_300, 3_400, 3),
            // Between two scripts: nobody's.
            ran("orphan", 4_500, 4_600, 5),
        ],
    );
    let (one, text) = &rows[0];
    assert_eq!(one["wrapper_recedes"], true);
    assert_eq!(one["tool_name"], "exec_command");
    assert_eq!(one["rule_id"], "codex:exec:ran:single-child:v1");
    assert_eq!(one["tool_input_json"]["workdir"], "/repo");
    assert_eq!(text.tool_intent.as_deref(), Some("make check"));
    assert_eq!(text.tool_target.as_deref(), Some("cd /repo && make check"));

    assert_eq!(rows[1].0["label"], "Called 2 tools");
    assert_eq!(rows[1].1.tool_target.as_deref(), Some("ls src\ngit status"));

    let mixed = rows[2].0["children"].as_array().unwrap();
    assert_eq!(mixed[0]["tool_input_json"]["cmd"], "make test");
    assert_eq!(mixed[1]["tool_name"], "view_image");

    // `make test` was still going: a wait on it. Later the number means nothing.
    assert_eq!(rows[3].0["label"], "Wait");
    assert_eq!(rows[3].0["tool_input_json"]["session_id"], 4123);
    assert_eq!(rows[4].0["label"], "Script");
}

#[test]
fn a_codex_record_wins_over_the_request_and_is_never_shown_twice() {
    let source = r"await tools.exec_command({cmd: `printf 'a\\n'`, yield_time_ms: 5}); await tools.exec_command({cmd: 'ls'})";
    let rows = codex_rows(
        &[
            ("a", 1_000, Some(2_000), source),
            ("b", 3_000, None, source),
        ],
        &[
            ran("ls", 1_200, 1_300, 1),
            ran("printf 'a\\n'", 1_100, 1_150, 2),
        ],
    );
    let children = rows[0].0["children"].as_array().unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0]["tool_input_json"]["cmd"], "printf 'a\\n'");
    assert_eq!(children[0]["tool_input_json"]["yield_time_ms"], 5);
    assert_eq!(children[1]["tool_input_json"]["cmd"], "ls");
    // Still running, nothing recorded: what the script spells out.
    assert_eq!(rows[1].0["children"].as_array().unwrap().len(), 2);
    assert_eq!(rows[1].0["rule_id"], "codex:exec:multi-child:v1");
}

#[test]
fn a_codex_page_names_each_script_by_what_ran_in_it() {
    let row = |role: &str, id: &str, second: u32| {
        json!({
            "event_id": format!("{role}-{id}"), "served_id": format!("{role}-{id}"), "cursor": "c",
            "timestamp": format!("2026-12-20T12:00:{second:02}Z"), "role": role,
            "tool_name": (role == "assistant").then_some("exec"), "tool_call_id": id,
            "tool_input_json": (role == "assistant").then_some("text(await eval(load('sh'))(c))"),
            "tool_output_text": (role == "tool").then_some("ok"),
            "raw_locator": {"source_position": second, "event_subordinal": 0}
        })
    };
    let page = RenderPageResult::whole(vec![
            row("assistant", "a", 1),
            row("tool", "a", 3),
            row("assistant", "b", 4),
            row("tool", "b", 5),
            row("assistant", "c", 6),
        ]);
    let base = 1_797_768_000_000;
    let (items, _) = project_page_items(
        Uuid::nil(),
        Some("codex"),
        false,
        false,
        Some(&page),
        &[ran("make test", base + 2_000, base + 2_900, 7)],
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    let text = |index: usize| {
        let event = &items[index]["event"];
        (event["tool_intent"].as_str(), event["tool_target"].as_str())
    };
    assert_eq!(text(0), (Some("make test"), Some("make test")));
    assert_eq!(text(2), (Some("Ran a script"), None));
    assert_eq!(text(4), (Some("Running a script"), None));
}

/// Clients draw the state they are served and settle nothing themselves.
#[test]
fn a_call_without_a_result_is_settled_once_its_session_or_run_is_over() {
    let page = RenderPageResult::whole(vec![json!({
        "event_id": "call", "served_id": "call", "cursor": "c", "timestamp": "2026-12-20T12:00:01Z",
        "role": "assistant", "tool_name": "Bash", "tool_call_id": "a", "tool_input_json": {"command": "ls"},
        "raw_locator": {"source_position": 1, "event_subordinal": 0}
    })]);
    let state = |provider: &str, closed: bool, cursor_run_ended: bool| {
        let (items, _) = project_page_items(
            Uuid::nil(), Some(provider), closed, cursor_run_ended, Some(&page), &[], &[], &[], None, &HashMap::new(),
            None,
        );
        items[0]["event"]["tool_call_state"].clone()
    };
    assert_eq!(state("claude", false, false), "running");
    assert_eq!(state("claude", true, false), "dropped");
    // Cursor writes no result for a run's last calls.
    assert_eq!(state("cursor", false, true), "completed");
    assert_eq!(state("cursor", true, true), "completed");
}

#[test]
fn an_open_codex_script_takes_no_commands_from_a_later_page() {
    let row = || ScriptRow {
        role: "assistant",
        tool_name: Some("exec"),
        tool_call_id: Some("cut"),
        at_ms: Some(1_000),
    };
    let facts = [ran("ls", 90_000, 90_100, 1)];
    assert!(codex_script_evidence([row()], &facts, false).is_empty());
    assert_eq!(
        codex_script_evidence([row()], &facts, true)["cut"]
            .ran
            .len(),
        1
    );
}

#[test]
fn codex_script_code_never_reads_as_a_command() {
    for source in [
        "await eval(load('sh'))(`git show ${sha} --stat`)",
        "await tools.exec_command({cmd: `git show ${sha}`})",
        "await tools.exec_command({cmd: command, workdir: '/repo'})",
        "await tools.exec_command({cmd})",
        "console.log(\"eval(load('sh'))('ls')\")",
    ] {
        let shown = codex_exec(source);
        assert_eq!(shown["label"], "Script", "{source}");
        assert_eq!(shown["children"], json!([]), "{source}");
        assert_eq!(resolve_call_text(Some(&shown), &[], None).tool_target, None);
    }
    // An unknown option does not hide a command that is spelled out.
    let known = codex_exec("await tools.exec_command({cmd: 'ls', yield_time_ms: wait})");
    let text = resolve_call_text(Some(&known), &[], None);
    assert_eq!(text.tool_target.as_deref(), Some("ls"));
}

#[test]
fn a_sealed_codex_agent_message_names_the_agent() {
    let sealed = format!("gAAAAAB{}", "x9_-".repeat(40));
    let intent =
        |tool: &str, input: Value| extract_derived_tool_intent(Some(tool), Some(&input), None);
    assert_eq!(
        intent(
            "spawn_agent",
            json!({"task_name": "prior_art", "message": sealed})
        )
        .as_deref(),
        Some("prior_art")
    );
    assert_eq!(
        intent(
            "send_message",
            json!({"target": "/root", "message": sealed})
        )
        .as_deref(),
        Some("/root")
    );
    assert_eq!(
        intent(
            "followup_task",
            json!({"target": "backups", "message": "Go on"})
        )
        .as_deref(),
        Some("Go on")
    );
    // Antigravity's own spelling; its result names only a raw id.
    assert_eq!(
        intent(
            "send_message",
            json!({"Recipient": "9763b980", "Message": "Two defects\nin the parser"})
        )
        .as_deref(),
        Some("Two defects")
    );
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
        sid, gid, &decoded, "head",
        PageCut { anchor: "start", cursor: None, limit: 10, context: true, ..Default::default() },
        3, 0, None,
    );
    assert_eq!(head_page.events().len(), 2);
    assert_eq!(head_page.events()[0]["event_id"], "u2");
    assert_eq!(head_page.events()[1]["event_id"], "a1");
    assert_eq!(head_page.abandoned_events, 1);

    // all mode includes u1 marked abandoned
    let all_page = project_render_events_page(
        sid, gid, &decoded, "all",
        PageCut { anchor: "start", cursor: None, limit: 10, context: true, ..Default::default() },
        3, 0, None,
    );
    assert_eq!(all_page.events().len(), 3);
    assert_eq!(all_page.events()[0]["branch_kind"], "abandoned");

    // Pagination with limit=1 + cursor roundtrip
    let p1 = project_render_events_page(
        sid, gid, &decoded, "head",
        PageCut { anchor: "start", cursor: None, limit: 1, context: true, ..Default::default() },
        3, 0, None,
    );
    assert_eq!(p1.events().len(), 1);
    assert!(p1.has_more);
    let tok = p1.next_cursor.as_deref().unwrap();
    let parsed_cur = decode_render_detail_cursor_token(tok).expect("cursor decodes");
    assert_eq!(parsed_cur.session_id, sid);
    assert_eq!(parsed_cur.render_generation, gid);

    let p2 = project_render_events_page(
        sid, gid, &decoded, "head",
        PageCut { anchor: "start", cursor: Some(&parsed_cur), limit: 1, context: true, ..Default::default() },
        3, 0, None,
    );
    assert_eq!(p2.events().len(), 1);
    assert_eq!(p2.events()[0]["event_id"], "a1");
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
    let page = RenderPageResult::whole(vec![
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
        ]);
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
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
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
fn project_page_items_names_the_background_task_a_call_became() {
    let sid = Uuid::new_v4();
    let call = |role: &str, id: &str, position: i64| {
        json!({
            "event_id": format!("{role}-{id}"),
            "served_id": format!("{role}-{id}"),
            "cursor": format!("c{position}"),
            "timestamp": "2026-12-22T10:00:00Z",
            "role": role,
            "tool_name": "Bash",
            "tool_call_id": id,
            "tool_input_json": {"command": "make bench"},
            "raw_locator": {"source_position": position, "event_subordinal": 0}
        })
    };
    let page = RenderPageResult::whole(vec![
            call("assistant", "moved", 0),
            call("tool", "moved", 10),
            call("assistant", "done", 20),
            call("tool", "done", 30),
        ]);
    let facts = [json!({
        "kind": "delegation.background",
        "at": "2026-12-22T10:00:00Z",
        "source_position": 10,
        "payload": {"task_id": "b1", "tool_name": "Bash", "tool_use_id": "moved"}
    })];
    let (items, _) = project_page_items(
        sid,
        Some("claude"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    let task = |id: &str| {
        items.iter().find(|i| i["event"]["id"] == id).unwrap()["event"]["background_task_id"]
            .clone()
    };
    assert_eq!(task("assistant-moved"), json!("b1"));
    assert!(task("tool-moved").is_null());
    assert!(task("assistant-done").is_null());
}

#[test]
fn project_page_items_stamps_linked_send_request_id_on_its_user_row() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![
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
        ]);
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
        &[],
        &[],
        &[],
        None,
        &origins,
        None,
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

#[test]
fn omp_multi_block_cursor_usage_limit_splices_after_tool_results_never_on_thinking() {
    // Reproduces a multi-block OMP Cursor usage limit: OMP wrote a single assistant JSONL line at
    // source_position=1810924 containing [thinking, toolCall, toolCall, toolCall]
    // with stopReason="error", errorStatus=429, errorId=659456, followed by 3 toolResults.
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![
            json!({
                "event_id": "e-user",
                "served_id": "e-user",
                "cursor": "c1",
                "timestamp": "2026-12-17T22:14:00Z",
                "role": "user",
                "content_text": "implement the v1 for us",
                "raw_locator": {"source_position": 1800000, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-think",
                "served_id": "e-think",
                "cursor": "c2",
                "timestamp": "2026-12-17T22:18:34.233Z",
                "role": "assistant",
                "content_text": "INVESTIGATING HATCH OUTPUT",
                "interaction_kind": "provider_reasoning",
                "raw_locator": {"source_position": 1810924, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-call-1",
                "served_id": "e-call-1",
                "cursor": "c3",
                "timestamp": "2026-12-17T22:18:34.233Z",
                "role": "assistant",
                "tool_name": "read",
                "tool_call_id": "call_1",
                "tool_input_json": {"path": "result.txt"},
                "raw_locator": {"source_position": 1810924, "event_subordinal": 1}
            }),
            json!({
                "event_id": "e-res-1",
                "served_id": "e-res-1",
                "cursor": "c4",
                "timestamp": "2026-12-17T22:18:34.254Z",
                "role": "tool",
                "tool_name": "read",
                "tool_call_id": "call_1",
                "tool_output_text": "file contents",
                "raw_locator": {"source_position": 1820000, "event_subordinal": 0}
            }),
        ]);
    let facts = vec![json!({
        "kind": "step.api_error",
        "source_position": 1810924,
        "at": "2026-12-17T22:18:34.233Z",
        "payload": {
            "error": "Cursor RESOURCE_EXHAUSTED: Unable to reach the model provider",
            "status_code": 429,
            "error_id": 659456,
            "failure_class": "quota",
            "terminal": true,
            "provider": "omp"
        }
    })];

    let (items, _) = project_page_items(
        sid,
        Some("omp"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );

    // Thinking row must NOT carry api_error.
    let think = items
        .iter()
        .find(|i| i["event"]["id"] == "e-think")
        .expect("thinking item");
    assert!(think["event"]["api_error"].is_null());

    // Error must be spliced as standalone provider_notification AFTER the tool result.
    let last = items.last().expect("last item");
    assert_eq!(last["event"]["id"], json!("api_error:1810924"));
    assert_eq!(
        last["event"]["interaction_kind"],
        json!("provider_notification")
    );
    assert_eq!(last["event"]["api_error"]["failure_class"], json!("quota"));
    assert_eq!(
        last["event"]["api_error"]["headline"],
        json!("Usage limit reached")
    );
    assert_eq!(last["event"]["api_error"]["terminal"], json!(true));
    assert!(last["event"]["api_error"]["sentence"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
}

#[test]
fn turn_1_failure_with_zero_events_still_renders_spliced_notice() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![]);
    let facts = vec![json!({
        "kind": "step.api_error",
        "source_position": null,
        "at": "2026-12-17T22:20:00Z",
        "payload": {
            "error": "401 Unauthorized: invalid API key",
            "status_code": 401,
            "terminal": true,
            "source": "runtime"
        }
    })];
    let (items, _) = project_page_items(
        sid,
        Some("claude"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0]["event"]["interaction_kind"],
        json!("provider_notification")
    );
    assert_eq!(
        items[0]["event"]["api_error"]["failure_class"],
        json!("auth")
    );
    assert!(items[0]["event"]["id"]
        .as_str()
        .unwrap()
        .starts_with("api_error:runtime:"));
}

#[test]
fn hook_runtime_failure_dedups_against_transcript_error_within_window_but_keeps_distinct_errors() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![json!({
            "event_id": "e-user",
            "served_id": "e-user",
            "cursor": "c1",
            "timestamp": "2026-12-17T22:18:00Z",
            "role": "user",
            "content_text": "hi",
            "raw_locator": {"source_position": 100, "event_subordinal": 0}
        })]);
    let facts = vec![
        // Transcript error at pos 200
        json!({
            "kind": "step.api_error",
            "source_position": 200,
            "at": "2026-12-17T22:18:34Z",
            "payload": {
                "error": "Cursor RESOURCE_EXHAUSTED: usage limit reached",
                "failure_class": "quota",
                "terminal": true
            }
        }),
        // Same failure from hook 2s later -> MUST dedup
        json!({
            "kind": "step.api_error",
            "source_position": null,
            "at": "2026-12-17T22:18:36Z",
            "payload": {
                "error": "Cursor account usage limit reached",
                "failure_class": "quota",
                "source": "hook",
                "terminal": true
            }
        }),
        // Distinct failure class 5s later -> MUST NOT dedup
        json!({
            "kind": "step.api_error",
            "source_position": null,
            "at": "2026-12-17T22:18:39Z",
            "payload": {
                "error": "401 Unauthorized: invalid API key",
                "source": "hook",
                "terminal": true
            }
        }),
    ];
    let (items, _) = project_page_items(
        sid,
        Some("omp"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    let notices: Vec<&Value> = items
        .iter()
        .filter(|i| i["event"]["interaction_kind"] == "provider_notification")
        .collect();
    assert_eq!(notices.len(), 2);
    assert_eq!(
        notices[0]["event"]["api_error"]["failure_class"],
        json!("quota")
    );
    assert_eq!(
        notices[1]["event"]["api_error"]["failure_class"],
        json!("auth")
    );
}

#[test]
fn claude_is_api_error_message_promotes_in_place_to_provider_notification_with_sleep_cutoff() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![
            json!({
                "event_id": "e-user",
                "served_id": "e-user",
                "cursor": "c1",
                "timestamp": "2026-12-17T22:00:00Z",
                "role": "user",
                "content_text": "hello",
                "raw_locator": {"source_position": 10, "event_subordinal": 0}
            }),
            json!({
                "event_id": "e-err",
                "served_id": "e-err",
                "cursor": "c2",
                "timestamp": "2026-12-17T22:05:10Z",
                "role": "assistant",
                "content_text": "API Error: Connection error.",
                "raw_locator": {"source_position": 20, "event_subordinal": 0},
                "raw_json": {"isApiErrorMessage": true}
            }),
        ]);
    let facts = vec![json!({
        "kind": "step.api_error",
        "source_position": 20,
        "at": "2026-12-17T22:05:10Z",
        "payload": {
            "error": "Connection error.",
            "terminal": true
        }
    })];
    let sleeps = vec![(
        chrono::DateTime::parse_from_rfc3339("2026-12-17T22:01:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
        chrono::DateTime::parse_from_rfc3339("2026-12-17T22:05:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    )];
    let (items, _) = project_page_items(
        sid,
        Some("claude"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &sleeps,
        Some("cinder"),
        &HashMap::new(),
        None,
    );
    let api_error_rows: Vec<&Value> = items
        .iter()
        .filter(|i| !i["event"]["api_error"].is_null())
        .collect();
    assert_eq!(api_error_rows.len(), 1);
    let err_row = &api_error_rows[0]["event"];
    assert_eq!(err_row["id"], json!("e-err"));
    assert_eq!(err_row["role"], json!("system"));
    assert_eq!(err_row["interaction_kind"], json!("provider_notification"));
    assert_eq!(
        err_row["api_error"]["failure_class"],
        json!("machine_slept")
    );
    assert_eq!(
        err_row["api_error"]["cut_off_at"],
        json!("2026-12-17T22:01:00+00:00")
    );
}

/// Claude's interrupt marker is a user row, so a walk that stopped at the first
/// user row found nothing to put the stopped turn's end on.
#[test]
fn claude_interrupt_marker_leaves_the_turn_end_on_the_stopped_turns_last_row() {
    let row = |id: &str, at: &str, role: &str, text: Value, tool: Value, position: i64| {
        json!({
            "event_id": id, "served_id": id, "cursor": id, "timestamp": at, "role": role,
            "content_text": text, "tool_name": tool,
            "raw_locator": {"source_position": position, "event_subordinal": 0}
        })
    };
    let page = RenderPageResult::whole(vec![
        row(
            "u1",
            "2026-12-25T22:11:54Z",
            "user",
            json!("run the sleeping command"),
            Value::Null,
            10,
        ),
        row(
            "t1",
            "2026-12-25T22:11:55Z",
            "assistant",
            Value::Null,
            json!("Bash"),
            20,
        ),
        row(
            "m1",
            "2026-12-25T22:11:56Z",
            "user",
            json!("[Request interrupted by user for tool use]"),
            Value::Null,
            30,
        ),
    ]);
    let facts = vec![json!({
        "kind": "turn.end", "source_position": 30, "at": "2026-12-25T22:11:56Z",
        "payload": {"outcome": "interrupted", "source": "user_interrupt"}
    })];
    let (items, _) = project_page_items(
        Uuid::new_v4(),
        Some("claude"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    let ends: Vec<(&Value, &Value)> = items
        .iter()
        .filter(|item| !item["event"]["turn_end"].is_null())
        .map(|item| (&item["event"]["id"], &item["event"]["turn_end"]["outcome"]))
        .collect();
    assert_eq!(ends, [(&json!("t1"), &json!("interrupted"))]);
}

#[test]
fn deterministic_no_reply_turn_end_flags_only_unexplained_real_turns() {
    let sid = Uuid::new_v4();
    let page = RenderPageResult::whole(vec![
            // Turn 1: real user prompt + tool call + positive turn.end -> NO assistant reply -> no_reply
            json!({
                "event_id": "u1",
                "served_id": "u1",
                "cursor": "c1",
                "timestamp": "2026-12-17T22:00:00Z",
                "role": "user",
                "content_text": "fix the bug",
                "raw_locator": {"source_position": 10, "event_subordinal": 0}
            }),
            json!({
                "event_id": "t1",
                "served_id": "t1",
                "cursor": "c2",
                "timestamp": "2026-12-17T22:00:05Z",
                "role": "tool",
                "tool_name": "read",
                "tool_call_id": "call_1",
                "tool_output_text": "ok",
                "raw_locator": {"source_position": 20, "event_subordinal": 0}
            }),
            // Turn 2: slash command /compact -> MUST NOT be no_reply
            json!({
                "event_id": "u2",
                "served_id": "u2",
                "cursor": "c3",
                "timestamp": "2026-12-17T22:01:00Z",
                "role": "user",
                "content_text": "/compact",
                "raw_locator": {"source_position": 30, "event_subordinal": 0}
            }),
            // Turn 3: interrupted by user -> MUST NOT be no_reply
            json!({
                "event_id": "u3",
                "served_id": "u3",
                "cursor": "c4",
                "timestamp": "2026-12-17T22:02:00Z",
                "role": "user",
                "content_text": "do another thing",
                "raw_locator": {"source_position": 40, "event_subordinal": 0}
            }),
            json!({
                "event_id": "u3-int",
                "served_id": "u3-int",
                "cursor": "c5",
                "timestamp": "2026-12-17T22:02:05Z",
                "role": "user",
                "content_text": "[Request interrupted by user]",
                "raw_locator": {"source_position": 45, "event_subordinal": 0}
            }),
        ]);
    let facts = vec![
        json!({"kind": "turn.end", "source_position": 25, "at": "2026-12-17T22:00:06Z", "payload": {"reason": "completed"}}),
        json!({"kind": "turn.end", "source_position": 35, "at": "2026-12-17T22:01:02Z", "payload": {"reason": "completed"}}),
        json!({"kind": "turn.end", "source_position": 48, "at": "2026-12-17T22:02:06Z", "payload": {"reason": "completed"}}),
    ];
    let (items, _) = project_page_items(
        sid,
        Some("omp"),
        false,
        false,
        Some(&page),
        &facts,
        &[],
        &[],
        None,
        &HashMap::new(),
        None,
    );
    let t1 = items.iter().find(|i| i["event"]["id"] == "t1").unwrap();
    assert_eq!(t1["event"]["turn_end"]["outcome"], json!("no_reply"));
    let u2 = items.iter().find(|i| i["event"]["id"] == "u2").unwrap();
    assert_ne!(u2["event"]["turn_end"]["outcome"], json!("no_reply"));
    let u3_int = items.iter().find(|i| i["event"]["id"] == "u3-int").unwrap();
    assert_ne!(u3_int["event"]["turn_end"]["outcome"], json!("no_reply"));
}

fn routine_test_event(id: &str, role: &str, extra: Value) -> Value {
    let mut event = json!({"id": id, "role": role, "interaction_kind": Value::Null});
    if let (Some(obj), Some(more)) = (event.as_object_mut(), extra.as_object()) {
        for (key, value) in more {
            obj.insert(key.clone(), value.clone());
        }
    }
    json!({"kind": "event", "event": event})
}

fn routine_stop_notice(id: &str, reason: &str) -> Value {
    routine_test_event(
        id,
        "system",
        json!({
            "interaction_kind": "provider_notification",
            "task_notification": {
                "task_id": "*",
                "status": "cancelled",
                "source": "antigravity_all_tasks_stopped",
                "reason": reason,
            },
        }),
    )
}

fn routine_flag(items: &[Value], id: &str) -> Option<bool> {
    items
        .iter()
        .find(|item| item["event"]["id"] == json!(id))
        .and_then(|item| item["event"]["task_notification"].get("routine"))
        .and_then(Value::as_bool)
}

#[test]
fn stop_notices_after_a_clean_turn_end_are_routine_and_others_are_not() {
    let mut items = vec![
        // Turn 1 finishes normally with nothing pending.
        routine_test_event("u1", "user", json!({})),
        routine_test_event(
            "a1",
            "assistant",
            json!({"turn_end": {"outcome": "completed", "pending_background": null}}),
        ),
        // Turn 2: the notices arrive with the next prompt: routine.
        routine_test_event("u2", "user", json!({})),
        routine_stop_notice("n2a", "user force cancellation"),
        routine_stop_notice("n2b", "server restart"),
        // Turn 2 ends with a background task still open.
        routine_test_event(
            "a2",
            "assistant",
            json!({"turn_end": {"outcome": "completed", "pending_background": {"count": 1}}}),
        ),
        routine_test_event("u3", "user", json!({})),
        routine_stop_notice("n3", "server restart"),
        // Turn 3 is cut off mid-tool, with no turn end of its own.
        routine_test_event(
            "a3",
            "assistant",
            json!({"turn_end": {"outcome": "completed"}}),
        ),
        routine_test_event("u4", "user", json!({})),
        routine_test_event("t4", "tool", json!({})),
        routine_test_event("u5", "user", json!({})),
        routine_stop_notice("n5", "user force cancellation"),
        // An interrupted turn end is never clean.
        routine_test_event(
            "a5",
            "assistant",
            json!({"turn_end": {"outcome": "interrupted"}}),
        ),
        routine_test_event("u6", "user", json!({})),
        routine_stop_notice("n6", "server restart"),
    ];
    // A notice at the top of a page has no turn before it to judge.
    let mut page_top = vec![routine_stop_notice("p0", "server restart")];

    mark_routine_stop_notices(&mut items);
    mark_routine_stop_notices(&mut page_top);

    assert_eq!(routine_flag(&items, "n2a"), Some(true));
    assert_eq!(routine_flag(&items, "n2b"), Some(true));
    assert_eq!(routine_flag(&items, "n3"), None);
    assert_eq!(routine_flag(&items, "n5"), None);
    assert_eq!(routine_flag(&items, "n6"), None);
    assert_eq!(routine_flag(&page_top, "p0"), None);
}

#[test]
fn sealed_wait_retains_count_and_resolves_a_later_task_only_notice() {
    let mut facts = vec![
        json!({"source_epoch":"e","source_position":167,"kind":"delegation.background","payload":{"task_id":"task-168","tool_use_id":"call-167","summary":"Review"}}),
        json!({"source_epoch":"e","source_position":173,"kind":"turn.pending_background","payload":{"open":{"task-168":"shell"}}}),
        json!({"source_epoch":"other","source_position":174,"kind":"delegation.task_notification","payload":{"task_id":"task-168","status":"failed"}}),
        json!({"source_epoch":"e","source_position":174,"kind":"delegation.task_notification","payload":{"task_id":"task-168","tool_use_id":"different","status":"failed"}}),
    ];
    let details = |facts: &[Value]| {
        projection::sealed_pending_by_position(facts)[&(Some("e".to_owned()), Some(173))].clone()
    };
    assert_eq!(details(&facts).1, ["Review · No outcome recorded"]);
    let done = json!({"source_epoch":"e","source_position":175,"kind":"delegation.task_notification","payload":{"task_id":"task-168","status":"completed"}});
    facts.extend([done.clone(), done]);
    facts.reverse();
    assert_eq!(details(&facts).0["shell"], 1);
    assert_eq!(details(&facts).1, ["Completed · Review"]);
    facts.push(json!({"source_epoch":"e","source_position":198,"kind":"delegation.background","payload":{"task_id":"task-168","tool_use_id":"new-call"}}));
    assert_eq!(details(&facts).1, ["Completed · Review"]);
    facts.push(json!({"source_epoch":"e","source_position":199,"kind":"turn.pending_background","payload":{"open":{"task-168":"shell"}}}));
    let second = |facts: &[Value]| {
        projection::sealed_pending_by_position(facts)[&(Some("e".to_owned()), Some(199))]
            .1
            .clone()
    };
    assert_eq!(second(&facts), ["task-168 · No outcome recorded"]);
    facts.push(json!({"source_epoch":"e","source_position":200,"kind":"delegation.task_notification","payload":{"task_id":"*","status":"stopped"}}));
    assert_eq!(second(&facts), ["Stopped · task-168"]);
    facts.retain(|fact| fact["source_position"] != 167 && fact["source_position"] != 174);
    assert_eq!(details(&facts).1, ["Completed · task-168"]);
}

/// A small repeatable generator: the test names the seed that failed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
    fn one_in(&mut self, sides: usize) -> bool {
        self.roll(sides) == 0
    }
}

/// A session with everything that puts a row between transcript rows or draws
/// one row from another: calls whose results come late (after a steer, at the
/// session's end, or never), errors, sleeps, turn ends with usage, turns with
/// no end, stop notices, queued and anchored inputs, rows that share a time.
struct RandomSession {
    objects: Vec<DecodedRenderObject>,
    facts: Vec<Value>,
    sleeps: Vec<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
    inputs: Vec<InputRow>,
    anchors: Vec<Value>,
}

const BASE_US: i64 = 1_797_000_000_000_000;

fn at_us(us: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_micros(us).unwrap()
}

fn random_session(dice: &mut Dice, sid: Uuid, provider: &str) -> RandomSession {
    let epoch = Uuid::from_u128(7);
    let mut records: Vec<RenderRecord> = Vec::new();
    let mut facts: Vec<Value> = Vec::new();
    let mut sleeps = Vec::new();
    let mut now = BASE_US;
    let mut pending: Vec<String> = Vec::new();
    let mut position = 0_i64;
    let push = |records: &mut Vec<RenderRecord>, now: i64, position: &mut i64, role: &str, text: Option<&str>, call: Option<&str>, kind: Option<&str>, item: Option<Value>| {
        *position += 10;
        records.push(RenderRecord {
            event_id: format!("e{position}"),
            order_time_us: now,
            source_position: *position as u64,
            event_subordinal: 0,
            role: role.into(),
            content_text: text.map(Into::into),
            tool_name: call.map(|_| "exec".into()),
            tool_input_json: call.filter(|_| role == "assistant").map(|c| json!(format!("run({c})"))),
            tool_output_text: call.filter(|_| role == "tool").map(|_| "ok".into()),
            tool_call_id: call.map(Into::into),
            thread_id: None,
            branch_kind: None,
            parent_uuid: None,
            raw_record_ordinal: 0,
            interaction_kind: kind.map(Into::into),
            item,
        });
    };
    let turns = dice.roll(7);
    for turn in 0..turns {
        now += 1_000_000 * (1 + dice.roll(900) as i64);
        push(&mut records, now, &mut position, "user", Some("do it"), None, None, None);
        for step in 0..dice.roll(9) {
            now += if dice.one_in(6) { 0 } else { 1_000_000 * (1 + dice.roll(40) as i64) };
            match dice.roll(11) {
                0..=3 => {
                    let id = format!("call-{turn}-{step}");
                    push(&mut records, now, &mut position, "assistant", None, Some(&id), None, None);
                    facts.push(json!({"kind": "tool.executed", "source_position": position, "at": at_us(now).to_rfc3339(),
                        "payload": {"command": format!("cmd {id}"), "started_at_ms": now / 1000 + 100,
                                    "completed_at_ms": now / 1000 + 200 + dice.roll(60_000) as i64, "process_id": position}}));
                    if dice.one_in(4) {
                        pending.push(id);
                    } else {
                        now += 500_000;
                        let outcome = dice.one_in(4).then(|| json!({"outcome": "failed"}));
                        push(&mut records, now, &mut position, "tool", None, Some(&id), None, outcome);
                    }
                }
                4 | 5 => push(&mut records, now, &mut position, "assistant", Some("words"), None, None, None),
                6 => push(&mut records, now, &mut position, "assistant", Some("hm"), None, Some("provider_reasoning"), None),
                7 => {
                    let at = now + 200_000;
                    let source = dice.one_in(2).then_some(position);
                    facts.push(json!({"kind": "step.api_error", "source_position": source, "at": at_us(at).to_rfc3339(),
                        "payload": {"error": format!("Connection error {position}."), "retry_attempt": 1, "max_retries": 10}}));
                }
                8 => {
                    let slept = now + 300_000;
                    now = slept + 1_000_000 * (20 + dice.roll(400) as i64);
                    sleeps.push((at_us(slept), at_us(now)));
                }
                9 => {
                    // A steer read mid-turn, with calls still out.
                    push(&mut records, now, &mut position, "user", Some("also this"), None, None, None);
                }
                _ => {
                    push(&mut records, now, &mut position, "user", Some("All tasks stopped"), None, Some("provider_notification"), None);
                    facts.push(json!({"kind": "delegation.task_notification", "source_position": position, "at": at_us(now).to_rfc3339(),
                        "payload": {"source": "antigravity_all_tasks_stopped"}}));
                }
            }
            facts.push(json!({"kind": "step.usage", "source_position": position, "at": at_us(now).to_rfc3339(),
                "payload": {"input_tokens": 1, "output_tokens": 10, "model": "m"}}));
        }
        if !dice.one_in(3) {
            for id in std::mem::take(&mut pending) {
                now += 100_000;
                push(&mut records, now, &mut position, "tool", None, Some(&id), None, None);
            }
        }
        if !dice.one_in(3) {
            now += 100_000;
            facts.push(json!({"kind": "turn.duration", "source_position": position, "at": at_us(now).to_rfc3339(),
                "payload": {"duration_ms": 1000 + turn}}));
        }
    }
    let mut anchors = Vec::new();
    let mut receipts = Vec::new();
    for n in 0..dice.roll(4) {
        let queued = dice.one_in(3);
        let key = match dice.roll(records.len() + 2) {
            0 => Value::Null,
            at if at > records.len() => json!(ANCHOR_AFTER_ALL),
            at => {
                let row = &records[at - 1];
                json!([row.order_time_us, "cinder", provider, "/tmp/session.jsonl", epoch.to_string(), row.source_position, 0])
            }
        };
        receipts.push(json!({"client_request_id": format!("send-{n}"), "origin": "user", "intent": "auto",
            "status": if queued { "queued" } else { "delivered" }, "text": "hi",
            "created_at": format!("2026-12-16T21:04:0{n}Z")}));
        if !queued {
            anchors.push(key);
        }
    }
    let mut objects = Vec::new();
    while !records.is_empty() {
        let rest = records.split_off((1 + dice.roll(3)).min(records.len()));
        let mut spec = sample_render_spec(sid, Uuid::nil(), std::mem::replace(&mut records, rest));
        spec.provider = provider.to_string();
        spec.source_epoch = epoch;
        objects.push(DecodedRenderObject {
            spec,
            object_hash: format!("{:064}", objects.len()),
            payload_hash: "d".repeat(64),
        });
    }
    RandomSession { objects, facts, sleeps, inputs: input_rows(&receipts), anchors }
}

impl RandomSession {
    fn page(&self, sid: Uuid, provider: &str, anchor: &str, cursor: Option<&str>, limit: usize) -> (Vec<Value>, Option<String>) {
        let cursor = cursor.map(|token| decode_render_detail_cursor_token(token).unwrap());
        let page = project_render_events_page(
            sid,
            Uuid::nil(),
            &self.objects,
            "head",
            PageCut { anchor, cursor: cursor.as_ref(), limit, context: true, ..Default::default() },
            0,
            0,
            None,
        );
        let (items, _) = project_page_items(sid, Some(provider), false, false, Some(&page), &self.facts, &[], &self.sleeps, Some("cinder"), &HashMap::new(), None);
        let items = splice_input_rows(items, &self.inputs, &self.anchors, &sid.to_string(), page.reaches_oldest, page.reaches_newest);
        (cut_page_items(items, &page), page.next_cursor)
    }
}

/// However a session is paged, the pages laid end to end are the session read
/// whole: every row once, in the same place, showing the same thing. The
/// clients hold whatever pages they happened to read, so any difference here is
/// a chat that changes with how it was scrolled. On 2026-12-24 pages disagreed
/// on 33 of 37 dogfood sessions (finished calls served as running), and a read
/// after a row opened with the session's old sleeps and errors.
///
/// `TRANSCRIPT_SEEDS=5000` reads more random sessions than the default.
#[test]
fn every_way_of_paging_reads_the_same_transcript() {
    for_random_sessions(500, paging_reads_the_same);
}

fn for_random_sessions(seeds: u64, check: fn(u64)) {
    let seeds: u64 = std::env::var("TRANSCRIPT_SEEDS").ok().and_then(|n| n.parse().ok()).unwrap_or(seeds);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8)) as u64;
    std::thread::scope(|scope| {
        for first in 1..=threads {
            scope.spawn(move || (first..=seeds).step_by(threads as usize).for_each(check));
        }
    });
}

fn paging_reads_the_same(seed: u64) {
    let sid = Uuid::from_u128(1);
    let show = |items: &[Value]| -> Vec<String> { items.iter().map(Value::to_string).collect() };
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..8 {
        dice.roll(2);
    }
    let provider = ["claude", "codex"][dice.roll(2)];
    let session = random_session(&mut dice, sid, provider);
    let (whole, _) = session.page(sid, provider, "tail", None, 10_000);
    let whole = show(&whole);
    for anchor in ["tail", "start"] {
        for limit in [1, 2, 3, 5, 8, 13] {
            let mut pages: Vec<Vec<String>> = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let (items, next) = session.page(sid, provider, anchor, cursor.as_deref(), limit);
                pages.push(show(&items));
                let Some(next) = next else { break };
                cursor = Some(next);
            }
            if anchor == "tail" {
                pages.reverse();
            }
            let read = pages.concat();
            if read != whole {
                let at = read.iter().zip(&whole).position(|(a, b)| a != b).unwrap_or(read.len().min(whole.len()));
                let ids = |rows: &[String]| -> Vec<String> {
                    rows.iter()
                        .map(|row| {
                            let row: Value = serde_json::from_str(row).unwrap();
                            row["event"]["id"].as_str().or(row["input"]["client_request_id"].as_str()).unwrap().to_string()
                        })
                        .collect()
                };
                panic!(
                    "whole ids {:?}\n page ids {:?}\n seed {seed}, {provider}, {anchor} by {limit}: item {at} of {} (whole {})\n paged {:?}\n whole {:?}",
                    ids(&whole), pages.iter().map(|page| ids(page)).collect::<Vec<_>>(), read.len(), whole.len(), read.get(at), whole.get(at)
                );
            }
        }
    }
}

/// A client's window is the end of the whole read, wherever it starts and
/// however few objects were loaded to answer it.
#[test]
fn every_window_is_the_end_of_the_whole_transcript() {
    for_random_sessions(150, windows_end_the_transcript);
}

fn windows_end_the_transcript(seed: u64) {
    let sid = Uuid::from_u128(1);
    let show = |items: &[Value]| -> Vec<String> { items.iter().map(Value::to_string).collect() };
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..8 {
        dice.roll(2);
    }
    let provider = ["claude", "codex"][dice.roll(2)];
    let session = random_session(&mut dice, sid, provider);
    let (whole, _) = session.page(sid, provider, "tail", None, 10_000);
    let place = |row: &Value| row.pointer("/event/cursor").and_then(Value::as_str).map(str::to_owned);
    let starts: Vec<String> = whole.iter().filter_map(place).collect();
    let last_key = |object: &DecodedRenderObject| object.spec.records.iter().map(|rec| render_record_order_key(&object.spec, rec)).max().unwrap();
    let mut newest = session.objects.clone();
    newest.sort_by_key(|object| std::cmp::Reverse(last_key(object)));
    for (at, start) in starts.iter().enumerate() {
        let from = decode_render_detail_cursor_token(start).unwrap().order_key();
        for (from, limit, reach, wanted) in [
            (Some(&from), 0, None, at),
            (Some(&from), 3, None, at.saturating_sub(3)),
            (None, starts.len() - at, None, at),
        ] {
            let mut count = 1;
            let page = loop {
                let unloaded = count < newest.len();
                let edge = unloaded.then(|| last_key(&newest[count - 1]));
                let page = project_render_events_page(sid, Uuid::nil(), &newest[..count], "head", PageCut {
                    anchor: "tail", limit, older_unloaded: unloaded, context: true, from, reach, incomplete_to: edge.as_ref(), ..Default::default()
                }, 0, 0, None);
                if !page.wants_older {
                    break page;
                }
                count += 1;
            };
            let (items, _) = project_page_items(sid, Some(provider), false, false, Some(&page), &session.facts, &[], &session.sleeps, Some("cinder"), &HashMap::new(), None);
            let items = splice_input_rows(items, &session.inputs, &session.anchors, &sid.to_string(), page.reaches_oldest, page.reaches_newest);
            let items = cut_page_items(items, &page);
            assert_eq!(page.events()[0]["cursor"], starts[wanted], "seed {seed}: start {at}, limit {limit}");
            let first = if wanted == 0 { 0 } else { whole.iter().position(|row| place(row).as_ref() == Some(&starts[wanted])).unwrap() };
            assert_eq!(show(&items), show(&whole[first..]), "seed {seed}: start {at}, limit {limit}, {count} of {} objects", newest.len());
            assert_eq!(page.has_more, wanted > 0);
        }
    }
}

/// A forward page whose last row is also the last row read cannot say what
/// follows it: the input standing after that row opens the next page.
#[test]
fn a_forward_page_that_ends_where_its_reads_ended_leaves_what_follows_to_the_next() {
    let row = |id: &str, at: i64| {
        let mut row = json!({"event_id": id, "id": id, "role": "assistant", "content_text": id, "timestamp": at_us(at).to_rfc3339()});
        row["cursor"] = json!(id);
        row
    };
    let mut page = RenderPageResult::whole(vec![row("a", BASE_US), row("b", BASE_US + 1_000_000)]);
    page.reads_forward = true;
    let input = json!({"kind": "input", "timestamp": at_us(BASE_US + 2_000_000).to_rfc3339(), "input": {"client_request_id": "send"}});
    let items: Vec<Value> = page.loaded.iter().map(|event| json!({"kind": "event", "event": event})).chain([input]).collect();
    assert_eq!(cut_page_items(items.clone(), &page).len(), 3);
    page.reaches_newest = false;
    assert_eq!(cut_page_items(items, &page).len(), 2);
}

/// Source positions start over in a new source file, so a usage record from
/// the file before it still belongs to the next turn to end.
#[test]
fn usage_before_a_source_restart_belongs_to_the_next_turn_end() {
    let event = |id: &str, role: &str, at: i64| json!({"event_id": id, "id": id, "role": role, "content_text": id, "timestamp": at_us(BASE_US + at * 1_000_000).to_rfc3339()});
    let fact = |kind: &str, epoch: &str, position: i64, at: i64, payload: Value| json!({"kind": kind, "source_epoch": epoch, "source_position": position, "at": at_us(BASE_US + at * 1_000_000).to_rfc3339(), "payload": payload});
    let events = [event("ask", "user", 0), event("reply", "assistant", 1), event("ask again", "user", 10), event("last", "assistant", 11)];
    let facts = [
        fact("step.usage", "old", 900, 2, json!({"input_tokens": 5, "output_tokens": 7, "model": "m"})),
        fact("turn.duration", "new", 20, 3, json!({"duration_ms": 1})),
        fact("turn.duration", "new", 950, 12, json!({"duration_ms": 1})),
    ];
    let ends = project_turn_ends_by_event(&facts, &events, true, Some("claude"));
    assert_eq!(ends["reply"]["usage"]["calls"], 1);
    assert!(ends["last"]["usage"].is_null());
}

/// One OMP turn on a model that runs its tools inside one long reply, whose
/// stream dropped and was retried (2026-12-28). `later` rows follow the drop.
fn dropped_reply(later: Vec<Value>) -> (RenderPageResult, Vec<Value>) {
    let row = |id: &str, pos: i64, at: &str, role: &str, extra: Value| {
        let mut row = json!({
            "event_id": id, "served_id": id, "cursor": id, "role": role,
            "timestamp": format!("2026-12-28T20:{at}Z"),
            "raw_locator": {"source_position": pos, "event_subordinal": 0},
        });
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        row
    };
    let start = |id: &str, pos: i64, at: &str| {
        row(id, pos, at, "assistant", json!({
            "tool_name": "bash", "tool_call_id": id, "tool_input_json": {"command": "make"},
            "item": {"kind": "tool_start"},
        }))
    };
    let mut rows = vec![
        row("ask", 10, "00:00", "user", json!({"content_text": "build it"})),
        row("said", 20, "01:00", "assistant", json!({"content_text": "Building."})),
        start("old-1", 30, "39:50"),
        start("old-2", 40, "39:55"),
        start("fresh", 50, "44:59"),
    ];
    rows.extend(later);
    let facts = vec![
        json!({"kind": "step.api_error", "source_epoch": "e", "source_position": 20,
               "at": "2026-12-28T20:39:42Z",
               // As the Pi and OMP parser writes it: it cannot see the retry, so it says terminal.
               "payload": {"stop_reason": "error", "error": "stream closed", "terminal": true}}),
        json!({"kind": "turn.end", "source_epoch": "e", "source_position": 20,
               "at": "2026-12-28T20:39:42Z", "payload": {"outcome": "error"}}),
    ];
    (RenderPageResult::whole(rows), facts)
}

fn project_dropped(
    (page, facts): &(RenderPageResult, Vec<Value>),
    live: Option<&LiveRows>,
) -> HashMap<String, Value> {
    let (items, ends) = project_page_items(
        Uuid::nil(), Some("omp"), false, false, Some(page), facts, &[], &[], None,
        &HashMap::new(), live,
    );
    let mut rows: HashMap<String, Value> = items
        .into_iter()
        .map(|item| (item["event"]["id"].as_str().unwrap().to_string(), item["event"].clone()))
        .collect();
    rows.insert("ends".into(), json!(ends));
    rows
}

fn live_rows(open: Option<&[&str]>, retrying: bool) -> LiveRows {
    LiveRows {
        open_calls: open.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
        retrying,
        observed_at: "2026-12-28T20:45:00Z".parse().unwrap(),
    }
}

#[test]
fn a_call_runs_only_while_the_engine_says_so_and_a_call_it_has_not_seen_keeps_its_row() {
    let turn = dropped_reply(vec![]);
    let states = |live: Option<&LiveRows>| {
        let rows = project_dropped(&turn, live);
        ["old-1", "old-2", "fresh"].map(|id| rows[id]["tool_call_state"].as_str().unwrap().to_string())
    };
    // The transcript alone cannot tell: this is the "+8 more running" page.
    assert_eq!(states(None), ["running", "running", "running"]);
    assert_eq!(states(Some(&live_rows(None, false))), ["running", "running", "running"]);
    // "fresh" started a second before the engine looked.
    assert_eq!(states(Some(&live_rows(Some(&["old-2"]), false))), ["completed", "running", "running"]);
}

#[test]
fn a_call_the_engine_says_is_open_runs_although_the_agent_spoke_after_it() {
    let mut spoke = dropped_reply(vec![]);
    let mut rows = spoke.0.loaded.to_vec();
    rows.push(json!({"event_id": "note", "served_id": "note", "cursor": "note", "role": "assistant",
        "timestamp": "2026-12-28T20:44:59.5Z", "content_text": "Still waiting.",
        "raw_locator": {"source_position": 60, "event_subordinal": 0}}));
    spoke.0 = RenderPageResult::whole(rows);
    assert_eq!(project_dropped(&spoke, None)["old-1"]["tool_call_state"], "completed");
    let live = live_rows(Some(&["old-1"]), false);
    assert_eq!(project_dropped(&spoke, Some(&live))["old-1"]["tool_call_state"], "running");
}

#[test]
fn an_error_the_provider_got_past_is_not_the_end_of_the_turn() {
    let turn = dropped_reply(vec![]);
    // Tool rows after the drop: the agent went on with nobody asking.
    let rows = project_dropped(&turn, None);
    let error = &rows["api_error:20"]["api_error"];
    assert_eq!((&error["terminal"], &error["headline"]), (&json!(false), &json!("Reconnected")));
    assert_eq!(rows["ends"], json!({}), "the failed attempt ended no turn");
}

#[test]
fn an_error_with_nothing_after_it_ends_the_turn_unless_the_engine_reports_a_retry() {
    let (page, facts) = dropped_reply(vec![]);
    let stopped = (RenderPageResult::whole(page.loaded[..2].to_vec()), facts);
    let rows = project_dropped(&stopped, None);
    assert_eq!(rows["api_error:20"]["api_error"]["terminal"], true);
    assert_eq!(rows["ends"]["said"]["outcome"], "error");

    let rows = project_dropped(&stopped, Some(&live_rows(Some(&[]), true)));
    assert_eq!(rows["api_error:20"]["api_error"]["terminal"], false);
    assert_eq!(rows["api_error:20"]["api_error"]["headline"], "Reconnecting");
    assert_eq!(rows["ends"], json!({}));

    // The user asked again: that work is theirs, not a recovery.
    let mut asked = stopped.0.loaded.to_vec();
    for (id, pos, role) in [("again", 60, "user"), ("reply", 70, "assistant")] {
        asked.push(json!({"event_id": id, "served_id": id, "cursor": id, "role": role,
            "timestamp": format!("2026-12-28T20:5{}:00Z", pos / 10 - 5), "content_text": id,
            "raw_locator": {"source_position": pos, "event_subordinal": 0}}));
    }
    let rows = project_dropped(&(RenderPageResult::whole(asked), stopped.1), None);
    assert_eq!(rows["api_error:20"]["api_error"]["terminal"], true);
}

/// A background job can finish while the reply that started it is still open.
/// Its output must not take the announced call's place: only the complete call,
/// written when the reply ends, does (2026-12-31).
#[test]
fn a_job_that_finishes_inside_an_open_reply_keeps_its_announced_call() {
    let (sid, gid) = (Uuid::new_v4(), Uuid::new_v4());
    let record = |id: &str, position: u32, role: &str, item: Option<Value>| RenderRecord {
        event_id: id.into(),
        order_time_us: BASE_US + i64::from(position),
        source_position: position.into(),
        event_subordinal: 0,
        role: role.into(),
        content_text: None,
        tool_name: Some("bash".into()),
        tool_input_json: None,
        tool_output_text: (role == "tool").then(|| id.into()),
        tool_call_id: Some("c1".into()),
        thread_id: None,
        branch_kind: None,
        parent_uuid: None,
        raw_record_ordinal: position,
        interaction_kind: None,
        item,
    };
    let served = |records: Vec<RenderRecord>| {
        let decoded = [DecodedRenderObject {
            spec: sample_render_spec(sid, gid, records),
            object_hash: "c".repeat(64),
            payload_hash: "d".repeat(64),
        }];
        project_render_events_page(
            sid, gid, &decoded, "head",
            PageCut { anchor: "tail", limit: 10, context: true, ..Default::default() },
            4, 0, None,
        )
        .events()
        .iter()
        .map(|event| event["event_id"].as_str().unwrap().to_string())
        .collect::<Vec<_>>()
    };
    let start = || record("start", 10, "assistant", Some(json!({"kind": "tool_start"})));
    let finished = || record("finished", 20, "tool", None);
    assert_eq!(served(vec![start(), finished()]), ["start", "finished"]);
    let call = record("call", 30, "assistant", None);
    let moved = record("moved", 40, "tool", None);
    assert_eq!(served(vec![start(), finished(), call, moved]), ["finished", "call", "moved"]);
}
