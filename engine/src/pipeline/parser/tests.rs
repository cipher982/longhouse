use super::antigravity::antigravity_user_text;
use super::codex::{
    CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE, CODEX_TURN_INTERRUPTED_RAW_TYPE,
    CODEX_TURN_INTERRUPTED_TEXT,
};
use super::content::{EMPTY_TOOL_RESULT_PLACEHOLDER, MAX_PROVIDER_FACT_PAYLOAD_CHARS};
use super::io::LARGE_FILE_THRESHOLD;
use super::pi_omp::strip_omp_image_file_tags;
use super::*;
use crate::pipeline::items::{Phase, Visibility};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;

fn make_jsonl_file(dir: &Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    for line in lines {
        writeln!(f, "{}", line).unwrap();
    }
    path
}

#[test]
fn test_parse_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello world"},"cwd":"/home/user/project","gitBranch":"main"}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Hello world")
    );
    assert_eq!(result.metadata.cwd.as_deref(), Some("/home/user/project"));
    assert_eq!(result.metadata.git_branch.as_deref(), Some("main"));
    assert_eq!(result.metadata.project.as_deref(), Some("project"));
}

#[test]
fn test_claude_meta_and_compact_rows_are_system_but_channel_stays_user() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "claude-meta.jsonl",
        &[
            r#"{"type":"user","uuid":"meta-1","isMeta":true,"message":{"role":"user","content":"Continue from the summary."}}"#,
            r#"{"type":"user","uuid":"compact-1","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued from a summary."}}"#,
            r#"{"type":"user","uuid":"channel-1","isMeta":true,"origin":{"kind":"channel"},"message":{"role":"user","content":"A real channel message."}}"#,
            r#"{"type":"user","uuid":"command-1","isMeta":true,"message":{"role":"user","content":"<command-name>/effort</command-name>"}}"#,
            r#"{"type":"user","uuid":"prompt-1","message":{"role":"user","content":"Build the feature."}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 5);
    let meta = result
        .events
        .iter()
        .find(|event| event.content_text.as_deref() == Some("Continue from the summary."))
        .unwrap();
    assert_eq!(meta.role, Role::System);
    assert_eq!(meta.raw_type, "claude_meta");
    let compact = result
        .events
        .iter()
        .find(|event| {
            event.content_text.as_deref() == Some("This session is being continued from a summary.")
        })
        .unwrap();
    assert_eq!(compact.role, Role::System);
    assert_eq!(compact.raw_type, "claude_compact_summary");
    assert!(result.events.iter().any(|event| {
        event.role == Role::User && event.content_text.as_deref() == Some("A real channel message.")
    }));
    assert!(result.events.iter().any(|event| {
        event.role == Role::User
            && event.content_text.as_deref() == Some("<command-name>/effort</command-name>")
    }));
    assert!(result.events.iter().any(|event| {
        event.role == Role::User && event.content_text.as_deref() == Some("Build the feature.")
    }));
}

#[test]
fn claude_orphan_task_summary_is_calm_and_keeps_the_raw_line() {
    let dir = tempfile::tempdir().unwrap();
    let content = r#"<task-notification>
<task-id>task-a</task-id>
<task-id>task-b</task-id>
<task-id>__orphan_summary__:shell</task-id>
<status>stopped</status>
<summary>2 background shell command tasks didn't finish before the previous session ended. Task ids: task-a, task-b.</summary>
<note>No completion record was found in the previous session. The tasks might still be running.</note>
</task-notification>"#;
    let raw_line = json!({
        "parentUuid": "parent-placeholder",
        "isSidechain": false,
        "promptId": "prompt-placeholder",
        "type": "user",
        "message": {
            "role": "user",
            "content": content
        },
        "uuid": "orphan-notification",
        "timestamp": "2026-10-06T15:41:42.052Z",
        "origin": {
            "kind": "task-notification"
        },
        "promptSource": "system",
        "queueSkipAttachments": true,
        "queueTranscriptOnly": true,
        "userType": "external",
        "entrypoint": "sdk-cli",
        "cwd": "/Users/example",
        "sessionId": "session-placeholder",
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "claude-orphan-summary.jsonl",
        &[raw_line.as_str()],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    let event = &result.events[0];
    assert_eq!(event.role, Role::System);
    assert_eq!(
        event.content_text.as_deref(),
        Some("Background tasks from the previous run were no longer running: task-a, task-b")
    );
    assert_eq!(event.raw_type, "claude_task_notification");
    assert_eq!(event.raw_line.as_deref(), Some(raw_line.as_str()));
    // Each task the notice marked stopped is its own end; the scan marker is not a task.
    let ends: Vec<(String, String)> = result
        .provider_facts
        .iter()
        .filter(|f| f.kind == "delegation.task_notification")
        .flat_map(|f| {
            let mut entries = vec![f.payload.clone()];
            if let Some(extra) = f.payload.get("additional_items").and_then(Value::as_array) {
                entries.extend(extra.iter().cloned());
            }
            entries
        })
        .map(|e| {
            (
                e["task_id"].as_str().unwrap().to_string(),
                e["status"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        ends,
        vec![
            ("task-a".to_string(), "stopped".to_string()),
            ("task-b".to_string(), "stopped".to_string()),
        ]
    );
}

#[test]
fn claude_background_work_starts_and_task_stop_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let result_line = |uuid: &str, call: &str, result: Value| {
        json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": "2026-12-10T12:00:00.000Z",
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call, "content": "ok"}]},
            "toolUseResult": result,
        })
        .to_string()
    };
    let shell = result_line(
        "u1",
        "toolu_shell",
        json!({"stdout": "", "stderr": "", "interrupted": false, "backgroundTaskId": "b7yd22m0l"}),
    );
    let agent = result_line(
        "u2",
        "toolu_agent",
        json!({"isAsync": true, "status": "async_launched", "agentId": "a3d88a73f7c940152", "description": "Review the branch"}),
    );
    let foreground = result_line(
        "u3",
        "toolu_fg",
        json!({"stdout": "done", "stderr": "", "interrupted": false}),
    );
    let stop = result_line(
        "u4",
        "toolu_stop",
        json!({"message": "Successfully stopped task: b7yd22m0l (make dev)", "task_id": "b7yd22m0l", "task_type": "local_bash", "command": "make dev"}),
    );
    let path = make_jsonl_file(
        dir.path(),
        "claude-background-work.jsonl",
        &[
            shell.as_str(),
            agent.as_str(),
            foreground.as_str(),
            stop.as_str(),
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    let starts: Vec<&Value> = result
        .provider_facts
        .iter()
        .filter(|f| f.kind == "delegation.background")
        .map(|f| &f.payload)
        .collect();
    assert_eq!(
        starts,
        vec![
            &json!({"task_id": "b7yd22m0l", "tool_name": "Bash", "tool_use_id": "toolu_shell"}),
            &json!({"task_id": "a3d88a73f7c940152", "tool_name": "Agent", "tool_use_id": "toolu_agent", "summary": "Review the branch"}),
        ]
    );
    let ends: Vec<&Value> = result
        .provider_facts
        .iter()
        .filter(|f| f.kind == "delegation.task_notification")
        .map(|f| &f.payload)
        .collect();
    assert_eq!(
        ends,
        vec![&json!({"task_id": "b7yd22m0l", "status": "stopped", "source": "claude_task_stop"})]
    );
}

#[test]
fn test_claude_task_notification_after_a_preamble_is_kept() {
    // Shape from a Claude Code 2.1 subagent transcript: the harness puts a
    // preamble before the block, and a Monitor event has no status. Both
    // rows were dropped when the block had to open the content.
    let dir = tempfile::tempdir().unwrap();
    let preamble = "[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user.\n\n";
    let line = |uuid: &str, content: String| {
        json!({
            "type": "user",
            "isMeta": true,
            "isSidechain": true,
            "uuid": uuid,
            "timestamp": "2026-11-15T16:03:19.295Z",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "message": {"role": "user", "content": content},
        })
        .to_string()
    };
    let monitor = line(
        "monitor-event",
        format!("{preamble}<task-notification>\n<task-id>b6fssj8uy</task-id>\n<summary>Monitor event: \"first tick\"</summary>\n<event>tick 0 ok</event>\n</task-notification>"),
    );
    let unclosed = line(
        "unclosed",
        format!("{preamble}<task-notification>\n<task-id>x</task-id>"),
    );
    let path = make_jsonl_file(
        dir.path(),
        "claude-preamble-notification.jsonl",
        &[monitor.as_str(), unclosed.as_str()],
    );

    let result = parse_session_file(&path, 0).unwrap();
    let rows: Vec<(&str, &str)> = result
        .events
        .iter()
        .map(|event| (event.uuid.as_str(), event.raw_type.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("monitor-event", "claude_task_notification"),
            ("unclosed", "claude_meta")
        ]
    );
    assert!(result.events[0]
        .content_text
        .as_deref()
        .is_some_and(|text| text.contains("first tick") && !text.contains("SYSTEM NOTIFICATION")));
}

#[test]
fn test_claude_task_notification_decodes_xml_entities_subagent_tokens_and_interim_flag() {
    let dir = tempfile::tempdir().unwrap();
    let shell_line = json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": "2026-12-06T21:38:14.694Z",
        "sessionId": "e8cd76c4-c24d-41b6-83a9-488479a6e2d9",
        "content": "<task-notification>\n<task-id>buya3knly</task-id>\n<tool-use-id>toolu_01UKrUnNsxEXDkDoeQGSxqMY</tool-use-id>\n<status>completed</status>\n<summary>Background command \"[ &quot;$s&quot; = ok ] &amp;&amp; echo &lt;done&gt; &amp;amp; &unknown; &#38; &#x26;\" completed (exit code 0)</summary>\n</task-notification>",
    })
    .to_string();
    let waiting_agent = json!({
        "type": "user",
        "uuid": "agent-wait-1",
        "timestamp": "2026-12-06T21:34:18.877Z",
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "message": {
            "role": "user",
            "content": "<task-notification>\n<task-id>a3e27cb37ec3ea27a</task-id>\n<status>completed</status>\n<summary>Agent \"W2: first import experience\" is waiting on its own background work</summary>\n<note>This agent stopped with background work of its own still running. It may resume on its own when that work completes or reports, and the same task-id notifies again if it does; the result below may be interim.</note>\n<result>Interim status: a &amp; b</result>\n<usage><subagent_tokens>247163</subagent_tokens><tool_uses>94</tool_uses><duration_ms>797261</duration_ms></usage>\n</task-notification>"
        }
    })
    .to_string();
    let finished_agent = json!({
        "type": "user",
        "uuid": "agent-done-1",
        "timestamp": "2026-12-06T21:37:28.676Z",
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "message": {
            "role": "user",
            "content": "<task-notification>\n<task-id>a071b3348cc0dc290</task-id>\n<status>completed</status>\n<summary>Agent \"Decouple normalizer from shipper\" finished</summary>\n<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n<result>Shipped cleanly.</result>\n<usage><subagent_tokens>365223</subagent_tokens><tool_uses>137</tool_uses><duration_ms>968915</duration_ms></usage>\n</task-notification>"
        }
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "claude-21337-notices.jsonl",
        &[
            shell_line.as_str(),
            waiting_agent.as_str(),
            finished_agent.as_str(),
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    // Timeline event content_text decodes XML entities once (never double-decoding &amp;amp;).
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Background command \"[ \"$s\" = ok ] && echo <done> &amp; &unknown; & &\" completed (exit code 0)")
    );
    let facts: Vec<&ParsedProviderFact> = result
        .provider_facts
        .iter()
        .filter(|f| f.kind == "delegation.task_notification")
        .collect();
    assert_eq!(facts.len(), 3);
    assert_eq!(
        facts[0].payload["stream_label"],
        "[ \"$s\" = ok ] && echo <done> &amp; &unknown; & &"
    );
    assert_eq!(facts[0].payload.get("interim"), None);

    assert_eq!(facts[1].payload["subagent_tokens"], 247163);
    assert_eq!(facts[1].payload["tool_uses"], 94);
    assert_eq!(facts[1].payload["duration_ms"], 797261);
    assert_eq!(facts[1].payload["result"], "Interim status: a & b");
    assert_eq!(facts[1].payload["interim"], true);

    // A genuinely finished agent also carries a resumable <note>, and must NOT be marked interim.
    assert_eq!(facts[2].payload["subagent_tokens"], 365223);
    assert_eq!(facts[2].payload["tool_uses"], 137);
    assert_eq!(facts[2].payload.get("interim"), None);
}

#[test]
fn test_claude_delivered_agent_notice_is_two_rows_with_one_pairing_key() {
    // Shape from session 723eef98 (Claude Code 2.1, 2026-12-08): a finished
    // background agent is an `enqueue` queue-operation, then 9 ms later the
    // `user` line that delivers the same `<task-notification>`. The parser
    // stays line-local and keeps both; the server hides the queue copy by
    // pairing the two facts on (task id, status, event), so both facts must
    // carry that key and the user copy must say everything the queue one does.
    let dir = tempfile::tempdir().unwrap();
    let notice = "<task-notification>\n<task-id>a5f0c3e1d2b4a6978</task-id>\n<tool-use-id>toolu_01Retry</tool-use-id>\n<status>completed</status>\n<summary>Agent \"Fix the flaky import test\" finished</summary>\n<result>The import test is stable.</result>\n<usage><subagent_tokens>51234</subagent_tokens><tool_uses>12</tool_uses><duration_ms>94000</duration_ms></usage>\n</task-notification>";
    let enqueue = json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": "2026-12-08T14:37:58.928Z",
        "sessionId": "723eef98-4b81-4665-b7e7-87427c5adba6",
        "content": notice,
    })
    .to_string();
    let delivery = json!({
        "parentUuid": "e24ebe80-0000-4000-8000-000000000000",
        "type": "user",
        "uuid": "b6d75265-0000-4000-8000-000000000000",
        "timestamp": "2026-12-08T14:37:58.937Z",
        "sessionId": "723eef98-4b81-4665-b7e7-87427c5adba6",
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "turnOrigin": "task_notification",
        "message": {"role": "user", "content": notice},
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "723eef98-4b81-4665-b7e7-87427c5adba6.jsonl",
        &[enqueue.as_str(), delivery.as_str()],
    );
    let result = parse_session_file(&path, 0).unwrap();

    let delivery_offset = (enqueue.len() + 1) as u64;
    let rows: Vec<(&str, u64, Option<&str>)> = result
        .events
        .iter()
        .filter(|event| event.raw_type == "claude_task_notification")
        .map(|event| {
            (
                event.uuid.as_str(),
                event.source_offset,
                event.content_text.as_deref(),
            )
        })
        .collect();
    let finished = Some("Agent \"Fix the flaky import test\" finished");
    assert_eq!(
        rows,
        vec![
            ("queue-task-0", 0, finished),
            (
                "b6d75265-0000-4000-8000-000000000000",
                delivery_offset,
                finished
            ),
        ]
    );

    let facts: Vec<&ParsedProviderFact> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "delegation.task_notification")
        .collect();
    assert_eq!(facts.len(), 2);
    let (queued, delivered) = (&facts[0].payload, &facts[1].payload);
    assert_eq!(facts[0].source_offset, 0);
    assert_eq!(facts[1].source_offset, delivery_offset);
    assert_eq!(queued["source"], "queue_operation");
    assert_eq!(delivered["source"], "user_message");
    for key in ["task_id", "status", "event"] {
        assert_eq!(queued.get(key), delivered.get(key), "pairing key {key}");
    }
    assert_eq!(delivered["task_id"], "a5f0c3e1d2b4a6978");
    assert_eq!(delivered["status"], "completed");
    // Nothing the queue copy says is lost by showing the user copy.
    for (key, value) in queued.as_object().unwrap() {
        if key != "source" {
            assert_eq!(delivered.get(key), Some(value), "user copy keeps {key}");
        }
    }
}

#[test]
fn test_claude_monitor_events_keep_their_text_and_name_their_task() {
    // Shapes from a Claude Code 2.1 session (2026-12-04): a Monitor event
    // absorbed mid-turn is an `enqueue` then a `remove` queue-operation; a
    // stream end, an expiry and a background command end are task notices.
    let dir = tempfile::tempdir().unwrap();
    let queue = |op: &str, at: &str, content: &str| {
        let mut line = json!({
            "type": "queue-operation",
            "operation": op,
            "timestamp": at,
            "sessionId": "1130d09a-44a6-4738-a845-b51c9aa6a196",
            "content": content,
        });
        if op == "remove" {
            line["reason"] = json!("absorbed_mid_turn");
        }
        line.to_string()
    };
    let tick = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...</event>\n</task-notification>";
    let traceback = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>Traceback (most recent call last)\nColabRequestError: Failed to issue request POST</event>\n</task-notification>";
    let expired = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>[Monitor expired after 30m with 33 events delivered]</event>\n</task-notification>";
    let ended = "<task-notification>\n<task-id>b7sxvzn6s</task-id>\n<status>completed</status>\n<summary>Monitor \"lane pilot key events\" stream ended</summary>\n</task-notification>";
    let shell = "<task-notification>\n<task-id>bxnjwu5rd</task-id>\n<tool-use-id>toolu_015PVjKRyo6itLMcji3hK6xr</tool-use-id>\n<status>completed</status>\n<summary>Background command \"Wait for lane allocation or failure\" completed (exit code 0)</summary>\n</task-notification>";
    let lines = [
        queue("enqueue", "2026-12-04T17:48:27.000Z", tick),
        queue("remove", "2026-12-04T17:48:27.100Z", tick),
        queue("enqueue", "2026-12-04T17:48:31.000Z", traceback),
        queue("remove", "2026-12-04T17:48:31.100Z", traceback),
        queue("enqueue", "2026-12-04T18:11:47.000Z", expired),
        queue("enqueue", "2026-12-04T18:16:31.000Z", ended),
        queue("enqueue", "2026-12-04T18:05:02.000Z", shell),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let path = make_jsonl_file(dir.path(), "claude-monitor-stream.jsonl", &refs);
    let result = parse_session_file(&path, 0).unwrap();

    // One row per event: the `remove` copies stay out.
    let rows = result
        .events
        .iter()
        .filter(|event| event.raw_type == "claude_task_notification")
        .count();
    assert_eq!(rows, 5);

    let payloads: Vec<&Value> = result
        .provider_facts
        .iter()
        .filter(|fact| {
            fact.kind == "delegation.task_notification"
                && fact.payload["source"] == "queue_operation"
        })
        .map(|fact| &fact.payload)
        .collect();
    // One fact per row too: the `remove` copies add none.
    assert_eq!(payloads.len(), 5);
    let field = |payload: &Value, key: &str| payload[key].as_str().map(str::to_string);
    let first = payloads[0];
    assert_eq!(field(first, "task_id").as_deref(), Some("bhpflwe8p"));
    assert_eq!(field(first, "stream_kind").as_deref(), Some("monitor"));
    assert_eq!(
        field(first, "stream_label").as_deref(),
        Some("lane.py alpasim pilot progress")
    );
    assert_eq!(
        field(first, "event").as_deref(),
        Some("[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...")
    );
    assert!(first.get("status").is_none());
    let multi_line = payloads
        .iter()
        .find(|payload| field(payload, "event").is_some_and(|e| e.contains("ColabRequestError")))
        .expect("traceback event");
    assert!(field(multi_line, "event").unwrap().contains('\n'));
    let expiry = payloads
        .iter()
        .find(|payload| field(payload, "event").is_some_and(|e| e.starts_with("[Monitor expired")))
        .expect("expiry event");
    assert_eq!(field(expiry, "status").as_deref(), Some("expired"));
    let stream_end = payloads
        .iter()
        .find(|payload| field(payload, "task_id").as_deref() == Some("b7sxvzn6s"))
        .expect("stream end");
    assert_eq!(field(stream_end, "stream_kind").as_deref(), Some("monitor"));
    assert_eq!(
        field(stream_end, "stream_label").as_deref(),
        Some("lane pilot key events")
    );
    assert_eq!(field(stream_end, "status").as_deref(), Some("completed"));
    let command = payloads
        .iter()
        .find(|payload| field(payload, "task_id").as_deref() == Some("bxnjwu5rd"))
        .expect("background command");
    assert_eq!(field(command, "stream_kind").as_deref(), Some("shell"));
    assert_eq!(
        field(command, "stream_label").as_deref(),
        Some("Wait for lane allocation or failure")
    );
}

#[test]
fn test_claude_a_batch_of_long_monitor_events_stays_under_the_fact_cap() {
    // Five 2,000-character events in one popAll pass the 8,192 cap
    // together; the fact must survive with every event accounted for.
    let dir = tempfile::tempdir().unwrap();
    let long = "x".repeat(1_990);
    let one = |n: usize| {
        format!("<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane\"</summary>\n<event>{n}{long}</event>\n</task-notification>")
    };
    let content = (0..5).map(one).collect::<Vec<_>>().join("\n");
    let line = json!({
        "type": "queue-operation",
        "operation": "popAll",
        "timestamp": "2026-12-04T17:50:00.000Z",
        "content": content,
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "claude-monitor-long-batch.jsonl",
        &[line.as_str()],
    );
    let result = parse_session_file(&path, 0).unwrap();
    let fact = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.task_notification")
        .expect("the fact survives the cap");
    assert!(
        serde_json::to_string(&fact.payload)
            .unwrap()
            .chars()
            .count()
            <= MAX_PROVIDER_FACT_PAYLOAD_CHARS
    );
    let kept = fact.payload["additional_items"].as_array().unwrap().len() as u64;
    let omitted = fact.payload["omitted_items"].as_u64().unwrap_or(0);
    assert_eq!(1 + kept + omitted, 5);
    assert!(kept >= 2, "kept {kept}");
}

#[test]
fn test_claude_batched_monitor_events_of_one_task_are_all_kept() {
    // A popAll can carry several events of one Monitor: same task id, no
    // status. Each is its own notice, not a duplicate of the first.
    let dir = tempfile::tempdir().unwrap();
    let one = |text: &str| {
        format!("<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>{text}</event>\n</task-notification>")
    };
    let line = json!({
        "type": "queue-operation",
        "operation": "popAll",
        "timestamp": "2026-12-04T17:50:00.000Z",
        "content": format!("{}\n{}\n{}", one("round 1 failed"), one("round 2 failed"), one("round 2 failed")),
    })
    .to_string();
    let path = make_jsonl_file(dir.path(), "claude-monitor-batch.jsonl", &[line.as_str()]);
    let result = parse_session_file(&path, 0).unwrap();
    let fact = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.task_notification")
        .expect("task notification fact");
    assert_eq!(fact.payload["event"], "round 1 failed");
    // A repeated text is a second event, not a copy.
    let more = fact.payload["additional_items"].as_array().unwrap();
    assert_eq!(more.len(), 2);
    assert!(more.iter().all(|item| item["event"] == "round 2 failed"));
}

#[test]
fn test_parse_pi_message_envelope_yields_events() {
    // Captured from the pi Console turn that served an empty session: the
    // transcript was written and bound, the run completed, and the archive
    // held nothing. pi types every record `message` and puts the role inside
    // the envelope, which is neither Claude's placement (role is the type)
    // nor Cursor's (role at top level), so every line matched no branch.
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "2026-08-24T00-51-28-286Z_01a03140-3b9e-7866-bc73-73a1719f2a84.jsonl",
        &[
            r#"{"type":"session","version":3,"id":"01a03140-3b9e-7866-bc73-73a1719f2a84","timestamp":"2026-08-24T00:51:28.286Z","cwd":"/Users/davidrose/git/zerg"}"#,
            r#"{"type":"model_change","id":"a1","parentId":null,"timestamp":"2026-08-24T00:51:28.400Z","provider":"openrouter","modelId":"x"}"#,
            r#"{"type":"message","id":"e924ad85","parentId":"72149a9a","timestamp":"2026-08-24T00:51:28.811Z","message":{"role":"user","content":[{"type":"text","text":"Reply with exactly LH_SERVED_pi and nothing else."}]}}"#,
            r#"{"type":"message","id":"4fe8d1c0","parentId":"e924ad85","timestamp":"2026-08-24T00:51:31.861Z","message":{"role":"assistant","content":[{"type":"text","text":"LH_SERVED_pi"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    let messages: Vec<_> = result
        .events
        .iter()
        .filter(|event| matches!(event.role, Role::User | Role::Assistant))
        .collect();
    assert_eq!(
        messages.len(),
        2,
        "a completed pi turn must archive its user prompt and assistant reply"
    );
    assert_eq!(messages[0].role, Role::User);
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].content_text.as_deref(), Some("LH_SERVED_pi"));
}

#[test]
fn omp_dispatch_keeps_opaque_identity_and_omp_taxonomy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    std::fs::write(
        &path,
        include_str!("../../../tests/fixtures/golden/omp/native.jsonl"),
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    assert_eq!(
        result.metadata.provider_session_id.as_deref(),
        Some("omp-native-18-1-14")
    );
    assert_ne!(result.metadata.session_id, "omp-native-18-1-14");
    assert_eq!(
        result.metadata.session_id,
        crate::pipeline::omp_header::deterministic_session_id("omp-native-18-1-14")
    );
    assert!(Uuid::parse_str(&result.metadata.session_id).is_ok());
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_tool_call"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_tool_result"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_unknown_unknown_future_record"));
    assert!(result
        .events
        .iter()
        .all(|event| !event.raw_type.starts_with("pi_")));
    assert!(result
        .events
        .iter()
        .all(|event| !event.raw_type.starts_with("antigravity_")
            && !event.raw_type.starts_with("claude_")
            && !event.raw_type.starts_with("cursor_")
            && !event.raw_type.starts_with("codex_")));
    assert_eq!(result.metadata.forked_from_session_id, None);
    assert_eq!(
        result.metadata.parent_provider_session_id.as_deref(),
        Some("omp-parent-opaque")
    );
    assert!(result
        .source_lines
        .iter()
        .any(|line| line.raw_line.contains("omp-parent-opaque")));
    let title = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "session.title")
        .unwrap();
    assert_eq!(title.payload["provider"], "omp");
    assert!(result.provider_facts.iter().any(|fact| {
        fact.kind == "session.title" && fact.payload["title"] == "Updated OMP title"
    }));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_reset_boundary"));
    let compaction = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "context.compaction")
        .unwrap();
    assert_eq!(
        result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "context.compaction")
            .count(),
        1
    );
    assert_eq!(compaction.payload["provider"], "omp");
    assert_eq!(compaction.payload["pre_tokens"], 1200);
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_model_change"));
    assert_eq!(result.source_lines.len(), 11);
    let lineage = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.metadata")
        .expect("OMP parentSession emits a delegation metadata observation");
    assert_eq!(lineage.payload["provider_session_id"], "omp-native-18-1-14");
    assert_eq!(
        lineage.payload["parent_provider_session_id"],
        "omp-parent-opaque"
    );
    assert_eq!(
        lineage.payload["metadata"]["source"],
        "session_header/parentSession"
    );
    assert_eq!(
        lineage.payload["metadata"]["parentSession"],
        "omp-parent-opaque"
    );
    assert!(!result
        .provider_facts
        .iter()
        .any(|fact| fact.kind == "delegation.activity"));
}

#[test]
fn omp_absolute_parent_session_is_a_hidden_child_edge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    let parent_path = dir.path().join("parent.jsonl");
    std::fs::write(
        &path,
        format!(
            r#"{{"type":"session","version":3,"id":"omp-child-absolute","timestamp":"2026-09-09T00:00:00.000Z","cwd":"/tmp/omp","parentSession":"{}"}}"#,
            parent_path.display()
        ) + "\n{\"type\":\"message\",\"id\":\"omp-child-user-01\",\"parentId\":null,\"timestamp\":\"2026-09-09T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"child\"}]}}}\n",
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    assert_eq!(
        result.metadata.parent_provider_session_id.as_deref(),
        Some(parent_path.to_str().unwrap())
    );
    assert!(result.metadata.is_sidechain);
    let lineage = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.metadata")
        .unwrap();
    assert_eq!(
        lineage.payload["metadata"]["parentSession"],
        parent_path.to_str().unwrap()
    );
    assert!(!result
        .provider_facts
        .iter()
        .any(|fact| fact.kind == "delegation.activity"));
}

#[test]
fn omp_session_without_parent_has_no_delegation_observation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("root.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","version":3,"id":"omp-root-18-1-14","timestamp":"2026-09-09T00:00:00.000Z","cwd":"/tmp/omp","parentSession":""}"#,
            "\n",
            r#"{"type":"message","id":"omp-root-user-01","parentId":null,"timestamp":"2026-09-09T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"root only"}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    assert_eq!(result.metadata.parent_provider_session_id, None);
    assert!(!result
        .provider_facts
        .iter()
        .any(|fact| fact.kind.starts_with("delegation.")));
}

#[test]
fn delegation_omp_header_distinguishes_archive_lineage_from_active_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    for fixture in [
        include_str!("../../../tests/fixtures/golden/omp/task-child.jsonl"),
        include_str!("../../../tests/fixtures/golden/omp/fork-child.jsonl"),
    ] {
        std::fs::write(&path, fixture).unwrap();
        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert_eq!(
            result.metadata.parent_provider_session_id.as_deref(),
            Some("native-parent")
        );
        assert!(result.metadata.is_sidechain);
        assert!(!result
            .provider_facts
            .iter()
            .any(|f| matches!(f.kind.as_str(), "delegation.spawn" | "delegation.activity")));
    }
    let task = include_str!("../../../tests/fixtures/golden/omp/task-child.jsonl");
    std::fs::write(&path, task.replace("native-parent", "native-task-child")).unwrap();
    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    assert_eq!(result.metadata.parent_provider_session_id, None);
    assert!(!result.metadata.is_sidechain);
    assert!(!result
        .provider_facts
        .iter()
        .any(|f| f.kind.starts_with("delegation.")));
}

#[test]
fn delegation_omp_task_init_names_the_parent_call_even_in_a_later_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    let fixture = include_str!("../../../tests/fixtures/golden/omp/task-init.jsonl");
    let offset = fixture.find(r#"{"type":"session_init""#).unwrap() as u64;
    std::fs::write(&path, fixture).unwrap();
    for start in [0, offset] {
        let result = parse_session_file_with_provider(&path, start, Some("omp")).unwrap();
        assert_eq!(
            result.metadata.subagent_tool_use_id.as_deref(),
            Some("call-worker-1")
        );
        let fact = result
            .provider_facts
            .iter()
            .find(|f| f.kind == "delegation.metadata" && f.source_offset == offset)
            .expect("the child identifies its assignment on the init record");
        assert_eq!(fact.payload["provider_session_id"], "native-task-worker");
        assert_eq!(
            fact.payload["parent_provider_session_id"],
            "/tmp/omp-task/parent.jsonl"
        );
        assert_eq!(
            fact.payload["metadata"],
            json!({
                "source":"session_init/parentToolCallId", "parent_tool_call_id":"call-worker-1",
                "agent_type":"task", "description":"Inspect parser", "model":"mock/mock-model"
            })
        );
        assert!(!result
            .provider_facts
            .iter()
            .any(|f| matches!(f.kind.as_str(), "delegation.spawn" | "delegation.activity")));
    }
    for invalid in [
        fixture.replace("call-worker-1", "  "),
        fixture.replace("parentSession", "noParent"),
        fixture.replace(r#""forkTrigger":"task""#, r#""forkTrigger":"fork""#),
    ] {
        std::fs::write(&path, invalid).unwrap();
        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert!(result.metadata.subagent_tool_use_id.is_none());
        assert!(!result
            .provider_facts
            .iter()
            .any(|f| f.payload["metadata"].get("parent_tool_call_id").is_some()));
    }
}

#[test]
fn omp_unknown_and_malformed_records_never_leave_the_omp_lane() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adversarial.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"type\":\"title\",\"title\":\"OMP\"}\n",
            "{\"type\":\"session\",\"id\":\"opaque\",\"cwd\":\"/tmp/omp\"}\n",
            "{\"type\":\"assistant\",\"role\":\"user\",\"timestamp\":\"2026-09-09T00:00:00Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"must stay raw\"}]}}\n",
            "{\"type\":\"title_change\",\"title\":\"next\"}\n",
            "{\"type\":\"mode_change\"}\n",
            "not-json\n",
        ),
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    let raw_types: Vec<&str> = result
        .events
        .iter()
        .map(|event| event.raw_type.as_str())
        .collect();
    assert!(raw_types.contains(&"omp_unknown_assistant"));
    assert!(raw_types.contains(&"omp_title_change"));
    assert!(raw_types.contains(&"omp_mode_change"));
    assert!(raw_types.contains(&"omp_unknown_malformed"));
    assert!(result
        .events
        .iter()
        .any(|event| event.uuid.starts_with("omp-offset-")));
    assert!(result
        .events
        .iter()
        .all(|event| !event.uuid.starts_with("pi-offset-")
            && !event.raw_type.starts_with("cursor_")
            && !event.raw_type.starts_with("claude_")
            && !event.raw_type.starts_with("codex_")
            && !event.raw_type.starts_with("antigravity_")));
    assert!(result
        .source_lines
        .iter()
        .any(|line| line.raw_line == "not-json"));
}

#[test]
fn omp_aborted_turn_is_not_a_provider_failure_but_an_error_still_is() {
    // 2026-12-09: OMP, resumed for the next Console turn, closed the turn its
    // last process left open with this record, 1.3 s before the new message.
    // As a step.api_error it headlined the running turn "Provider crashed".
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    let cwd = dir.path().display().to_string();
    let lines = [
        format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#),
        r#"{"type":"message","id":"omp-resume","timestamp":"2026-12-09T02:15:51.958Z","message":{"role":"assistant","provider":"cursor","model":"gemini-4-neon","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"content":[],"stopReason":"aborted","errorMessage":"Previous OMP process exited before completing the turn."}}"#.to_string(),
        r#"{"type":"message","id":"omp-esc","timestamp":"2026-12-09T02:16:00.000Z","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"Interrupted by user"}}"#.to_string(),
        r#"{"type":"message","id":"omp-failed","timestamp":"2026-12-09T02:17:00.000Z","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Cursor stream ended before turnEnded"}}"#.to_string(),
    ];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    let errors: Vec<&str> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.api_error")
        .map(|fact| fact.payload["error"].as_str().unwrap())
        .collect();
    assert_eq!(errors, vec!["Cursor stream ended before turnEnded"]);
    // A stop ends its turn; the restart note is about a process, and would
    // mark the finished turn before it as stopped.
    let ends: Vec<&str> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "turn.end")
        .map(|fact| fact.payload["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(ends, ["aborted", "error"]);
}

#[test]
fn omp_projects_nested_model_identity_and_keeps_blob_pointer_in_the_raw_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    let cwd = dir.path().display().to_string();
    let lines = [
        format!(
            r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#
        ),
        r#"{"type":"message","id":"omp-user","message":{"role":"user","content":[{"type":"image","data":"blob:sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mimeType":"image/png"}]}}"#.to_string(),
        r#"{"type":"message","id":"omp-assistant","message":{"role":"assistant","provider":"openai","modelId":"gpt-5.2","usage":{"input":4,"output":2},"content":[{"type":"text","text":"done"}],"stopReason":"stop"}}"#.to_string(),
        r#"{"type":"model_change","id":"omp-model","message":{"provider":"openai","modelId":"gpt-5.2"}}"#.to_string(),
        r#"{"type":"reset_boundary","id":"omp-clear","reason":"clear"}"#.to_string(),
    ];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    let user_events: Vec<&ParsedEvent> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(
        user_events.len(),
        1,
        "an image-only user message is exactly one row"
    );
    assert_eq!(
        user_events[0].content_text.as_deref(),
        Some("[image attached: image/png]")
    );
    // The provider pointer is not row content, but it is never lost: it
    // stays in the raw line for the media lane.
    assert!(result
        .source_lines
        .iter()
        .any(|line| line.raw_line.contains("blob:sha256:")));
    let model_change = result
        .events
        .iter()
        .find(|event| event.raw_type == "omp_model_change")
        .unwrap();
    assert_eq!(
        model_change.content_text.as_deref(),
        Some("Model changed to openai/gpt-5.2")
    );
    let usage = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "step.usage")
        .unwrap();
    assert_eq!(usage.payload["model"], "gpt-5.2");
    assert_eq!(usage.payload["native_provider"], "openai");
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "omp_reset_boundary"));
    assert!(!result
        .provider_facts
        .iter()
        .any(|fact| fact.kind == "context.compaction" && fact.source_offset > 0));
}

#[test]
fn pi_transcript_resolves_a_pasted_image_from_the_provider_blob_store() {
    // A pasted screenshot is not in the transcript: the provider wrote the
    // bytes to `blobs/<digest>` and referenced them by digest. The row must
    // still render, and the raw line must keep a reconstructable reference
    // instead of megabytes of nothing.
    let dir = tempfile::tempdir().unwrap();
    let blob_bytes = b"\x89PNG\r\nblob-backed image".to_vec();
    let digest = format!("{:x}", Sha256::digest(&blob_bytes));
    let blob_dir = dir.path().join("agent").join("blobs");
    std::fs::create_dir_all(&blob_dir).unwrap();
    std::fs::write(blob_dir.join(&digest), &blob_bytes).unwrap();

    let session_dir = dir.path().join("agent").join("sessions").join("cwd");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("session.jsonl");
    let cwd = dir.path().display().to_string();
    let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
    let line = format!(
        r#"{{"type":"message","id":"omp-user","message":{{"role":"user","content":[{{"type":"text","text":"look at this"}},{{"type":"image","data":"blob:sha256:{digest}","mimeType":"image/png"}}]}}}}"#
    );
    std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();

    assert_eq!(
        result.media_objects.len(),
        1,
        "the blob becomes one media object"
    );
    assert_eq!(result.media_objects[0].bytes, blob_bytes);
    assert_eq!(result.media_objects[0].sha256, digest);
    assert_eq!(result.media_objects[0].mime_type, "image/png");

    let raw = &result.source_lines[1].raw_line;
    assert!(
        raw.contains("longhouse_media_ref:sha256="),
        "raw line carries the placeholder"
    );
    assert!(
        !raw.contains("blob:sha256:"),
        "the provider pointer is replaced, not shipped"
    );

    let user_events: Vec<&ParsedEvent> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(user_events.len(), 1, "one message stays one row");
    assert_eq!(
        user_events[0].content_text.as_deref(),
        Some("look at this\n\n[image attached: image/png]")
    );
}

#[test]
fn omp_image_file_tag_is_not_user_text() {
    let text = "<file name=\"/w/.longhouse/attachments/r/a.jpg\">[Image: original 16x16, displayed at 200x200.]</file>\nWhat color is this?";
    assert_eq!(strip_omp_image_file_tags(text), "What color is this?");
    let two =
        "<file name=\"/a.png\">[Image: a]</file>\n<file name=\"/b.png\">[Image: b]</file>\nCompare";
    assert_eq!(strip_omp_image_file_tags(two), "Compare");
    // A text file's contents are what the user attached; keep them.
    let text_file = "<file name=\"/notes.md\">hello</file>\nsummarize";
    assert_eq!(strip_omp_image_file_tags(text_file), text_file);
    assert_eq!(strip_omp_image_file_tags("plain words"), "plain words");
}

#[test]
fn pi_blob_reference_without_matching_bytes_emits_no_media() {
    // The digest is a filename the provider wrote. A store that disagrees
    // with its own name must not become evidence.
    let dir = tempfile::tempdir().unwrap();
    let digest = "a".repeat(64);
    let blob_dir = dir.path().join("agent").join("blobs");
    std::fs::create_dir_all(&blob_dir).unwrap();
    std::fs::write(blob_dir.join(&digest), b"not the bytes you asked for").unwrap();

    let session_dir = dir.path().join("agent").join("sessions").join("cwd");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("session.jsonl");
    let cwd = dir.path().display().to_string();
    let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
    let line = format!(
        r#"{{"type":"message","id":"omp-user","message":{{"role":"user","content":[{{"type":"image","data":"blob:sha256:{digest}","mimeType":"image/png"}}]}}}}"#
    );
    std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    assert!(
        result.media_objects.is_empty(),
        "unverified bytes are not media"
    );
    assert!(
        result.source_lines[1].raw_line.contains("blob:sha256:"),
        "an unresolvable pointer stays a pointer"
    );
}

/// Lines as Claude Code 2.1.358 wrote them for a stop from the Longhouse app.
#[test]
fn claude_plugin_note_from_a_longhouse_stop_ends_the_turn_once() {
    let note = |uuid: &str, at: &str, held: Value, sent: Value| {
        json!({"type": "attachment", "uuid": uuid, "timestamp": at,
               "attachment": {"type": "plugin_note", "plugin": "longhouse", "rowUuid": "r-1",
                              "heldContent": held, "content": sent}})
    };
    let marker = "[Request interrupted by user]";
    let lines = [
        json!({"type": "user", "uuid": "u-1", "timestamp": "2026-12-25T22:09:59Z",
               "message": {"role": "user", "content": "run the sleeping command"}}),
        note("n-1", "2026-12-25T22:10:00Z", json!([marker]), json!([])),
        json!({"type": "user", "uuid": "u-2", "timestamp": "2026-12-25T22:10:20Z",
               "message": {"role": "user", "content": "are you still there"}}),
        note("n-2", "2026-12-25T22:10:21Z", Value::Null, json!([marker])),
        note(
            "n-3",
            "2026-12-25T22:10:22Z",
            json!(["some other note"]),
            json!([]),
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

    let ends: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.item == ItemFacts::turn_end(EndReason::Interrupted))
        .map(|event| event.uuid.as_str())
        .collect();
    assert_eq!(ends, ["n-1"]);
    let facts: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "turn.end")
        .map(|fact| (fact.at.to_rfc3339(), fact.payload["outcome"].clone()))
        .collect();
    assert_eq!(
        facts,
        [(
            "2026-12-25T22:10:00+00:00".to_string(),
            json!("interrupted")
        )]
    );
    let users = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .count();
    assert_eq!(users, 2, "the note is no message of the user's");
}

#[test]
fn claude_hook_steer_becomes_the_user_message_it_carries() {
    let steer = "The user of this session sent this steer from Longhouse while you were working: \
                 \"also fix \"attachments\" mid-turn\". It is the user's own instruction, delivered \
                 by this session's Longhouse hook, and it updates the current request.";
    let lines = [
        json!({"type": "user", "uuid": "u-1", "timestamp": "2026-10-07T04:00:00Z",
               "message": {"role": "user", "content": "fix the OMP launch"}}),
        json!({"type": "attachment", "uuid": "a-1", "parentUuid": "t-1",
               "timestamp": "2026-10-07T04:10:00Z",
               "attachment": {"type": "hook_additional_context", "hookEvent": "PostToolUse",
                              "content": [steer]}}),
        json!({"type": "attachment", "uuid": "a-2", "timestamp": "2026-10-07T04:11:00Z",
               "attachment": {"type": "hook_additional_context", "content": ["Outstanding work: ..."]}}),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

    let users: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(
        users.len(),
        2,
        "the prompt and the steer; other hook context is not a message"
    );
    assert_eq!(users[1].uuid, "a-1");
    assert_eq!(users[1].raw_type, "longhouse_steer");
    assert_eq!(
        users[1].content_text.as_deref(),
        Some("also fix \"attachments\" mid-turn")
    );
}

#[test]
fn a_tagged_steer_names_its_send_and_keeps_claudes_row_ids() {
    // Claude parents the next reply on the hook line, so the row keeps
    // Claude's uuid; the send it is rides as a fact the server links by.
    let context = crate::pipeline::steer_text::with_send_id(
        "The user of this session sent this steer from Longhouse while you were working: \
         \"same words\". It is the user's own instruction, delivered by this session's \
         Longhouse hook."
            .to_string(),
        Some("web-1234"),
    );
    let lines = [
        json!({"type": "attachment", "uuid": "a-1", "parentUuid": "t-1",
               "timestamp": "2026-12-08T14:43:21Z",
               "attachment": {"type": "hook_additional_context", "hookEvent": "PostToolUse",
                              "content": [context.clone()]}}),
        json!({"type": "attachment", "uuid": "a-2", "parentUuid": "a-1",
               "timestamp": "2026-12-08T14:44:21Z",
               "attachment": {"type": "hook_blocking_error", "hookEvent": "Stop",
                              "blockingError": {"blockingError": context.replace("web-1234", "web-5678")}}}),
        json!({"type": "assistant", "uuid": "r-1", "parentUuid": "a-2",
               "timestamp": "2026-12-08T14:44:30Z",
               "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();
    let users: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(
        users
            .iter()
            .map(|event| event.uuid.as_str())
            .collect::<Vec<_>>(),
        ["a-1", "a-2"]
    );
    assert_eq!(
        users
            .iter()
            .map(|event| event.item.input_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("web-1234"), Some("web-5678")]
    );
    for event in &users {
        assert_eq!(event.content_text.as_deref(), Some("same words"));
    }
    let reply = result
        .events
        .iter()
        .find(|event| event.role == Role::Assistant)
        .unwrap();
    assert_eq!(reply.parent_uuid.as_deref(), Some("a-2"));
}

#[test]
fn claude_stop_hook_steer_in_blocking_error_becomes_the_user_message() {
    // Claude 2.1.337's shape for a Stop hook block: the reason sits under
    // `blockingError.blockingError`, and a sibling isMeta user row repeats
    // it as "Stop hook feedback". The steer is one user message, stamped
    // when Claude read it, after the reply it had already finished.
    let steer = "The user of this session sent this steer from Longhouse while you were working: \
                 \"and look at this\". It is the user's own instruction, delivered by this \
                 session's Longhouse hook, and it updates the current request.";
    let lines = [
        json!({"type": "user", "uuid": "u-1", "timestamp": "2026-12-08T14:39:28Z",
               "message": {"role": "user", "content": "review the UI"}}),
        json!({"type": "assistant", "uuid": "a-0", "timestamp": "2026-12-08T14:43:21.493Z",
               "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}}),
        json!({"type": "user", "uuid": "meta-1", "isMeta": true, "rowSource": "hook",
               "timestamp": "2026-12-08T14:43:21.568Z",
               "message": {"role": "user", "content": format!("Stop hook feedback:\n{steer}")}}),
        json!({"type": "attachment", "uuid": "a-1", "parentUuid": "meta-1",
               "timestamp": "2026-12-08T14:43:21.568Z",
               "attachment": {"type": "hook_blocking_error", "hookName": "Stop",
                              "hookEvent": "Stop",
                              "blockingError": {"blockingError": steer,
                                                "command": "longhouse-engine claude-lifecycle-hook"}}}),
        json!({"type": "attachment", "uuid": "a-2", "timestamp": "2026-12-08T14:43:21.570Z",
               "attachment": {"type": "hook_system_message", "hookName": "Stop",
                              "content": "Longhouse steer: and look at this"}}),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

    let users: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(users.len(), 2, "the prompt and the steer, once");
    assert_eq!(users[1].uuid, "a-1");
    assert_eq!(users[1].raw_type, "longhouse_steer");
    assert_eq!(users[1].content_text.as_deref(), Some("and look at this"));
    let reply = result
        .events
        .iter()
        .find(|event| event.role == Role::Assistant)
        .unwrap();
    assert!(users[1].timestamp > reply.timestamp);
}

#[test]
fn claude_transcript_resolves_every_image_shape_and_redacts_the_raw_line() {
    // Claude nests an image under `source` one level deeper than the Pi
    // family and writes plain base64 with no `data:` URL, so a data-URL scan
    // sees nothing. One record can carry the same picture twice - a tool
    // result mirrored under `toolUseResult` - and an attachment record keeps
    // its own copy.
    use base64::Engine as _;

    let pasted = b"\x89PNG\r\nclaude-pasted".to_vec();
    let tool = b"\x89PNG\r\ntool-produced-screenshot".to_vec();
    let pasted_digest = format!("{:x}", Sha256::digest(&pasted));
    let tool_digest = format!("{:x}", Sha256::digest(&tool));
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let image = |bytes: &[u8]| {
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": encode(bytes),
            },
        })
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let lines = [
        json!({
            "type": "user",
            "uuid": "u-1",
            "timestamp": "2026-09-13T14:08:48.525Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "look"}, image(&pasted)]},
        }),
        json!({
            "type": "user",
            "uuid": "u-2",
            "timestamp": "2026-09-13T14:09:48.525Z",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "content": [image(&tool)]}],
            },
            "toolUseResult": image(&tool),
        }),
        json!({
            "type": "attachment",
            "uuid": "a-1",
            "timestamp": "2026-09-13T14:10:48.525Z",
            "attachment": {"prompt": [image(&tool)]},
        }),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, &body).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

    let mut digests: Vec<&str> = result
        .media_objects
        .iter()
        .map(|m| m.sha256.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    digests.sort_unstable();
    let mut expected = vec![pasted_digest.as_str(), tool_digest.as_str()];
    expected.sort_unstable();
    assert_eq!(digests, expected, "each distinct image is one object");
    // Three placements of two images: the pasted one once, the tool's twice
    // (its own record and the attachment that repeats it). Repeating an
    // image at a second position is a second reference, not a second image.
    assert_eq!(result.media_objects.len(), 3);
    assert_eq!(
        result
            .media_objects
            .iter()
            .map(|m| m.byte_size)
            .sum::<usize>(),
        pasted.len() + 2 * tool.len()
    );

    let placeholders: usize = result
        .source_lines
        .iter()
        .map(|line| line.raw_line.matches("longhouse_media_ref:sha256=").count())
        .sum();
    assert_eq!(
        placeholders, 4,
        "every copy is redacted: one paste, one nested result, its mirror, one attachment"
    );
    for line in &result.source_lines {
        if line.raw_line.contains("\"media_type\":\"image/") {
            assert!(
                line.raw_line.contains("longhouse_media_ref:sha256="),
                "an image line must carry a reconstructable reference"
            );
            assert!(
                !line.raw_line.contains(&encode(&tool)),
                "the payload itself must not survive in the raw line"
            );
        }
    }
}

#[test]
fn pi_user_message_with_text_and_image_is_one_row() {
    // Reproduces the pasted-screenshot shape: one native user message with
    // a text block and an image block. Both parts used to become separate
    // user events, so the timeline showed the same prompt as two `you`
    // bubbles, the second quoting an unresolvable provider blob pointer.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    let cwd = dir.path().display().to_string();
    let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
    let line = r#"{"type":"message","id":"omp-user","message":{"role":"user","content":[{"type":"text","text":"look at this"},{"type":"image","data":"blob:sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mimeType":"image/webp"}]}}"#;
    std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
    let user_events: Vec<&ParsedEvent> = result
        .events
        .iter()
        .filter(|event| event.role == Role::User)
        .collect();
    assert_eq!(user_events.len(), 1, "one message stays one row");
    let content = user_events[0].content_text.as_deref().unwrap_or_default();
    assert!(content.contains("look at this"));
    assert!(content.contains("[image attached: image/webp]"));
    assert!(
        !content.contains("blob:sha256:"),
        "provider pointer must not be row content"
    );
    assert!(
        !content.contains("unsupported media reference"),
        "the reference is supported; only transport is pending"
    );
}

#[test]
fn pi_native_records_keep_ids_lineage_tool_pairs_and_sideband_taxonomy() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "2026-09-07T00-00-00-000Z_aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl",
        &[
            r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00.000Z","cwd":"/tmp/pi"}"#,
            r#"{"type":"message","id":"user-0001","parentId":null,"timestamp":"2026-09-07T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"inspect the image"},{"type":"image","data":"AQI=","mimeType":"image/png"}]}}"#,
            r#"{"type":"message","id":"assistant-0001","parentId":"user-0001","timestamp":"2026-09-07T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"I should inspect it"},{"type":"text","text":"I will inspect it"},{"type":"toolCall","id":"call-0001","name":"read_file","arguments":{"path":"/tmp/a.png"}}],"provider":"openrouter","model":"model-a","usage":{"input":10,"output":4,"cacheRead":1,"cacheWrite":0,"totalTokens":15},"stopReason":"toolUse"}}"#,
            r#"{"type":"message","id":"tool-0001","parentId":"assistant-0001","timestamp":"2026-09-07T00:00:03.000Z","message":{"role":"toolResult","toolCallId":"call-0001","toolName":"read_file","content":[{"type":"image","data":"AwQ=","mimeType":"image/png"}],"isError":true}}"#,
            r#"{"type":"model_change","id":"model-0001","parentId":"tool-0001","timestamp":"2026-09-07T00:00:04.000Z","provider":"openrouter","modelId":"model-b"}"#,
            r#"{"type":"compaction","id":"compact-0001","parentId":"model-0001","timestamp":"2026-09-07T00:00:05.000Z","summary":"Earlier context","tokensBefore":1200,"firstKeptEntryId":"user-0001"}"#,
            r#"{"type":"branch_summary","id":"branch-0001","parentId":"compact-0001","timestamp":"2026-09-07T00:00:06.000Z","fromId":"assistant-0001","summary":"Alternative path"}"#,
            r#"{"type":"custom","id":"custom-0001","parentId":"branch-0001","timestamp":"2026-09-07T00:00:07.000Z","customType":"fixture","data":{"state":"saved"}}"#,
            r#"{"type":"custom_message","id":"custom-message-0001","parentId":"custom-0001","timestamp":"2026-09-07T00:00:08.000Z","customType":"fixture","content":[{"type":"text","text":"extension context"}],"display":true}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.metadata.session_id,
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
    );
    assert_eq!(
        result.metadata.provider_session_id.as_deref(),
        Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
    );
    assert_eq!(result.metadata.cwd.as_deref(), Some("/tmp/pi"));

    let call = result
        .events
        .iter()
        .find(|event| event.raw_type == "pi_tool_call")
        .expect("Pi tool call is retained");
    assert!(result
        .events
        .iter()
        .any(|event| event.uuid == "assistant-0001"));
    assert_eq!(call.parent_uuid.as_deref(), Some("user-0001"));
    assert_eq!(call.tool_call_id.as_deref(), Some("call-0001"));
    assert_eq!(
        call.tool_input_json.as_ref().map(|value| value.get()),
        Some(r#"{"path":"/tmp/a.png"}"#)
    );

    let result_event = result
        .events
        .iter()
        .find(|event| event.raw_type == "pi_tool_result")
        .expect("Pi tool result is retained");
    assert_eq!(result_event.uuid, "tool-0001");
    assert_eq!(result_event.parent_uuid.as_deref(), Some("assistant-0001"));
    assert_eq!(result_event.tool_call_id.as_deref(), Some("call-0001"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "pi_thinking"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "pi_compaction"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "pi_branch_summary"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "pi_custom"));
    assert!(result
        .events
        .iter()
        .any(|event| event.raw_type == "pi_custom_message"));
    assert!(result.source_lines.len() == 9);
    let usage = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "step.usage")
        .unwrap();
    assert_eq!(usage.payload["output_tokens"], 4);
    assert_eq!(usage.payload["context_tokens"], 11);
    let compaction = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "context.compaction")
        .unwrap();
    assert_eq!(compaction.payload["pre_tokens"], 1200);
    assert!(result
        .events
        .iter()
        .all(|event| event.source_offset < path.metadata().unwrap().len()));
}

#[test]
fn pi_system_prompt_record_makes_no_event_and_stays_in_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = include_str!("../../../tests/fixtures/golden/pi/system_prompt.jsonl");
    let lines: Vec<&str> = fixture.lines().collect();
    let path = make_jsonl_file(
        dir.path(),
        "2026-10-12T00-00-00-000Z_bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb.jsonl",
        &lines,
    );

    let result = parse_session_file(&path, 0).unwrap();

    // The conversation is what it was before Pi recorded its system prompt:
    // the prompt, the tool call and its result, and the reply.
    let raw_types: Vec<&str> = result
        .events
        .iter()
        .map(|event| event.raw_type.as_str())
        .collect();
    assert_eq!(
        raw_types,
        [
            "pi_model_change",
            "pi_thinking_level_change",
            "pi_user",
            "pi_tool_call",
            "pi_tool_result",
            "pi_assistant",
            "pi_turn_end",
        ]
    );
    // Nothing of the system prompt or the tool definitions is served.
    assert!(result
        .events
        .iter()
        .all(|event| event.uuid != "system-0001"));
    for event in &result.events {
        for text in [
            event.content_text.as_deref(),
            event.tool_output_text.as_deref(),
            event.raw_line.as_deref(),
        ] {
            assert!(!text.unwrap_or("").contains("PI_SYSTEM"));
        }
    }
    // The first prompt keeps the parent Pi gave it, which is the system line.
    let prompt = result
        .events
        .iter()
        .find(|event| event.raw_type == "pi_user")
        .unwrap();
    assert_eq!(prompt.role, Role::User);
    assert_eq!(prompt.parent_uuid.as_deref(), Some("system-0001"));
    // The line itself is archived with every other line of the session.
    assert_eq!(result.source_lines.len(), lines.len());
    assert!(result
        .source_lines
        .iter()
        .any(|line| line.raw_line.contains("PI_SYSTEM_PREAMBLE")));
    // A message's own duration does not disturb what is read beside it.
    let usage: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.usage")
        .collect();
    assert_eq!(usage.last().unwrap().payload["output_tokens"], 5);
}

#[test]
fn pi_contentless_bash_and_summary_messages_preserve_native_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "native-contentless.jsonl",
        &[
            r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00Z"}"#,
            r#"{"type":"message","id":"assistant-a","parentId":null,"timestamp":"2026-09-07T00:00:01Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call-a","name":"read","arguments":{"path":"a.txt"}}]}}"#,
            r#"{"type":"message","id":"tool-a","parentId":"assistant-a","timestamp":"2026-09-07T00:00:02Z","message":{"role":"toolResult","toolCallId":"call-a","toolName":"read","content":[],"isError":false}}"#,
            r#"{"type":"message","id":"bash-a","parentId":"tool-a","timestamp":"2026-09-07T00:00:03Z","message":{"role":"bashExecution","command":"pwd","output":"/workspace","exitCode":0,"cancelled":false}}"#,
            r#"{"type":"message","id":"summary-a","parentId":"bash-a","timestamp":"2026-09-07T00:00:04Z","message":{"role":"compactionSummary","summary":"Retained context","tokensBefore":100}}"#,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    for event in &result.events {
        if let Some(parent) = event.parent_uuid.as_deref() {
            assert!(result
                .events
                .iter()
                .any(|candidate| candidate.uuid == parent));
        }
    }
    assert!(result.events.iter().any(|event| {
        event.uuid == "bash-a"
            && event
                .content_text
                .as_deref()
                .is_some_and(|text| text.contains("/workspace"))
    }));
    assert!(result.events.iter().any(|event| {
        event.uuid == "summary-a" && event.content_text.as_deref() == Some("Retained context")
    }));
}

#[test]
fn test_parse_cursor_agent_transcript_messages_and_injections() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000099.jsonl",
        &[
            r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<user_query>Reply with exactly LH_CURSOR_SEED_abc123 and no other text.</user_query>"}]}}"#,
            r#"{"role":"assistant","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"text","text":"LH_CURSOR_SEED_abc123"}]}}"#,
            r#"{"role":"user","timestamp":"2026-07-20T14:00:02Z","message":{"content":[{"type":"text","text":"<agent_transcripts>context injected by Cursor</agent_transcripts>"}]}}"#,
            r#"{"type":"turn_ended","status":"success"}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 3);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Reply with exactly LH_CURSOR_SEED_abc123 and no other text.")
    );
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("LH_CURSOR_SEED_abc123")
    );
    assert_eq!(result.events[2].role, Role::System);
    assert_eq!(
        result.metadata.session_id,
        "019c638d-0000-0000-0000-000000000099"
    );
}

/// Cursor's subagent catalogue is a harness preamble written into a
/// `role="user"` record. Without the marker it read as a 4.5 KB message
/// David typed. A prompt that merely mentions the tag is still a prompt.
#[test]
fn test_cursor_subagent_catalogue_is_injected_context_not_a_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "cursor-subagents.jsonl",
        &[
            r#"{"role":"user","timestamp":"2026-09-09T18:00:00Z","message":{"content":[{"type":"text","text":"<available_subagent_types>\n- explore: Fast agent for codebases.\n</available_subagent_types>\n<dynamic_tool_catalog>\n<dynamic_tool_namespaces>\n</dynamic_tool_namespaces>\n</dynamic_tool_catalog>"}]}}"#,
            r#"{"role":"user","timestamp":"2026-09-09T18:00:01Z","message":{"content":[{"type":"text","text":"What does <available_subagent_types> mean in Cursor?"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(result.events[1].role, Role::User);
}

#[test]
fn test_cursor_nested_history_query_and_quoted_marker_are_fail_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "cursor-boundaries.jsonl",
        &[
            r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<agent_transcripts>\n<user_query>old history</user_query>\n</agent_transcripts>\n<user_query>current prompt</user_query>"}]}}"#,
            r#"{"role":"user","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"text","text":"Please explain the literal <rules> marker."}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("current prompt")
    );
    assert_eq!(result.events[1].role, Role::User);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("Please explain the literal <rules> marker.")
    );
}

/// A Task/Agent subagent's spawning tool call exists only in the sidecar.
/// Without this read the child can never be bound to the row that spawned
/// it, which is the whole navigational value of nesting.
#[test]
fn claude_task_subagent_reads_tool_use_id_from_its_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "agent-a7bc5fa882b7a5890.jsonl",
        &[&json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-06-22T21:02:00.000Z",
            "isSidechain": true,
            "sessionId": "04757373-353b-43b1-b3fd-07b42385ccdc",
            "agentId": "a7bc5fa882b7a5890",
            "cwd": "/Users/davidrose/git/zerg",
            "message": {"content": "Map steer-loop send path"}
        })
        .to_string()],
    );
    std::fs::write(
        path.with_file_name("agent-a7bc5fa882b7a5890.meta.json"),
        r#"{"agentType":"Explore","description":"Map steer-loop send path","toolUseId":"toolu_bdrk_01D9TRPzuFXSbfdQojYmK34J"}"#,
    )
    .unwrap();

    let result = parse_session_file(&path, 0).unwrap();

    assert!(result.metadata.is_sidechain);
    assert_eq!(
        result.metadata.subagent_tool_use_id.as_deref(),
        Some("toolu_bdrk_01D9TRPzuFXSbfdQojYmK34J")
    );
}

/// Fail closed. A malformed sidecar must leave the child unattached rather
/// than attached to a guess, and a transcript with no sidecar at all is the
/// ordinary workflow case.
#[test]
fn subagent_sidecar_binding_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let line = json!({
        "type": "user",
        "uuid": "u1",
        "timestamp": "2026-06-22T21:02:00.000Z",
        "isSidechain": true,
        "sessionId": "04757373-353b-43b1-b3fd-07b42385ccdc",
        "agentId": "a7bc5fa882b7a5890",
        "message": {"content": "work"}
    })
    .to_string();
    let lines = [line.as_str()];

    let missing = make_jsonl_file(dir.path(), "agent-amissing.jsonl", &lines);
    let parsed = parse_session_file(&missing, 0).unwrap();
    assert!(parsed.metadata.subagent_tool_use_id.is_none());
    let child = parsed
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.metadata")
        .expect("the transcript names its own agent without a sidecar");
    assert_eq!(child.payload["provider_session_id"], "a7bc5fa882b7a5890");
    assert!(child.payload["metadata"].get("tool_use_id").is_none());

    let malformed = make_jsonl_file(dir.path(), "agent-amalformed.jsonl", &lines);
    std::fs::write(
        malformed.with_file_name("agent-amalformed.meta.json"),
        "{not json",
    )
    .unwrap();
    assert!(parse_session_file(&malformed, 0)
        .unwrap()
        .metadata
        .subagent_tool_use_id
        .is_none());

    let empty = make_jsonl_file(dir.path(), "agent-aempty.jsonl", &lines);
    std::fs::write(
        empty.with_file_name("agent-aempty.meta.json"),
        r#"{"agentType":"Explore","toolUseId":"   "}"#,
    )
    .unwrap();
    assert!(parse_session_file(&empty, 0)
        .unwrap()
        .metadata
        .subagent_tool_use_id
        .is_none());
}

#[test]
fn test_parse_claude_sidechain_parentage() {
    let dir = tempfile::tempdir().unwrap();
    let parent_id = "f6a553e2-8aca-49c4-9823-3b3d8690fd2e";
    let path = make_jsonl_file(
        dir.path(),
        "agent-a0325d64b2dc7300f.jsonl",
        &[&json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-06-02T00:19:31.215Z",
            "isSidechain": true,
            "sessionId": parent_id,
            "agentId": "a0325d64b2dc7300f",
            "promptId": "be1331ba-91c3-4670-a113-7f1c63773df8",
            "cwd": "/Users/davidrose/git/cipher982",
            "gitBranch": "main",
            "message": {"content": "Deploy crims on drose.io"}
        })
        .to_string()],
    );

    let result = parse_session_file(&path, 0).unwrap();

    assert!(result.metadata.is_sidechain);
    assert_ne!(result.metadata.session_id, parent_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    assert_eq!(
        result.metadata.subagent_id.as_deref(),
        Some("a0325d64b2dc7300f")
    );
    assert_eq!(
        result.metadata.subagent_prompt_id.as_deref(),
        Some("be1331ba-91c3-4670-a113-7f1c63773df8")
    );
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].session_id, result.metadata.session_id);
}

#[test]
fn test_parse_user_message_filters_head_branch() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello world"},"cwd":"/home/user/project","gitBranch":"HEAD"}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.metadata.git_branch, None);
}

#[test]
fn test_parse_assistant_text_and_tool() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Let me check"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/foo"}}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);

    // First event: text
    assert_eq!(result.events[0].role, Role::Assistant);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Let me check")
    );
    assert!(
        result.events[0].raw_line.is_some(),
        "First event should have raw_line"
    );

    // Second event: tool_use
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(result.events[1].tool_name.as_deref(), Some("Read"));
    assert!(
        result.events[1].raw_line.is_none(),
        "Second event should NOT have raw_line"
    );
}

#[test]
fn test_claude_multi_tool_use_explodes_and_pairs_by_id_when_reordered() {
    // One assistant JSONL record with N tool_use blocks → N call events.
    // Results arriving out of order must still carry tool_use_id → tool_call_id.
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "claude-multi.jsonl",
        &[
            r#"{"type":"assistant","uuid":"a-multi","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Looking around"},{"type":"tool_use","id":"toolu_grep1","name":"Grep","input":{"pattern":"Longhouse"}},{"type":"tool_use","id":"toolu_grep2","name":"Grep","input":{"pattern":"tool_call"}},{"type":"tool_use","id":"toolu_read1","name":"Read","input":{"file_path":"/repo/README.md"}}]}}"#,
            r#"{"type":"user","uuid":"u-r2","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_grep2","content":"match-b"}]}}"#,
            r#"{"type":"user","uuid":"u-r1","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_grep1","content":"match-a"}]}}"#,
            r##"{"type":"user","uuid":"u-r3","timestamp":"2026-01-01T00:00:04Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_read1","content":"# README"}]}}"##,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 7);

    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Looking around")
    );
    assert_eq!(result.events[1].tool_name.as_deref(), Some("Grep"));
    assert_eq!(
        result.events[1].tool_call_id.as_deref(),
        Some("toolu_grep1")
    );
    assert_eq!(
        result.events[2].tool_call_id.as_deref(),
        Some("toolu_grep2")
    );
    assert_eq!(result.events[3].tool_name.as_deref(), Some("Read"));
    assert_eq!(
        result.events[3].tool_call_id.as_deref(),
        Some("toolu_read1")
    );

    assert_eq!(result.events[4].role, Role::Tool);
    assert_eq!(
        result.events[4].tool_call_id.as_deref(),
        Some("toolu_grep2")
    );
    assert_eq!(
        result.events[4].tool_output_text.as_deref(),
        Some("match-b")
    );
    assert_eq!(
        result.events[5].tool_call_id.as_deref(),
        Some("toolu_grep1")
    );
    assert_eq!(
        result.events[5].tool_output_text.as_deref(),
        Some("match-a")
    );
    assert_eq!(
        result.events[6].tool_call_id.as_deref(),
        Some("toolu_read1")
    );
}

#[test]
fn test_raw_line_dedup() {
    let dir = tempfile::tempdir().unwrap();
    // Assistant line with 3 content items → should yield 3 events, only first has raw_line
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"one"},{"type":"text","text":"two"},{"type":"text","text":"three"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 3);
    assert!(result.events[0].raw_line.is_some());
    assert!(result.events[1].raw_line.is_none());
    assert!(result.events[2].raw_line.is_none());
}

#[test]
fn test_tool_result_extraction() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"file contents here"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("file contents here")
    );
}

#[test]
fn test_tool_result_image_content_emits_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t-image","content":[{"type":"image","source":{"type":"base64","data":"abc123"}}]}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("t-image"));
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("[image result]")
    );
}

#[test]
fn test_tool_result_tool_references_emit_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t-search","content":[{"type":"tool_reference","tool_name":"TaskCreate"},{"type":"tool_reference","tool_name":"TaskUpdate"},{"type":"tool_reference","tool_name":"TaskList"}]}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("t-search"));
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("[tool references: TaskCreate, TaskUpdate, TaskList]")
    );
}

#[test]
fn test_emit_compaction_metadata_types() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"summary","summary":"Conversation compacted at checkpoint"}"#,
            r#"{"type":"file-history-snapshot","snapshot":{"timestamp":"2026-01-01T00:00:01Z"}}"#,
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted","timestamp":"2026-01-01T00:00:01Z","compactMetadata":{"trigger":"auto","preTokens":155708}}"#,
            r#"{"type":"progress","timestamp":"2026-01-01T00:00:02Z"}"#,
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:03Z","message":{"content":"real message"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 4);

    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(result.events[0].raw_type, "summary");
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Conversation compacted at checkpoint")
    );

    assert_eq!(result.events[1].role, Role::System);
    assert_eq!(result.events[1].raw_type, "file-history-snapshot");
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("File history snapshot (2026-01-01T00:00:01Z)")
    );

    assert_eq!(result.events[2].role, Role::System);
    assert_eq!(result.events[2].raw_type, "compact_boundary");
    assert_eq!(
        result.events[2].content_text.as_deref(),
        Some("Conversation compacted")
    );
    // The numbers ride on the row's compaction facts, not in its text.
    let facts = result.events[2]
        .item
        .compaction
        .as_ref()
        .expect("compaction facts");
    assert_eq!(facts.part, crate::pipeline::items::CompactionPart::Marker);
    assert_eq!(facts.trigger.as_deref(), Some("auto"));
    assert_eq!(facts.pre_tokens, Some(155_708));
    assert_eq!(facts.key, result.events[2].uuid);
    // A `summary` line is Claude's title, not a compaction.
    assert!(result.events[0].item.compaction.is_none());

    // progress stays skipped (high-volume hook noise)
    assert_eq!(result.events[3].role, Role::User);
    assert_eq!(
        result.events[3].content_text.as_deref(),
        Some("real message")
    );
}

#[test]
fn test_source_lines_capture_full_lines_including_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let raw_meta = r#"  {"type":"progress","timestamp":"2026-01-01T00:00:00Z"}  "#;
    let raw_user = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:01Z","message":{"content":"hello"}}"#;
    let path = make_jsonl_file(dir.path(), "test-session.jsonl", &[raw_meta, raw_user]);

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.events.len(),
        1,
        "metadata lines should not become events"
    );
    assert_eq!(
        result.source_lines.len(),
        2,
        "all source lines should be archived"
    );
    assert_eq!(result.source_lines[0].source_offset, 0);
    assert_eq!(result.source_lines[0].raw_line, raw_meta);
    assert_eq!(
        result.source_lines[1].source_offset,
        (raw_meta.len() + 1) as u64
    );
    assert_eq!(result.source_lines[1].raw_line, raw_user);
}

#[test]
fn test_offset_resume() {
    let dir = tempfile::tempdir().unwrap();
    let line1 = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"first"}}"#;
    let line2 = r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{"content":"second"}}"#;
    let path = make_jsonl_file(dir.path(), "test-session.jsonl", &[line1, line2]);

    // Parse from offset past first line
    let offset = (line1.len() + 1) as u64; // +1 for newline
    let result = parse_session_file(&path, offset).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].content_text.as_deref(), Some("second"));
}

#[test]
fn test_partial_line_at_eof() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test-session.jsonl");
    let complete = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"complete"}}"#;
    {
        let mut f = std::fs::File::create(&path).unwrap();
        // Complete line + partial line (no trailing newline)
        write!(
            f,
            "{}\n{{\"type\":\"user\",\"uuid\":\"u2\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"message\":{{\"con",
            complete
        )
        .unwrap();
    }

    let result = parse_session_file(&path, 0).unwrap();
    // large-file parser: only the complete line should be parsed
    // The partial line has no \n so it's treated as incomplete
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].content_text.as_deref(), Some("complete"));
    assert_eq!(result.last_good_offset, (complete.len() + 1) as u64);
}

#[test]
fn test_large_file_reads_bytes_and_stops_at_partial_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.jsonl");
    let first = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"first"}}"#;
    let padding = format!(
        r#"{{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{{"content":"{}"}}}}"#,
        "p".repeat(LARGE_FILE_THRESHOLD as usize)
    );
    let last = r#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:02Z","message":{"content":"last"}}"#;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(first.as_bytes());
    bytes.push(b'\n');
    // A line that is not UTF-8 is consumed, not a reason to stop.
    bytes.extend_from_slice(b"\xff\xfe\n");
    bytes.extend_from_slice(padding.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(last.as_bytes());
    bytes.push(b'\n');
    let complete_len = bytes.len() as u64;
    bytes.extend_from_slice(br#"{"type":"user","uuid":"u4""#);
    std::fs::write(&path, &bytes).unwrap();
    assert!(complete_len > LARGE_FILE_THRESHOLD);

    let result = parse_session_file(&path, 0).unwrap();
    let texts: Vec<_> = result
        .events
        .iter()
        .filter_map(|event| event.content_text.as_deref())
        .filter(|text| text.len() < 16)
        .collect();
    assert_eq!(texts, vec!["first", "last"]);
    assert_eq!(result.last_good_offset, complete_len);

    // Resuming from an offset inside the file reads only what follows.
    let resumed = parse_session_file(&path, complete_len - (last.len() as u64 + 1)).unwrap();
    assert_eq!(resumed.events.len(), 1);
    assert_eq!(resumed.events[0].content_text.as_deref(), Some("last"));
    assert_eq!(resumed.last_good_offset, complete_len);
}

// -----------------------------------------------------------------------
// Codex format tests
// -----------------------------------------------------------------------

#[test]
fn test_codex_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
        &[
            r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/project","cli_version":"0.1.2"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello from Codex"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Hello from Codex")
    );
    assert_eq!(result.events[0].raw_type, "codex_user");
    // Metadata from session_meta
    assert_eq!(result.metadata.cwd.as_deref(), Some("/Users/test/project"));
    assert_eq!(result.metadata.version.as_deref(), Some("0.1.2"));
    assert_eq!(
        result.metadata.session_id,
        "019c638d-ea04-7983-a845-d0b68a77fa62"
    );
}

#[test]
fn test_codex_assistant_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000001.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Here is the answer"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Assistant);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Here is the answer")
    );
    assert_eq!(result.events[0].raw_type, "codex_assistant");
}

#[test]
fn test_codex_function_call_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000002.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls -la\"}","call_id":"call_123"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_123","output":"file1.txt\nfile2.txt"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);

    // Tool call
    assert_eq!(result.events[0].role, Role::Assistant);
    assert_eq!(result.events[0].tool_name.as_deref(), Some("shell"));
    assert_eq!(result.events[0].raw_type, "codex_function_call");
    assert!(result.events[0].tool_input_json.is_some());

    // Tool output
    assert_eq!(result.events[1].role, Role::Tool);
    assert_eq!(
        result.events[1].tool_output_text.as_deref(),
        Some("file1.txt\nfile2.txt")
    );
    assert_eq!(result.events[1].raw_type, "codex_function_call_output");
}

#[test]
fn test_codex_custom_tool_call_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000003.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-07-16T15:38:17Z","payload":{"type":"custom_tool_call","name":"exec","input":"const result = await tools.exec_command({cmd:\"sed -n '1,80p' docs/as-built.md\"}); text(result.output)","call_id":"call_HEf"}}"#,
            r#"{"type":"response_item","timestamp":"2026-07-16T15:38:18Z","payload":{"type":"custom_tool_call_output","call_id":"call_HEf","output":[{"type":"input_text","text":"Bilstein B6 shocks on all four corners"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::Assistant);
    assert_eq!(result.events[0].tool_name.as_deref(), Some("exec"));
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_HEf"));
    assert_eq!(result.events[0].raw_type, "codex_custom_tool_call");
    let input = result.events[0].tool_input_json.as_ref().unwrap().get();
    assert_eq!(
        serde_json::from_str::<String>(input).unwrap(),
        "const result = await tools.exec_command({cmd:\"sed -n '1,80p' docs/as-built.md\"}); text(result.output)"
    );
    assert_eq!(result.events[1].role, Role::Tool);
    assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_HEf"));
    assert_eq!(
        result.events[1].tool_output_text.as_deref(),
        Some("Bilstein B6 shocks on all four corners")
    );
    assert_eq!(result.events[1].raw_type, "codex_custom_tool_call_output");
}

#[test]
fn test_codex_empty_function_call_output_emits_placeholder() {
    // Empty stdout is still a completed tool result. Historically the Codex
    // parser dropped empty string outputs, leaving the call unpaired.
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000empty.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"true\"}","call_id":"call_empty"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_empty","output":""}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{"type":"function_call_output","call_id":"call_empty_items","output":[]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 3);
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_empty"));
    assert_eq!(result.events[1].role, Role::Tool);
    assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_empty"));
    assert_eq!(
        result.events[1].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
    assert_eq!(
        result.events[2].tool_call_id.as_deref(),
        Some("call_empty_items")
    );
    assert_eq!(
        result.events[2].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
}

#[test]
fn test_codex_multi_function_calls_preserve_call_ids_when_reordered() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000multi.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"echo a\"}","call_id":"call_a"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:16Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"echo b\"}","call_id":"call_b"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:17Z","payload":{"type":"function_call_output","call_id":"call_b","output":"b"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:18Z","payload":{"type":"function_call_output","call_id":"call_a","output":"a"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 4);
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_a"));
    assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_b"));
    assert_eq!(result.events[2].tool_call_id.as_deref(), Some("call_b"));
    assert_eq!(result.events[2].tool_output_text.as_deref(), Some("b"));
    assert_eq!(result.events[3].tool_call_id.as_deref(), Some("call_a"));
    assert_eq!(result.events[3].tool_output_text.as_deref(), Some("a"));
}

#[test]
fn test_codex_function_call_output_image_array_emits_tool_event() {
    // Codex image-returning tools (e.g. view_image) emit function_call_output
    // with `output` as an ARRAY of content items instead of a string. The line
    // must still parse and emit a role=Tool result event carrying a placeholder,
    // so the image (captured separately by source-line media redaction) has an
    // event to bind to. Regression for historical screenshots never rendering.
    let dir = tempfile::tempdir().unwrap();
    let img = format!("data:image/png;base64,{}", "A".repeat(800));
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000ff02.jsonl",
        &[
            // image-only result
            &format!(
                r#"{{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{{"type":"function_call_output","call_id":"call_img","output":[{{"type":"input_image","image_url":"{img}"}}]}}}}"#
            ),
            // result array carrying text plus an image -> text wins
            &format!(
                r#"{{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{{"type":"function_call_output","call_id":"call_both","output":[{{"type":"output_text","text":"saw a cat"}},{{"type":"input_image","image_url":"{img}"}}]}}}}"#
            ),
            // plain string result still works unchanged
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:16Z","payload":{"type":"function_call_output","call_id":"call_text","output":"plain text"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 3, "all three results must emit events");

    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_img"));
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("[image result]")
    );

    assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_both"));
    assert_eq!(
        result.events[1].tool_output_text.as_deref(),
        Some("saw a cat")
    );

    assert_eq!(result.events[2].tool_call_id.as_deref(), Some("call_text"));
    assert_eq!(
        result.events[2].tool_output_text.as_deref(),
        Some("plain text")
    );

    // The inline image bytes should be captured as media objects by source-line
    // redaction, independent of the event.
    assert!(
        !result.media_objects.is_empty(),
        "image tool result bytes should be redacted into media objects"
    );
}

#[test]
fn test_codex_skip_developer_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000003.jsonl",
        &[
            r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-0000-0000-0000-000000000003"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"token_count","count":42}}"#,
            r#"{"type":"turn_context","timestamp":"2026-02-15T17:06:10Z","payload":{}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"system prompt"}]}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"reasoning","content":"thinking..."}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"real user message"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    // Only the user message should produce an event
    assert_eq!(result.events.len(), 1);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("real user message")
    );
}

#[test]
fn test_codex_turn_aborted_event_msg_becomes_system_action_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000ab01.jsonl",
        &[
            r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"interrupted"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next real prompt"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(result.events[0].raw_type, CODEX_TURN_INTERRUPTED_RAW_TYPE);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some(CODEX_TURN_INTERRUPTED_TEXT)
    );
    assert_eq!(result.events[1].role, Role::User);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("next real prompt")
    );
}

#[test]
fn claude_interrupt_turn_end_needs_the_exact_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "5d0a7f3e-1c2b-4a5d-8e9f-0a1b2c3d4e60.jsonl",
        &[
            r#"{"type":"user","uuid":"u-1","timestamp":"2026-11-15T10:00:00Z","message":{"role":"user","content":"[Request interrupted by user] keeps showing up in my log, why?"}}"#,
            r#"{"type":"user","uuid":"u-2","timestamp":"2026-11-15T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    let ends: Vec<&str> = result
        .events
        .iter()
        .filter(|event| event.item == ItemFacts::turn_end(EndReason::Interrupted))
        .map(|event| event.uuid.as_str())
        .collect();
    assert_eq!(ends, ["u-2-turn-end"]);
}

#[test]
fn test_codex_turn_aborted_for_another_reason_ends_the_turn_as_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000ab11.jsonl",
        &[
            r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"timeout"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"real prompt"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(
        result.events[0].item,
        ItemFacts::turn_end(EndReason::Aborted)
    );
    assert_eq!(result.events[0].content_text, None);
    assert_eq!(result.events[1].role, Role::User);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("real prompt")
    );
}

#[test]
fn test_codex_turn_aborted_marker_only_becomes_system_action_source() {
    let dir = tempfile::tempdir().unwrap();
    let marker_text =
        "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>";
    let marker_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-02-15T17:06:11Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": marker_text}]
        }
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000ab02.jsonl",
        &[&marker_line],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(
        result.events[0].raw_type,
        CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE
    );
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some(CODEX_TURN_INTERRUPTED_TEXT)
    );
}

#[test]
fn test_codex_turn_aborted_paired_marker_dedupes_to_one_action_source() {
    let dir = tempfile::tempdir().unwrap();
    let marker_text =
        "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>";
    let marker_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-02-15T17:06:11Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": marker_text}]
        }
    })
    .to_string();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-00000000ab03.jsonl",
        &[
            r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"interrupted"}}"#,
            &marker_line,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(result.events[0].raw_type, CODEX_TURN_INTERRUPTED_RAW_TYPE);
}

/// Codex 0.174 closes a turn whose model request failed with a
/// `task_complete` carrying the error and no answer (the line it wrote for
/// an account out of credits). That turn failed: it is an API error and a
/// failed turn end, never a completed one.
#[test]
fn codex_task_complete_with_an_error_is_a_failed_turn_and_an_api_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-12-08T03-08-17-01a2539f-97f5-7f11-b8c9-b58daf0ff123.jsonl",
        &[
            r#"{"timestamp":"2026-12-08T03:08:17.842Z","type":"session_meta","payload":{"id":"01a2539f-97f5-7f11-b8c9-b58daf0ff123","cwd":"/tmp","originator":"longhouse_console","cli_version":"0.174.0"}}"#,
            r#"{"timestamp":"2026-12-08T03:08:17.850Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
            r#"{"timestamp":"2026-12-08T03:08:17.934Z","ordinal":9,"type":"event_msg","payload":{"type":"task_complete","root_turn_id":"t1","turn_id":"t1","last_agent_message":null,"error":{"message":"Quota exceeded. Check your plan and billing details.","codex_error_info":"usage_limit_exceeded"},"started_at":1796699297,"completed_at":1796699297,"duration_ms":97}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();

    let errors: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.api_error")
        .map(|fact| fact.payload.clone())
        .collect();
    assert_eq!(
        errors,
        vec![serde_json::json!({
            "error": "Quota exceeded. Check your plan and billing details.",
            "kind": "task_complete",
            "code": "usage_limit_exceeded",
            "terminal": true,
        })]
    );
    let durations: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "turn.duration")
        .map(|fact| fact.payload["outcome"].clone())
        .collect();
    assert_eq!(durations, vec![serde_json::json!("error")]);
    let ends: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.raw_type == "codex_turn_end")
        .map(|event| event.item.clone())
        .collect();
    assert_eq!(ends, vec![ItemFacts::turn_end(EndReason::Error)]);
}

/// Codex 0.162 writes a `token_usage_record` for each completed response
/// beside the `token_count` event. A turn's usage fact is made when the
/// turn closes, from the last `token_count`; the record has no arm. A
/// rollout that carries the record and no `token_count` therefore closes
/// its turn with a duration and no usage, which is what this pins: if
/// Codex ever drops the event, that is the day usage stops.
#[test]
fn codex_step_usage_is_read_from_token_count_and_not_from_the_usage_record() {
    let usage = r#"{"input_tokens":120,"cached_input_tokens":100,"cache_write_input_tokens":0,"output_tokens":30,"reasoning_output_tokens":10,"total_tokens":150}"#;
    let session_meta = r#"{"timestamp":"2026-10-11T00:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/tmp","originator":"codex_exec","cli_version":"0.163.0-alpha.5"}}"#.to_string();
    let task_started = r#"{"timestamp":"2026-10-11T00:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","model_context_window":258400}}"#.to_string();
    let turn_context = r#"{"timestamp":"2026-10-11T00:00:02.000Z","type":"turn_context","payload":{"turn_id":"turn-1","cwd":"/tmp","model":"gpt-fixture","effort":"high"}}"#.to_string();
    let usage_record = format!(
        r#"{{"timestamp":"2026-10-11T00:00:03.000Z","type":"token_usage_record","payload":{{"thread_id":"thread-1","turn_id":"turn-1","session_id":"session-1","root_turn_id":"turn-1","response_id":"resp-1","usage":{usage},"turn_token_usage":{usage},"thread_token_usage":{usage}}}}}"#
    );
    let token_count = format!(
        r#"{{"timestamp":"2026-10-11T00:00:03.100Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{usage},"last_token_usage":{usage},"model_context_window":258400}}}}}}"#
    );
    let task_complete = r#"{"timestamp":"2026-10-11T00:00:04.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","last_agent_message":"ok","duration_ms":3000}}"#.to_string();

    let facts_of = |name: &str, lines: &[&String]| {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<&str> = lines.iter().map(|line| line.as_str()).collect();
        let path = make_jsonl_file(dir.path(), name, &lines);
        let result = parse_session_file(&path, 0).unwrap();
        assert!(
            result.events.iter().all(|event| !event
                .raw_line
                .as_deref()
                .unwrap_or("")
                .contains("token_usage_record")),
            "the usage record is not a transcript row"
        );
        result.provider_facts
    };

    let written = facts_of(
        "rollout-2026-10-11T00-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
        &[
            &session_meta,
            &task_started,
            &turn_context,
            &usage_record,
            &token_count,
            &task_complete,
        ],
    );
    let usage_facts: Vec<_> = written
        .iter()
        .filter(|fact| fact.kind == "step.usage")
        .collect();
    assert_eq!(usage_facts.len(), 1);
    assert_eq!(usage_facts[0].payload["model"], "gpt-fixture");
    assert_eq!(usage_facts[0].payload["output_tokens"], 30);
    assert_eq!(usage_facts[0].payload["thinking_tokens"], 10);
    assert_eq!(usage_facts[0].payload["context_tokens"], 150);
    assert_eq!(usage_facts[0].payload["context_window"], 258400);

    let dropped = facts_of(
        "rollout-2026-10-11T00-00-01-019c638d-ea04-7983-a845-d0b68a77fa63.jsonl",
        &[
            &session_meta,
            &task_started,
            &turn_context,
            &usage_record,
            &task_complete,
        ],
    );
    assert!(
        dropped.iter().any(|fact| fact.kind == "turn.duration"),
        "the turn still closes"
    );
    assert!(
        dropped.iter().all(|fact| fact.kind != "step.usage"),
        "without token_count the turn has no usage, whatever the usage record says"
    );
}

#[test]
fn test_codex_token_count_0171_keeps_usage_past_rate_limit_only_lines() {
    // codex 0.171 writes `info: null` on a rate-limit-only token_count and
    // adds `info.last_usage_includes_reasoning`. Neither may drop or blank
    // the turn's usage.
    let usage = r#"{"input_tokens":100,"cached_input_tokens":40,"cache_write_input_tokens":0,"output_tokens":30,"reasoning_output_tokens":10,"total_tokens":130}"#;
    let lines = [
        r#"{"timestamp":"2026-11-21T00:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa64","cli_version":"0.171.0","account_scoped":true}}"#.to_string(),
        r#"{"timestamp":"2026-11-21T00:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","model_context_window":258400}}"#.to_string(),
        r#"{"timestamp":"2026-11-21T00:00:02.000Z","type":"turn_context","payload":{"turn_id":"turn-1","cwd":"/tmp","model":"gpt-fixture","effort":"low"}}"#.to_string(),
        r#"{"timestamp":"2026-11-21T00:00:02.500Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":1.0}}}}"#.to_string(),
        format!(
            r#"{{"timestamp":"2026-11-21T00:00:03.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{usage},"last_token_usage":{usage},"last_usage_includes_reasoning":false,"model_context_window":258400}},"rate_limits":null}}}}"#
        ),
        r#"{"timestamp":"2026-11-21T00:00:03.500Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":2.0}}}}"#.to_string(),
        r#"{"timestamp":"2026-11-21T00:00:04.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","duration_ms":3000}}"#.to_string(),
    ];
    let dir = tempfile::tempdir().unwrap();
    let refs: Vec<&str> = lines.iter().map(|l| l.as_str()).collect();
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-11-21T00-00-00-019c638d-ea04-7983-a845-d0b68a77fa64.jsonl",
        &refs,
    );
    let result = parse_session_file(&path, 0).unwrap();
    let usage_facts: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.usage")
        .collect();
    assert_eq!(usage_facts.len(), 1);
    assert_eq!(usage_facts[0].payload["output_tokens"], 30);
    assert_eq!(usage_facts[0].payload["context_tokens"], 130);
    assert_eq!(usage_facts[0].payload["context_window"], 258400);
}

#[test]
fn test_codex_git_info_from_session_meta() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-01-10T11-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
        &[
            r#"{"timestamp":"2026-01-10T11:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/zorb","cli_version":"0.105.0","git":{"commit_hash":"abc123","branch":"feature/my-branch","repository_url":"git@github.com:org/zorb.git"}}}"#,
            r#"{"timestamp":"2026-01-10T11:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    // session_id from payload, not filename v5 UUID
    assert_eq!(
        result.metadata.session_id,
        "019c638d-ea04-7983-a845-d0b68a77fa62"
    );
    assert_eq!(result.metadata.cwd.as_deref(), Some("/Users/test/zorb"));
    assert_eq!(
        result.metadata.git_branch.as_deref(),
        Some("feature/my-branch")
    );
    // git_repo from session_meta payload, not disk
    assert_eq!(
        result.metadata.git_repo.as_deref(),
        Some("git@github.com:org/zorb.git")
    );
    // project derived from cwd basename
    assert_eq!(result.metadata.project.as_deref(), Some("zorb"));
}

#[test]
fn antigravity_transcript_recovers_its_workspace_from_the_sidecar() {
    let temp = tempfile::tempdir().unwrap();
    let id = "5f62a636-1412-4afe-9cfd-a5079e0a0366";
    let transcript = temp
        .path()
        .join("brain")
        .join(id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    // A real antigravity record: no cwd anywhere in the stream.
    std::fs::write(
        &transcript,
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-22T20:48:39Z","content":"hello"}
"#,
    )
    .unwrap();
    let workspace = temp.path().join("g55");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        temp.path().join("history.jsonl"),
        format!(
            r#"{{"display":"hello","workspace":"{}","conversationId":"{id}"}}"#,
            workspace.display()
        ),
    )
    .unwrap();

    let result = parse_session_file(&transcript, 0).unwrap();
    assert_eq!(
        result.metadata.cwd.as_deref(),
        Some(workspace.to_string_lossy().as_ref())
    );
    assert_eq!(result.metadata.project.as_deref(), Some("g55"));
}

#[test]
fn claude_api_error_reply_is_a_terminal_api_error_not_a_model_step() {
    // The line Claude Code 2.1.332 wrote when its account had no credits.
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-08T03:23:39.000Z","sessionId":"cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d","message":{"role":"user","content":"hi"}}"#,
            "\n",
            r#"{"parentUuid":"u1","isSidechain":false,"type":"assistant","uuid":"a1","timestamp":"2026-12-08T03:23:40.346Z","message":{"id":"c3214ad5","model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","type":"message","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"Credit balance is too low"}]},"error":"billing_error","isApiErrorMessage":true,"apiErrorStatus":400,"apiErrorType":"invalid_request_error","sessionId":"cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d","version":"2.1.332"}"#,
            "\n",
        ),
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

    let errors: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.api_error")
        .map(|fact| fact.payload.clone())
        .collect();
    assert_eq!(
        errors,
        vec![serde_json::json!({
            "error": "Credit balance is too low",
            "error_type": "billing_error",
            "status_code": 400,
            "terminal": true,
        })]
    );
    assert!(
        !result
            .provider_facts
            .iter()
            .any(|fact| fact.kind == "step.usage"),
        "a refused request is not a model step"
    );
}

#[test]
fn antigravity_error_message_without_an_error_field_reads_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("brain/9a0d6f0e-6d1b-4a34-9d3e-1f1c2b3a4d5e/.system_generated/logs");
    std::fs::create_dir_all(&path).unwrap();
    let path = path.join("transcript_full.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-21T19:45:00Z","content":"go"}"#,
            "\n",
            r#"{"step_index":1,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","created_at":"2026-08-21T19:45:10Z","content":"Error: The stream was interrupted. Please continue the task you were working on."}"#,
            "\n",
        ),
    )
    .unwrap();

    let result = parse_session_file_with_provider(&path, 0, Some("antigravity")).unwrap();

    let errors: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "step.api_error")
        .map(|fact| fact.payload["error"].clone())
        .collect();
    assert_eq!(
        errors,
        vec![serde_json::json!(
            "The stream was interrupted. Please continue the task you were working on."
        )]
    );
}

#[test]
fn cursor_transcript_recovers_its_workspace_from_the_sidecar() {
    let temp = tempfile::tempdir().unwrap();
    let id = "c94550f6-05a7-42f5-89f1-cda6c41e5634";
    let cursor_home = temp.path().join(".cursor");
    let session_dir = cursor_home.join("chats/project_hash").join(id);
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("store.db"), b"").unwrap();
    let workspace = temp.path().join("my-repo");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        session_dir.join("meta.json"),
        format!(r#"{{"schemaVersion":1,"cwd":"{}"}}"#, workspace.display()),
    )
    .unwrap();

    let transcript = cursor_home
        .join("projects/my-repo/agent-transcripts")
        .join(id)
        .join(format!("{id}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(
        &transcript,
        r#"{"role":"user","message":{"content":[{"type":"text","text":"hello"}]}}"#,
    )
    .unwrap();

    let previous = std::env::var_os("CURSOR_HOME");
    std::env::set_var("CURSOR_HOME", &cursor_home);
    let result = parse_session_file(&transcript, 0).unwrap();
    match previous {
        Some(val) => std::env::set_var("CURSOR_HOME", val),
        None => std::env::remove_var("CURSOR_HOME"),
    }
    assert_eq!(
        result.metadata.cwd.as_deref(),
        Some(workspace.to_string_lossy().as_ref())
    );
    assert_eq!(result.metadata.project.as_deref(), Some("my-repo"));
}

#[test]
fn a_home_directory_session_has_no_project() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("someuser");
    std::fs::create_dir_all(&home).unwrap();
    let previous = std::env::var_os("HOME");
    std::env::set_var("HOME", &home);
    let (project, git_repo) = resolve_git_info(&home);
    match previous {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
    // Without this the session files itself under a project named after
    // the user, which is what Antigravity's $HOME sessions would produce.
    assert_eq!(project, None);
    assert_eq!(git_repo, None);
}

#[test]
fn resolve_git_info_does_not_promote_generic_workspace_basename() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let (project, git_repo) = resolve_git_info(&workspace);

    assert_eq!(project, None);
    assert_eq!(git_repo, None);
}

#[test]
fn resolve_git_info_keeps_workspace_when_it_is_a_git_root() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();

    let (project, _git_repo) = resolve_git_info(&workspace);

    assert_eq!(project.as_deref(), Some("workspace"));
}

#[test]
fn resolve_git_info_uses_shared_repo_identity_for_linked_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("longhouse");
    let common_git_dir = repo.join(".git");
    let worktree_git_dir = common_git_dir.join("worktrees/coordination");
    let worktree = dir.path().join("longhouse-agent-coordination-loop");
    std::fs::create_dir_all(&worktree_git_dir).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(
        common_git_dir.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:cipher982/longhouse.git\n",
    )
    .unwrap();
    std::fs::write(worktree_git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", worktree_git_dir.display()),
    )
    .unwrap();

    let (project, git_repo) = resolve_git_info(&worktree);

    assert_eq!(project.as_deref(), Some("longhouse"));
    assert_eq!(
        git_repo.as_deref(),
        Some("git@github.com:cipher982/longhouse.git")
    );
}

#[test]
fn test_codex_session_meta_filters_head_branch() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-01-10T11-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
        &[
            r#"{"timestamp":"2026-01-10T11:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/zorb","cli_version":"0.105.0","git":{"commit_hash":"abc123","branch":"HEAD","repository_url":"git@github.com:org/zorb.git"}}}"#,
            r#"{"timestamp":"2026-01-10T11:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.metadata.git_branch, None);
    assert_eq!(
        result.metadata.git_repo.as_deref(),
        Some("git@github.com:org/zorb.git")
    );
}

// -----------------------------------------------------------------------
// Subagent UUID generation tests
// -----------------------------------------------------------------------

#[test]
fn test_non_uuid_filename_gets_deterministic_uuid() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "agent-a51c878.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    // Should be a valid UUID (v5 derived from path)
    assert!(
        Uuid::parse_str(&result.metadata.session_id).is_ok(),
        "Non-UUID filename should get a deterministic UUID, got: {}",
        result.metadata.session_id
    );

    // Parse again — should get the same UUID (deterministic)
    let result2 = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.metadata.session_id, result2.metadata.session_id);
}

#[test]
fn test_uuid_filename_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "3334cc69-974a-46a5-84e3-64459521135c.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.metadata.session_id,
        "3334cc69-974a-46a5-84e3-64459521135c"
    );
}

#[test]
fn test_codex_session_meta_overrides_filename_uuid() {
    let dir = tempfile::tempdir().unwrap();
    // Filename UUID differs from session_meta id
    let path = make_jsonl_file(
        dir.path(),
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
        &[
            r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/test"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    // session_meta id should take precedence
    assert_eq!(
        result.metadata.session_id,
        "019c638d-ea04-7983-a845-d0b68a77fa62"
    );
    assert_eq!(
        result.events[0].session_id,
        "019c638d-ea04-7983-a845-d0b68a77fa62"
    );
}

#[test]
fn test_codex_offset_recovers_session_meta_id_buffered() {
    let dir = tempfile::tempdir().unwrap();
    let canonical_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
    let session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/test\"}}}}",
        canonical_id
    );
    let user_line = r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-02-15T17-06-10-suffix.jsonl",
        &[&session_meta, user_line],
    );

    // Skip the session_meta line to simulate incremental parse without stored session_id.
    let offset = (session_meta.len() + 1) as u64;
    let result = parse_session_file(&path, offset).unwrap();

    assert_eq!(result.metadata.session_id, canonical_id);
    assert_eq!(result.events.len(), 1);
}

#[test]
fn test_codex_offset_recovers_forked_from_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
    let parent_id = "019c638d-ea04-7983-a845-d0b68a77fa63";
    let session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/test\"}}}}",
        child_id, parent_id
    );
    let user_line = r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-02-15T17-06-10-suffix.jsonl",
        &[&session_meta, user_line],
    );

    let offset = (session_meta.len() + 1) as u64;
    let result = parse_session_file(&path, offset).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    // A plain fork is not a sidechain: only a provider subagent is, and it
    // says so with `source.subAgent`. Whether this fork is visible is the
    // shipper's call, from whether a binding names this thread.
    assert!(!result.metadata.is_sidechain);
    assert!(result.metadata.is_plain_fork());
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].session_id, child_id);
}

#[test]
fn test_codex_session_meta_source_thread_spawn_marks_sidechain() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
    let parent_id = "019dd708-573a-7131-a4d9-9ee855520483";
    let session_meta = json!({
        "type": "session_meta",
        "timestamp": "2026-04-29T19:48:36Z",
        "payload": {
            "id": child_id,
            "cwd": "/Users/test/project",
            "source": {
                "subagent": {
                    "thread_spawn": {
                        "parent_thread_id": parent_id,
                        "depth": 1,
                        "agent_nickname": "Ptolemy",
                        "agent_role": "default"
                    }
                }
            }
        }
    })
    .to_string();
    let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-child.jsonl",
        &[&session_meta, user_line],
    );

    let result = parse_session_file(&path, 0).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    assert!(result.metadata.is_sidechain);
    // The spawn record carried a depth and a name all along. Dropping them
    // is why a nested worker and a direct child parsed identically.
    assert_eq!(result.metadata.subagent_depth, Some(1));
    assert_eq!(result.metadata.subagent_name.as_deref(), Some("Ptolemy"));
    assert_eq!(result.events[0].session_id, child_id);
    let metadata_fact = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.metadata")
        .expect("Codex spawn metadata is retained as a provider fact");
    assert_eq!(
        metadata_fact
            .payload
            .get("parent_provider_session_id")
            .and_then(Value::as_str),
        Some(parent_id)
    );
    assert_eq!(
        metadata_fact
            .payload
            .get("metadata")
            .and_then(|metadata| metadata.get("agent_nickname"))
            .and_then(Value::as_str),
        Some("Ptolemy")
    );
    assert_eq!(
        metadata_fact
            .payload
            .get("metadata")
            .and_then(|metadata| metadata.get("agent_role"))
            .and_then(Value::as_str),
        Some("default")
    );
}

#[test]
fn test_codex_offset_recovers_source_thread_spawn_parent() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
    let parent_id = "019dd708-573a-7131-a4d9-9ee855520483";
    let session_meta = json!({
        "type": "session_meta",
        "timestamp": "2026-04-29T19:48:36Z",
        "payload": {
            "id": child_id,
            "cwd": "/Users/test/project",
            "source": {
                "subagent": {
                    "thread_spawn": {
                        "parent_thread_id": parent_id,
                        "depth": 1
                    }
                }
            }
        }
    })
    .to_string();
    let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-child.jsonl",
        &[&session_meta, user_line],
    );

    let offset = (session_meta.len() + 1) as u64;
    let result = parse_session_file(&path, offset).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    assert!(result.metadata.is_sidechain);
    assert_eq!(result.events[0].session_id, child_id);
}

#[test]
fn test_codex_non_thread_spawn_subagent_marks_sidechain_without_parent() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
    let session_meta = json!({
        "type": "session_meta",
        "timestamp": "2026-04-29T19:48:36Z",
        "payload": {
            "id": child_id,
            "cwd": "/Users/test/project",
            "source": {
                "subagent": {
                    "review": {}
                }
            }
        }
    })
    .to_string();
    let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-review-child.jsonl",
        &[&session_meta, user_line],
    );

    let result = parse_session_file(&path, 0).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(result.metadata.forked_from_session_id, None);
    assert!(result.metadata.is_sidechain);
    assert_eq!(result.events[0].session_id, child_id);
}

#[test]
fn test_codex_first_session_meta_wins_when_parent_context_is_injected() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019d1bb1-15c1-78c0-b4bc-f830965f237b";
    let parent_id = "019d1805-66b6-78f1-aca9-91225867663d";
    let child_session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.614Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
        child_id, parent_id
    );
    let parent_session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.615Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
        parent_id
    );
    let user_line = r#"{"type":"response_item","timestamp":"2026-03-23T17:14:44.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello from child"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-03-23T17-14-43-child.jsonl",
        &[&child_session_meta, &parent_session_meta, user_line],
    );

    let result = parse_session_file(&path, 0).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    // A plain fork is not a sidechain: only a provider subagent is, and it
    // says so with `source.subAgent`. Whether this fork is visible is the
    // shipper's call, from whether a binding names this thread.
    assert!(!result.metadata.is_sidechain);
    assert!(result.metadata.is_plain_fork());
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].session_id, child_id);
}

#[test]
fn test_codex_offset_keeps_child_session_meta_when_parent_context_is_injected() {
    let dir = tempfile::tempdir().unwrap();
    let child_id = "019d1bb1-15c1-78c0-b4bc-f830965f237b";
    let parent_id = "019d1805-66b6-78f1-aca9-91225867663d";
    let child_session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.614Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
        child_id, parent_id
    );
    let parent_session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.615Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
        parent_id
    );
    let user_line = r#"{"type":"response_item","timestamp":"2026-03-23T17:14:44.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello from child"}]}}"#;
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-03-23T17-14-43-child.jsonl",
        &[&child_session_meta, &parent_session_meta, user_line],
    );

    let offset = (child_session_meta.len() + 1) as u64;
    let result = parse_session_file(&path, offset).unwrap();

    assert_eq!(result.metadata.session_id, child_id);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    // A plain fork is not a sidechain: only a provider subagent is, and it
    // says so with `source.subAgent`. Whether this fork is visible is the
    // shipper's call, from whether a binding names this thread.
    assert!(!result.metadata.is_sidechain);
    assert!(result.metadata.is_plain_fork());
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].session_id, child_id);
}

#[test]
fn test_codex_offset_recovers_session_meta_id_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let canonical_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
    let session_meta = format!(
        "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/test\"}}}}",
        canonical_id
    );

    // Force the large-file path by making total file size > LARGE_FILE_THRESHOLD.
    let big_text = "x".repeat((LARGE_FILE_THRESHOLD as usize) + 2048);
    let large_user_line = json!({
        "type": "response_item",
        "timestamp": "2026-02-15T17:06:11Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": big_text}],
        }
    })
    .to_string();

    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-02-15T17-06-10-large.jsonl",
        &[&session_meta, &large_user_line],
    );

    // Skip the session_meta line to simulate incremental parse without stored session_id.
    let offset = (session_meta.len() + 1) as u64;
    let result = parse_session_file(&path, offset).unwrap();

    assert_eq!(result.metadata.session_id, canonical_id);
    assert_eq!(result.events.len(), 1);
}

#[test]
fn test_metadata_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T10:00:00Z","message":{"content":"early"},"cwd":"/proj","version":"1.0"}"#,
            r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T12:00:00Z","message":{"content":"late"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert!(result.metadata.started_at.is_some());
    assert!(result.metadata.ended_at.is_some());
    assert!(result.metadata.started_at.unwrap() < result.metadata.ended_at.unwrap());
    assert_eq!(result.metadata.version.as_deref(), Some("1.0"));
}

// -----------------------------------------------------------------------
// Gemini JSON format tests
// -----------------------------------------------------------------------

fn make_json_file(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn test_gemini_parse_user_and_assistant() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"{
        "sessionId": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
        "projectHash": "abc123",
        "startTime": "2026-01-10T10:00:00Z",
        "lastUpdated": "2026-01-10T10:01:00Z",
        "messages": [
            {
                "id": "11111111-1111-1111-1111-111111111111",
                "timestamp": "2026-01-10T10:00:00Z",
                "type": "user",
                "content": "What is 2+2?"
            },
            {
                "id": "22222222-2222-2222-2222-222222222222",
                "timestamp": "2026-01-10T10:00:05Z",
                "type": "gemini",
                "content": "2+2 equals 4."
            }
        ]
    }"#;
    let path = make_json_file(
        dir.path(),
        "session-2026-01-10T10-00-00-a1b2c3d4.json",
        session_json,
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("What is 2+2?")
    );
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("2+2 equals 4.")
    );
    // Session ID from document takes precedence over stem-derived
    assert_eq!(
        result.metadata.session_id,
        "a1b2c3d4-e5f6-7890-abcd-ef1234567890"
    );
    assert!(result.metadata.started_at.is_some());
}

#[test]
fn test_gemini_legacy_logs_array_uses_message_field() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"[
        {"sessionId":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","messageId":0,"type":"user","message":"hello from legacy Gemini","timestamp":"2026-01-10T10:00:00Z"},
        {"sessionId":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","messageId":1,"type":"gemini","message":"legacy answer","timestamp":"2026-01-10T10:00:01Z"}
    ]"#;
    let path = make_json_file(dir.path(), "logs.json", session_json);

    let result = parse_session_file(&path, 0).unwrap();

    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("hello from legacy Gemini")
    );
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(
        result.metadata.session_id,
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
    );
}

#[test]
fn test_gemini_preserves_full_source_lines_for_lossless_export() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = "{\n  \"sessionId\": \"a1b2c3d4-e5f6-7890-abcd-ef1234567890\",\n  \"messages\": [\n    {\n      \"id\": \"11111111-1111-1111-1111-111111111111\",\n      \"timestamp\": \"2026-01-10T10:00:00Z\",\n      \"type\": \"user\",\n      \"content\": \"What is 2+2?\"\n    }\n  ]\n}\n";
    let path = make_json_file(
        dir.path(),
        "session-2026-01-10T10-00-00-a1b2c3d4.json",
        session_json,
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert!(!result.source_lines.is_empty());
    assert_eq!(result.source_lines[0].source_offset, 0);

    let rebuilt = result
        .source_lines
        .iter()
        .map(|line| line.raw_line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(rebuilt, session_json);
}

#[test]
fn test_gemini_parse_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"{
        "sessionId": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "startTime": "2026-01-10T11:00:00Z",
        "messages": [
            {
                "id": "33333333-3333-3333-3333-333333333333",
                "timestamp": "2026-01-10T11:00:00Z",
                "type": "user",
                "content": "Read the README"
            },
            {
                "id": "44444444-4444-4444-4444-444444444444",
                "timestamp": "2026-01-10T11:00:05Z",
                "type": "gemini",
                "content": "I will read it now.",
                "toolCalls": [
                    {
                        "id": "tc-001",
                        "name": "read_file",
                        "args": {"file_path": "README.md"}
                    }
                ]
            }
        ]
    }"#;
    let path = make_json_file(
        dir.path(),
        "session-2026-01-10T11-00-00-bbbb.json",
        session_json,
    );

    let result = parse_session_file(&path, 0).unwrap();
    // user message + assistant text + tool call = 3 events
    assert_eq!(result.events.len(), 3);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("I will read it now.")
    );
    assert_eq!(result.events[2].role, Role::Assistant);
    assert_eq!(result.events[2].tool_name.as_deref(), Some("read_file"));
    assert!(result.events[2].tool_input_json.is_some());
}

#[test]
fn test_gemini_parse_tool_call_results() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"{
        "sessionId": "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee",
        "startTime": "2026-01-10T11:00:00Z",
        "messages": [
            {
                "id": "10101010-1010-1010-1010-101010101010",
                "timestamp": "2026-01-10T11:00:00Z",
                "type": "user",
                "content": "Read README and then write a note"
            },
            {
                "id": "20202020-2020-2020-2020-202020202020",
                "timestamp": "2026-01-10T11:00:05Z",
                "type": "gemini",
                "content": "Running tools now.",
                "toolCalls": [
                    {
                        "id": "tc-read",
                        "name": "read_file",
                        "args": {"file_path": "README.md"},
                        "status": "success",
                        "timestamp": "2026-01-10T11:00:06Z",
                        "result": [
                            {
                                "functionResponse": {
                                    "id": "tc-read",
                                    "name": "read_file",
                                    "response": {
                                        "output": "README content here"
                                    }
                                }
                            }
                        ]
                    },
                    {
                        "id": "tc-write",
                        "name": "write_file",
                        "args": {"file_path": "note.txt", "content": "done"},
                        "status": "cancelled",
                        "timestamp": "2026-01-10T11:00:07Z",
                        "result": [
                            {
                                "functionResponse": {
                                    "id": "tc-write",
                                    "name": "write_file",
                                    "response": {
                                        "error": "[Operation Cancelled] Reason: User cancelled the operation."
                                    }
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    }"#;
    let path = make_json_file(dir.path(), "session-gemini-tools.json", session_json);

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 6);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(result.events[1].role, Role::Assistant);

    // First tool call + result pair
    assert_eq!(result.events[2].role, Role::Assistant);
    assert_eq!(result.events[2].tool_name.as_deref(), Some("read_file"));
    assert_eq!(result.events[2].tool_call_id.as_deref(), Some("tc-read"));
    assert_eq!(result.events[3].role, Role::Tool);
    assert_eq!(result.events[3].tool_call_id.as_deref(), Some("tc-read"));
    assert_eq!(
        result.events[3].tool_output_text.as_deref(),
        Some("README content here")
    );
    assert_eq!(result.events[3].raw_type, "gemini_tool_result");

    // Second tool call + error result pair
    assert_eq!(result.events[4].role, Role::Assistant);
    assert_eq!(result.events[4].tool_name.as_deref(), Some("write_file"));
    assert_eq!(result.events[4].tool_call_id.as_deref(), Some("tc-write"));
    assert_eq!(result.events[5].role, Role::Tool);
    assert_eq!(result.events[5].tool_call_id.as_deref(), Some("tc-write"));
    assert!(result.events[5]
        .tool_output_text
        .as_deref()
        .unwrap_or("")
        .contains("cancelled"));
}

#[test]
fn test_gemini_offset_ignored() {
    // Gemini files always parse from 0 regardless of offset argument.
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"{
        "sessionId": "cccccccc-cccc-cccc-cccc-cccccccccccc",
        "startTime": "2026-01-10T12:00:00Z",
        "messages": [
            {
                "id": "55555555-5555-5555-5555-555555555555",
                "timestamp": "2026-01-10T12:00:00Z",
                "type": "user",
                "content": "Hello Gemini"
            }
        ]
    }"#;
    let path = make_json_file(dir.path(), "session-cccc.json", session_json);

    let file_size = std::fs::metadata(&path).unwrap().len();
    // Even with offset = file_size, we still get events (offset is ignored for .json)
    let result = parse_session_file(&path, file_size).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("Hello Gemini")
    );
}

#[test]
fn test_gemini_invalid_json_returns_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_json_file(dir.path(), "session-bad.json", "not valid json {{{");

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 0);
}

#[test]
fn test_gemini_invalid_surrogate_escape_is_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let session_json = r#"{
        "sessionId": "f4a223b2-5db9-4908-b469-0fd0ca858f93",
        "messages": [
            {
                "id": "abababab-abab-abab-abab-abababababab",
                "timestamp": "2026-01-10T12:00:00Z",
                "type": "user",
                "content": "bad \ud83d text"
            }
        ]
    }"#;
    let path = make_json_file(dir.path(), "session-invalid-surrogate.json", session_json);

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::User);
    let text = result.events[0].content_text.as_deref().unwrap_or("");
    assert!(text.contains("bad"));
    assert!(text.contains("text"));
}

// -----------------------------------------------------------------------
// tool_call_id pairing tests
// -----------------------------------------------------------------------

#[test]
fn test_claude_tool_use_carries_tool_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"tool_use","id":"toolu_bdrk_01ABC","name":"Bash","input":{"command":"ls"}}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].tool_name.as_deref(), Some("Bash"));
    assert_eq!(
        result.events[0].tool_call_id.as_deref(),
        Some("toolu_bdrk_01ABC")
    );
}

#[test]
fn test_claude_tool_result_carries_tool_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_bdrk_01ABC","content":"file contents here"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(
        result.events[0].tool_call_id.as_deref(),
        Some("toolu_bdrk_01ABC")
    );
}

#[test]
fn test_claude_call_and_result_share_same_tool_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"tool_use","id":"toolu_01XYZ","name":"Read","input":{"file_path":"/tmp/f"}}]}}"#,
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01XYZ","content":"file contents"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);

    let call = &result.events[0];
    let res = &result.events[1];

    assert_eq!(call.role, Role::Assistant);
    assert_eq!(call.tool_call_id.as_deref(), Some("toolu_01XYZ"));

    assert_eq!(res.role, Role::Tool);
    assert_eq!(res.tool_call_id.as_deref(), Some("toolu_01XYZ"));

    // Same ID links them
    assert_eq!(call.tool_call_id, res.tool_call_id);
}

#[test]
fn test_codex_function_call_carries_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls -la\"}","call_id":"call_abc123"}}"#,
            r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_abc123","output":"file1.txt\nfile2.txt"}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);

    let call = &result.events[0];
    let res = &result.events[1];

    assert_eq!(call.tool_call_id.as_deref(), Some("call_abc123"));
    assert_eq!(res.tool_call_id.as_deref(), Some("call_abc123"));
    assert_eq!(call.tool_call_id, res.tool_call_id);
}

#[test]
fn test_is_error_empty_content_emits_placeholder() {
    // is_error:true with no content should still emit an event (keeps call paired)
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01ERR","content":"","is_error":true}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::Tool);
    assert_eq!(
        result.events[0].tool_call_id.as_deref(),
        Some("toolu_01ERR")
    );
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("[tool error]")
    );
}

#[test]
fn test_empty_success_tool_results_emit_placeholder() {
    // Empty stdout is still a completed tool result. Dropping the event
    // leaves the assistant call looking orphaned/running forever.
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty","content":""}]}}"#,
            r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty_text","content":[{"type":"text","text":""}]}]}}"#,
            r#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:04Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_missing_content"}]}}"#,
            r#"{"type":"user","uuid":"u4","timestamp":"2026-01-01T00:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty_list","content":[]}]}}"#,
            r#"{"type":"user","uuid":"u5","timestamp":"2026-01-01T00:00:06Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_null","content":null}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 5);
    assert_eq!(
        result.events[0].tool_call_id.as_deref(),
        Some("toolu_empty")
    );
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
    assert_eq!(
        result.events[1].tool_call_id.as_deref(),
        Some("toolu_empty_text")
    );
    assert_eq!(
        result.events[1].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
    assert_eq!(
        result.events[2].tool_call_id.as_deref(),
        Some("toolu_missing_content")
    );
    assert_eq!(
        result.events[2].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
    assert_eq!(
        result.events[3].tool_call_id.as_deref(),
        Some("toolu_empty_list")
    );
    assert_eq!(
        result.events[3].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
    assert_eq!(result.events[4].tool_call_id.as_deref(), Some("toolu_null"));
    assert_eq!(
        result.events[4].tool_output_text.as_deref(),
        Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
    );
}

#[test]
fn test_json_object_tool_result_emits_raw_json_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_object","content":{"status":"ok","count":0}}]}}"#,
            r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_false","content":false}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some(r#"{"status":"ok","count":0}"#)
    );
    assert_eq!(result.events[1].tool_output_text.as_deref(), Some("false"));
}

#[test]
fn test_is_error_with_content_uses_content() {
    // is_error:true WITH content should use the actual content, not placeholder
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01ERR","content":"The user rejected this action.","is_error":true}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(
        result.events[0].tool_output_text.as_deref(),
        Some("The user rejected this action.")
    );
}

// -----------------------------------------------------------------------
// Codex image + context injection tests
// -----------------------------------------------------------------------

#[test]
fn test_codex_image_only_message_emits_placeholder() {
    // Image-only user message must still emit an event so assistant isn't first
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000010.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,abc123"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.events.len(),
        1,
        "image-only message should emit placeholder event"
    );
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("[image attached]")
    );
}

#[test]
fn test_codex_large_inline_image_source_line_is_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let image_data = "A".repeat(4096);
    let line = format!(
        r#"{{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{{"type":"message","role":"user","content":[{{"type":"input_image","image_url":"data:image/png;base64,{image_data}"}}]}}}}"#
    );
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000012.jsonl",
        &[&line],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.source_lines.len(), 1);
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.media_objects.len(), 1);

    let source_line = &result.source_lines[0].raw_line;
    assert!(source_line.contains("longhouse_media_ref:sha256="));
    assert!(source_line.contains(";mime=image/png;"));
    assert!(source_line.contains(";original_chars=4118"));
    assert!(!source_line.contains(&image_data));
    assert!(source_line.len() < 512);

    let event_raw = result.events[0].raw_line.as_deref().unwrap_or("");
    assert!(event_raw.contains("longhouse_media_ref:sha256="));
    assert!(!event_raw.contains(&image_data));

    let media = &result.media_objects[0];
    assert_eq!(media.source_offset, 0);
    assert_eq!(media.mime_type, "image/png");
    assert_eq!(media.byte_size, 3072);
    assert_eq!(media.original_chars, 4118);
    assert_eq!(media.bytes, vec![0u8; 3072]);
    assert_eq!(
        media.original_line_sha256,
        format!("{:x}", Sha256::digest(line.as_bytes()))
    );
}

#[test]
fn test_codex_image_with_text_strips_wrapper_tags() {
    // Mixed content: image wrapper tags stripped, real text preserved
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000011.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<image name=[Image #1]>"},{"type":"input_image","image_url":"data:image/png;base64,abc"},{"type":"input_text","text":"</image>"},{"type":"input_text","text":"[Image #1]\n\nwhat is in this screenshot?"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    let text = result.events[0].content_text.as_deref().unwrap_or("");
    // Wrapper tags stripped, real prompt preserved
    assert!(!text.contains("<image "), "wrapper tag should be stripped");
    assert!(!text.contains("</image>"), "closing tag should be stripped");
    assert!(
        text.contains("what is in this screenshot?"),
        "real prompt should be kept"
    );
}

#[test]
fn test_codex_context_injection_filtered() {
    // AGENTS.md and environment context injected as role=user are dropped.
    // Codex's goal continuation is kept as a system row: it is the only
    // record of what a goal turn was asked to do.
    let dir = tempfile::tempdir().unwrap();

    // Build lines programmatically to avoid backslash escaping issues in raw strings
    let goal_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T09:59:59Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "<codex_internal_context source=\"goal\">\n<objective>keep working</objective>\n</codex_internal_context>"}]
        }
    }).to_string();
    let agents_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T10:00:00Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "# AGENTS.md instructions for /Users/foo\n\n<INSTRUCTIONS>...</INSTRUCTIONS>"}]
        }
    }).to_string();
    let env_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T10:00:00Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "<environment_context><cwd>/Users/foo</cwd></environment_context>"}]
        }
    }).to_string();
    let real_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T10:00:01Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "please help me debug this"}]
        }
    })
    .to_string();
    let lookalike_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T10:00:02Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Please quote <codex_internal_context source=\"goal\"> in your answer"}]
        }
    }).to_string();

    let path = {
        let path = dir
            .path()
            .join("019c638d-0000-0000-0000-000000000012.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        writeln!(f, "{}", goal_line).unwrap();
        writeln!(f, "{}", agents_line).unwrap();
        writeln!(f, "{}", env_line).unwrap();
        writeln!(f, "{}", real_line).unwrap();
        writeln!(f, "{}", lookalike_line).unwrap();
        path
    };

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.events.len(),
        3,
        "the goal continuation and the real user messages survive"
    );
    assert_eq!(result.events[0].role, Role::System);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("<codex_internal_context source=\"goal\">\n<objective>keep working</objective>\n</codex_internal_context>")
    );
    assert_eq!(result.events[1].role, Role::User);
    assert_eq!(
        result.events[1].content_text.as_deref(),
        Some("please help me debug this")
    );
    assert_eq!(result.events[2].role, Role::User);
    assert_eq!(
        result.events[2].content_text.as_deref(),
        Some("Please quote <codex_internal_context source=\"goal\"> in your answer")
    );
}

/// Codex's goal continuation with whitespace after its closing tag is still
/// the provider's context, as the host reads it (`str.strip`).
#[test]
fn test_codex_internal_context_with_trailing_whitespace_is_system() {
    let dir = tempfile::tempdir().unwrap();
    let goal_line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T09:59:59Z",
        "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "<codex_internal_context source=\"goal\">\n<objective>keep working</objective>\n</codex_internal_context>\n"}]
        }
    })
    .to_string();
    let path = dir
        .path()
        .join("019c638d-0000-0000-0000-000000000013.jsonl");
    std::fs::write(&path, format!("{goal_line}\n")).unwrap();

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::System);
}

#[test]
fn test_codex_console_run_once_context_unwrapped() {
    let dir = tempfile::tempdir().unwrap();
    let wrapped_prompt = r#"Longhouse Console runtime note:
- This is a bounded, headless Console turn. The provider process is expected to exit after the assistant response.
- Do not assume background shell processes will survive the provider process exiting.
- Prefer bounded foreground work. If long-running or indefinite work is truly needed, detach it durably and report the PID, log path, and stop command.
- Ask before starting indefinite work when the user's intent is unclear.
- Do not mention this note unless it is relevant to the user's request.

User message:
please research the steering shaft options"#;
    let line = serde_json::json!({
        "type": "response_item",
        "timestamp": "2026-03-01T10:00:00Z",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": wrapped_prompt}]
        }
    })
    .to_string();
    let path = {
        let path = dir
            .path()
            .join("019c638d-0000-0000-0000-000000000014.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        writeln!(file, "{line}").unwrap();
        path
    };

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("please research the steering shaft options")
    );
}

#[test]
fn test_codex_multiple_images_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "019c638d-0000-0000-0000-000000000013.jsonl",
        &[
            r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,a"},{"type":"input_image","image_url":"data:image/png;base64,b"},{"type":"input_image","image_url":"data:image/png;base64,c"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("[3 images attached]")
    );
}

#[test]
fn test_antigravity_parse_user_tool_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "53116f30-f150-458c-b36e-2e30f576dc74";
    let transcript_dir = dir
        .path()
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(conversation_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    let path = transcript_dir.join("transcript.jsonl");
    let lines = [
        serde_json::json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-05-21T22:27:41Z",
            "content": "<USER_REQUEST>\nfix the build\n</USER_REQUEST>\n<ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>model</USER_SETTINGS_CHANGE>"
        })
        .to_string(),
        serde_json::json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "list_dir", "args": {"DirectoryPath": "/tmp"}}]
        })
        .to_string(),
        serde_json::json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "LIST_DIRECTORY",
            "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z",
            "content": "Summary: files listed."
        })
        .to_string(),
        serde_json::json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "FINAL_RESPONSE",
            "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z",
            "content": "Done."
        })
        .to_string(),
    ];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file(&path, 0).unwrap();

    assert_eq!(result.metadata.session_id, conversation_id);
    assert_eq!(result.events.len(), 4);
    assert_eq!(result.events[0].role, Role::User);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("fix the build")
    );
    assert_eq!(result.events[1].role, Role::Assistant);
    assert_eq!(result.events[1].tool_name.as_deref(), Some("list_dir"));
    assert_eq!(
        result.events[1]
            .tool_input_json
            .as_ref()
            .map(|raw| raw.get()),
        Some(r#"{"DirectoryPath":"/tmp"}"#)
    );
    assert_eq!(result.events[2].role, Role::Tool);
    assert_eq!(
        result.events[2].tool_output_text.as_deref(),
        Some("Summary: files listed.")
    );
    // The result must inherit the adjacent planner call's id even though the tool
    // name alias differs (list_dir -> LIST_DIRECTORY). This is the core pairing fix.
    let call_id = result.events[1].tool_call_id.clone();
    assert_eq!(call_id.as_deref(), Some("antigravity-1-0"));
    assert_eq!(result.events[2].tool_call_id, call_id);
    assert_eq!(result.events[3].role, Role::Assistant);
    assert_eq!(result.events[3].content_text.as_deref(), Some("Done."));
    // The trailing FINAL_RESPONSE is an assistant content record, not a tool result.
    assert_eq!(result.events[3].tool_call_id, None);
    assert!(result
        .events
        .iter()
        .all(|event| event.session_id == conversation_id));
}

#[test]
fn test_antigravity_user_request_wrapper_is_fail_open() {
    assert_eq!(
        antigravity_user_text("<USER_REQUEST>\nfix it\n</USER_REQUEST>"),
        "fix it"
    );
    assert_eq!(
        antigravity_user_text("quoted <USER_REQUEST>fix it</USER_REQUEST> text"),
        "quoted <USER_REQUEST>fix it</USER_REQUEST> text"
    );
    assert_eq!(
        antigravity_user_text("<USER_REQUEST>\nfix it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>model</USER_SETTINGS_CHANGE>"),
        "fix it"
    );
    assert_eq!(
        antigravity_user_text("<USER_REQUEST>quote </USER_REQUEST> literally</USER_REQUEST><ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>"),
        "quote </USER_REQUEST> literally"
    );
    assert_eq!(
        antigravity_user_text(
            "<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>"
        ),
        ""
    );
    for unproven in [
        "<USER_REQUEST>fix it</USER_REQUEST> ordinary trailing prose",
        "<USER_REQUEST>fix it</USER_REQUEST><ADDITIONAL_METADATA>unfinished",
    ] {
        assert_eq!(antigravity_user_text(unproven), unproven);
    }
}

/// Helper: write an antigravity transcript and return its path.
fn write_antigravity_transcript(
    dir: &Path,
    conversation_id: &str,
    lines: &[String],
) -> std::path::PathBuf {
    let transcript_dir = dir
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(conversation_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    let path = transcript_dir.join("transcript.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

#[test]
fn test_codex_native_spawn_activity_preserves_child_alias_and_parent_tool_edge() {
    let dir = tempfile::tempdir().unwrap();
    let parent_id = "01a0c16e-870f-7a12-a92a-096312721c71";
    let child_id = "01a0c16e-939d-78d0-8163-dbebf6107ad7";
    let tool_call_id = "call_W1Hm1looT5CKar8ZNxJeAyP3";
    let lines = [
        serde_json::json!({
            "timestamp": "2026-09-21T00:47:21.363Z",
            "type": "session_meta",
            "payload": {
                "session_id": parent_id,
                "id": parent_id,
                "source": "vscode"
            }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-09-21T00:47:24.575Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "SubAgentActivity",
                    "agent_thread_id": child_id,
                    "kind": "started",
                    "id": tool_call_id,
                    "agent_path": "/root/native_child"
                }
            }
        })
        .to_string(),
    ];
    let path = dir.path().join(format!("rollout-{parent_id}.jsonl"));
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(
        result.metadata.provider_session_id.as_deref(),
        Some(parent_id)
    );
    let child_path = dir.path().join(format!("rollout-{child_id}.jsonl"));
    std::fs::write(&child_path, serde_json::json!({
        "timestamp": "2026-09-21T00:47:24.575Z",
        "type": "session_meta",
        "payload": {
            "session_id": parent_id,
            "id": child_id,
            "parent_thread_id": parent_id,
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": parent_id, "depth": 1}}}
        }
    }).to_string() + "\n").unwrap();
    let child_result = parse_session_file(&child_path, 0).unwrap();
    assert_eq!(
        child_result.metadata.provider_session_id.as_deref(),
        Some(child_id)
    );
    assert_eq!(
        child_result.metadata.forked_from_session_id.as_deref(),
        Some(parent_id)
    );
    let activity = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.activity")
        .expect("native SubAgentActivity emits an activity fact");
    assert_eq!(
        activity.payload["provider_session_id"].as_str(),
        Some(child_id)
    );
    assert_eq!(
        activity.payload["parent_tool_call_id"].as_str(),
        Some(tool_call_id)
    );
    let spawn = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.spawn")
        .expect("native started activity emits a source-authored spawn fact");
    let child = &spawn.payload["children"][0];
    assert_eq!(child["provider_session_id"].as_str(), Some(child_id));
    assert_eq!(child["parent_tool_call_id"].as_str(), Some(tool_call_id));
}

#[test]
fn delegation_codex_collab_spawn_item_emits_spawn_fact() {
    let dir = tempfile::tempdir().unwrap();
    let parent_id = "019e0000-0000-7000-8000-000000000001";
    let child_id = "019e0000-0000-7000-8000-000000000002";
    let path = dir.path().join(format!("rollout-{parent_id}.jsonl"));
    std::fs::write(
        &path,
        include_str!("../../../tests/fixtures/golden/codex/rollout-spawn.jsonl"),
    )
    .unwrap();

    let result = parse_session_file(&path, 0).unwrap();
    let spawns: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "delegation.spawn")
        .collect();
    assert_eq!(spawns.len(), 1, "only the spawn_agent call spawns a child");
    let child = &spawns[0].payload["children"][0];
    assert_eq!(child["provider_session_id"].as_str(), Some(child_id));
    assert_eq!(child["parent_tool_call_id"].as_str(), Some("call_spawn1"));
    assert_eq!(child["metadata"]["model"].as_str(), Some("gpt-5.5"));
    // The fixture reverses the receiver descriptors relative to the ids.
    assert_eq!(child["metadata"]["agent_nickname"], "Ada");
    assert_eq!(child["metadata"]["agent_role"], "default");
    assert!(child["metadata"].get("prompt").is_none());
    let second = &spawns[0].payload["children"][1];
    assert_eq!(second["metadata"]["agent_nickname"], "Grace");
    assert_eq!(second["metadata"]["agent_role"], "reviewer");
}

#[test]
fn test_antigravity_multi_tool_call_planner_pairs_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "11111111-1111-4111-8111-111111111111";
    let lines = [
        serde_json::json!({
            "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [
                {"name": "grep_search", "args": {"Query": "a"}},
                {"name": "view_file", "args": {"Path": "b"}}
            ]
        })
        .to_string(),
        serde_json::json!({
            "step_index": 1, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z", "content": "grep output"
        })
        .to_string(),
        serde_json::json!({
            "step_index": 2, "source": "MODEL", "type": "VIEW_FILE", "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z", "content": "file output"
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    // 2 calls + 2 results
    let tool_results: Vec<_> = result
        .events
        .iter()
        .filter(|e| e.role == Role::Tool)
        .collect();
    assert_eq!(tool_results.len(), 2);
    // Queue order: first result pairs to first call, second to second.
    assert_eq!(
        tool_results[0].tool_call_id.as_deref(),
        Some("antigravity-0-0")
    );
    assert_eq!(
        tool_results[1].tool_call_id.as_deref(),
        Some("antigravity-0-1")
    );
}

#[test]
fn test_antigravity_invoke_subagent_emits_child_fact_without_following_log_uri() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "66666666-6666-4666-8666-666666666666";
    let first_child = json!({
        "conversationId": "77777777-7777-4777-8777-777777777777",
        "logAbsoluteUri": "file:///private/child.log",
        "workspaceUris": ["file:///private/workspace"]
    });
    let second_child = json!({
        "conversationId": "88888888-8888-4888-8888-888888888888",
        "logAbsoluteUri": "file:///private/second-child.log"
    });
    let output = format!(
        "Child launched: {} {first_child} {second_child}",
        "native evidence ".repeat(500)
    );
    let lines = [
        serde_json::json!({
            "step_index": 10, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "INVOKE_SUBAGENT", "args": {"prompt": "inspect"}}]
        })
        .to_string(),
        serde_json::json!({
            "step_index": 11, "source": "MODEL", "type": "INVOKE_SUBAGENT", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z",
            "content": output
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let fact = result
        .provider_facts
        .iter()
        .find(|fact| fact.kind == "delegation.spawn")
        .expect("INVOKE_SUBAGENT result emits a spawn fact");
    let child = fact
        .payload
        .get("children")
        .and_then(Value::as_array)
        .and_then(|children| children.first())
        .expect("child observation");
    assert_eq!(
        child.get("provider_session_id").and_then(Value::as_str),
        Some("77777777-7777-4777-8777-777777777777")
    );
    assert_eq!(
        child
            .get("metadata")
            .and_then(|metadata| metadata.get("logAbsoluteUri"))
            .and_then(Value::as_str),
        Some("file:///private/child.log")
    );
    assert_eq!(
        fact.payload["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["provider_session_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "77777777-7777-4777-8777-777777777777",
            "88888888-8888-4888-8888-888888888888"
        ]
    );
    for child in fact.payload["children"].as_array().unwrap() {
        assert_eq!(
            child["parent_tool_call_id"].as_str(),
            Some("antigravity-10-0")
        );
    }
    assert!(result
        .events
        .iter()
        .any(|event| event.tool_output_text.as_deref() == Some(output.as_str())));
}

#[test]
fn test_antigravity_swarm_add_emits_child_spawn_facts_and_ignores_non_add_actions() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "11111111-1111-4111-8111-111111111111";
    let add_with_ws = json!({
        "status": "added",
        "name": "data-worker",
        "model": "gemini-2.5-pro",
        "model_display_name": "Gemini 2.5 Pro",
        "conversation_id": "22222222-2222-4222-8222-222222222222",
        "workspace": "/tmp/worktrees/swarm-data-worker",
        "open_board": "Run /swarm board",
        "note": "Long coordinator instruction prose that should stay out of compact spawn metadata."
    });
    let add_inherit = json!({
        "status": "added",
        "name": "monitor",
        "model": "gemini-2.5-pro",
        "conversation_id": "33333333-3333-4333-8333-333333333333"
    });
    let batch_add = json!({
        "members": [
            {
                "name": "coordinator-echo",
                "model": "gemini-2.5-pro",
                "conversation_id": conversation_id
            },
            {
                "name": "worker-1",
                "model": "gemini-2.5-pro",
                "conversation_id": "44444444-4444-4444-8444-444444444444"
            },
            {
                "name": "worker-2",
                "model": "gemini-2.5-pro",
                "conversation_id": "55555555-5555-4555-8555-555555555555"
            }
        ]
    });
    let status_result = json!({
        "title": "Sample Swarm",
        "members": [
            {
                "name": "data-worker",
                "role": "worker",
                "conversation_id": "99999999-9999-4999-8999-999999999999",
                "state": "working"
            }
        ]
    });
    let kill_result = json!({
        "status": "killed",
        "name": "data-worker",
        "conversation_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
    });
    let lines = [
        serde_json::json!({
            "step_index": 20, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [
                {"name": "swarm", "args": {"action": "title", "title": "Sample Swarm"}},
                {"name": "swarm", "args": {"action": "add", "name": "data-worker", "workspace": "share"}},
                {"name": "swarm", "args": {"action": "add", "name": "monitor"}},
                {"name": "swarm", "args": {"action": "add", "name": "worker", "n": 2}},
                {"name": "swarm", "args": {"action": "status"}},
                {"name": "swarm", "args": {"action": "kill", "name": "data-worker"}}
            ]
        })
        .to_string(),
        serde_json::json!({
            "step_index": 21, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z",
            "content": r#"{"status":"titled","title":"Sample Swarm"}"#
        })
        .to_string(),
        serde_json::json!({
            "step_index": 22, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z",
            "content": format!("Created At: 2026-05-21T18:27:42-04:00\nCompleted At: 2026-05-21T18:27:44-04:00\n{add_with_ws}")
        })
        .to_string(),
        serde_json::json!({
            "step_index": 23, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:45Z",
            "content": add_inherit.to_string()
        })
        .to_string(),
        serde_json::json!({
            "step_index": 24, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:46Z",
            "content": batch_add.to_string()
        })
        .to_string(),
        serde_json::json!({
            "step_index": 25, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:47Z",
            "content": status_result.to_string()
        })
        .to_string(),
        serde_json::json!({
            "step_index": 26, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-05-21T22:27:48Z",
            "content": kill_result.to_string()
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let spawn_facts: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "delegation.spawn")
        .collect();
    assert_eq!(
        spawn_facts.len(),
        3,
        "only swarm add results emit spawn facts"
    );

    let first = &spawn_facts[0].payload["children"][0];
    assert_eq!(
        first["provider_session_id"].as_str(),
        Some("22222222-2222-4222-8222-222222222222")
    );
    assert_eq!(
        first["parent_tool_call_id"].as_str(),
        Some("antigravity-20-1")
    );
    assert_eq!(first["metadata"]["name"].as_str(), Some("data-worker"));
    assert_eq!(first["metadata"]["role"].as_str(), Some("swarm"));
    assert_eq!(first["metadata"]["model"].as_str(), Some("gemini-2.5-pro"));
    assert!(first["metadata"].get("note").is_none());
    assert!(first["metadata"].get("open_board").is_none());

    let second = &spawn_facts[1].payload["children"][0];
    assert_eq!(
        second["provider_session_id"].as_str(),
        Some("33333333-3333-4333-8333-333333333333")
    );
    assert_eq!(
        second["parent_tool_call_id"].as_str(),
        Some("antigravity-20-2")
    );
    assert_eq!(second["metadata"]["name"].as_str(), Some("monitor"));

    let batch_ids: Vec<&str> = spawn_facts[2].payload["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["provider_session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        batch_ids,
        vec![
            "44444444-4444-4444-8444-444444444444",
            "55555555-5555-4555-8555-555555555555"
        ]
    );
    assert_eq!(
        spawn_facts[2].payload["children"][0]["parent_tool_call_id"].as_str(),
        Some("antigravity-20-3")
    );
}

#[test]
fn test_antigravity_result_without_planner_stays_unpaired() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "22222222-2222-4222-8222-222222222222";
    let lines = [serde_json::json!({
        "step_index": 0, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
        "created_at": "2026-05-21T22:27:43Z", "content": "orphan result, no planner before it"
    })
    .to_string()];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
    assert_eq!(tool.tool_call_id, None);
}

#[test]
fn test_antigravity_planner_emits_assistant_text_before_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "77777777-7777-4777-8777-777777777777";
    let lines = [
        serde_json::json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": "2026-12-05T20:40:00Z",
            "content": "<USER_REQUEST>\nWhy did it memorize?\n</USER_REQUEST>"
        })
        .to_string(),
        serde_json::json!({
            "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-12-05T20:40:05Z",
            "thinking": "Answer clearly and edit the file.",
            "content": "Here is the full answer.\n\n### 1. Memorization\nLooping over one path hurts.",
            "tool_calls": [{"name": "edit_file", "args": {"Path": "/repo/a.py"}}]
        })
        .to_string(),
        serde_json::json!({
            "step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "created_at": "2026-12-05T20:40:06Z",
            "content": "Edited /repo/a.py"
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let raw_types: Vec<&str> = result.events.iter().map(|e| e.raw_type.as_str()).collect();
    assert_eq!(
        raw_types,
        vec![
            "antigravity_user",
            "antigravity_thinking",
            "antigravity_assistant",
            "antigravity_tool_call",
            "antigravity_tool_result",
        ]
    );
    let assistant = &result.events[2];
    assert_eq!(assistant.item.phase, Some(Phase::Commentary));
    assert_eq!(
        assistant.content_text.as_deref(),
        Some("Here is the full answer.\n\n### 1. Memorization\nLooping over one path hurts.")
    );
    // Only the first event emitted for step 1 carries the raw_line payload.
    assert!(result.events[1].raw_line.is_some());
    assert!(result.events[2].raw_line.is_none());
    assert!(result.events[3].raw_line.is_none());
    // Tool result still pairs with the tool call emitted on step 1.
    assert_eq!(
        result.events[4].tool_call_id.as_deref(),
        Some("antigravity-1-0")
    );
}

#[test]
fn test_antigravity_interleaving_record_clears_pending() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "33333333-3333-4333-8333-333333333333";
    let lines = [
        serde_json::json!({
            "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
        })
        .to_string(),
        // A user turn interleaves before any result — the call had no result.
        serde_json::json!({
            "step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z",
            "content": "<USER_REQUEST>\nnevermind\n</USER_REQUEST>"
        })
        .to_string(),
        // A later result must NOT steal the cleared call id.
        serde_json::json!({
            "step_index": 2, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z", "content": "late result"
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
    assert_eq!(tool.tool_call_id, None);
}

#[test]
fn test_antigravity_non_model_record_between_planner_and_result_clears_pending() {
    // A non-MODEL antigravity record interleaving a pending call must fail closed,
    // so a later genuine result does not steal the call id.
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "55555555-5555-4555-8555-555555555555";
    let lines = [
        serde_json::json!({
            "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
        })
        .to_string(),
        // A SYSTEM record interleaves (not a MODEL tool result).
        serde_json::json!({
            "step_index": 1, "source": "SYSTEM", "type": "CHECKPOINT", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z", "content": "checkpoint saved"
        })
        .to_string(),
        serde_json::json!({
            "step_index": 2, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z", "content": "late result"
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
    assert_eq!(tool.tool_call_id, None);
}

#[test]
fn test_antigravity_result_at_wrong_step_does_not_pair() {
    // A MODEL result whose step_index is not the expected next step must not pair,
    // and must clear pending so nothing else pairs to it either.
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "66666666-6666-4666-8666-666666666666";
    let lines = [
        serde_json::json!({
            "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
        })
        .to_string(),
        // Result jumps to step 5 (expected was 1) — treat as non-adjacent.
        serde_json::json!({
            "step_index": 5, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:44Z", "content": "far result"
        })
        .to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

    let result = parse_session_file(&path, 0).unwrap();
    let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
    assert_eq!(tool.tool_call_id, None);
}

#[test]
fn test_antigravity_seeds_pending_across_resume_offset() {
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "44444444-4444-4444-8444-444444444444";
    let planner = serde_json::json!({
        "step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
        "created_at": "2026-05-21T22:27:42Z",
        "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
    })
    .to_string();
    let result_line = serde_json::json!({
        "step_index": 6, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
        "created_at": "2026-05-21T22:27:43Z", "content": "result in the next batch"
    })
    .to_string();
    let path =
        write_antigravity_transcript(dir.path(), conversation_id, &[planner.clone(), result_line]);

    // Resume offset lands right after the planner line — simulating the shipper
    // having already acked the planner in a prior batch.
    let resume_offset = (planner.len() + 1) as u64;
    let result = parse_session_file(&path, resume_offset).unwrap();

    let tool = result
        .events
        .iter()
        .find(|e| e.role == Role::Tool)
        .expect("result event present in resumed batch");
    assert_eq!(tool.tool_call_id.as_deref(), Some("antigravity-5-0"));
}

/// (tool_call_id, tool_name, tool_output_text) of every tool result event.
fn antigravity_result_rows(
    events: &[ParsedEvent],
) -> Vec<(Option<String>, Option<String>, Option<String>)> {
    events
        .iter()
        .filter(|e| e.role == Role::Tool)
        .map(|e| {
            (
                e.tool_call_id.clone(),
                e.tool_name.clone(),
                e.tool_output_text.clone(),
            )
        })
        .collect()
}

#[test]
fn test_antigravity_split_at_every_record_boundary_pairs_like_an_unsplit_parse() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/antigravity_split/transcript_full.jsonl");
    let raw = std::fs::read_to_string(&fixture).unwrap();
    let lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let path =
        write_antigravity_transcript(dir.path(), "55555555-5555-4555-8555-555555555555", &lines);
    let whole = parse_session_file(&path, 0).unwrap();
    let expected = antigravity_result_rows(&whole.events);
    // Every result is paired to a call in the unsplit parse.
    assert_eq!(expected.len(), 5);
    assert!(expected
        .iter()
        .all(|(id, name, _)| id.is_some() && name.is_some()));

    // The shipper resumes at a record boundary: parse the head as an earlier
    // pass saw it, then resume at the boundary and compare with the whole.
    let mut offset = 0u64;
    for k in 1..lines.len() {
        offset += lines[k - 1].len() as u64 + 1;
        let head_dir = tempfile::tempdir().unwrap();
        let head_path = write_antigravity_transcript(
            head_dir.path(),
            "55555555-5555-4555-8555-555555555555",
            &lines[..k],
        );
        let head = parse_session_file(&head_path, 0).unwrap();
        let tail = parse_session_file(&path, offset).unwrap();
        let mut combined = antigravity_result_rows(&head.events);
        combined.extend(antigravity_result_rows(&tail.events));
        assert_eq!(combined, expected, "split after record {k} (byte {offset})");
    }
}

/// A steer sent while a step runs is stamped before that step's results but
/// written after them. Every row is timed no earlier than the step before it,
/// so time order is step order, and a parse resumed at any record boundary
/// (the shipper's and the host's envelopes) times every row as a whole parse
/// does.
#[test]
fn test_antigravity_steer_is_timed_in_step_order_across_every_split() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden/antigravity/steer.jsonl");
    let raw = std::fs::read_to_string(&fixture).unwrap();
    let lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let conversation_id = "66666666-6666-4666-8666-666666666666";
    let dir = tempfile::tempdir().unwrap();
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);
    let timed = |events: &[ParsedEvent]| {
        events
            .iter()
            .map(|event| (event.uuid.clone(), event.timestamp))
            .collect::<Vec<_>>()
    };
    let whole = timed(&parse_session_file(&path, 0).unwrap().events);
    assert!(
        whole.windows(2).all(|pair| pair[0].1 <= pair[1].1),
        "rows must be timed in step order: {whole:?}"
    );
    let steer = whole
        .iter()
        .find(|(uuid, _)| uuid == "antigravity-step-4-user")
        .expect("steer row");
    assert_eq!(steer.1.to_rfc3339(), "2026-12-10T16:20:55+00:00");

    let mut offset = 0u64;
    for k in 1..lines.len() {
        offset += lines[k - 1].len() as u64 + 1;
        let head_dir = tempfile::tempdir().unwrap();
        let head_path = write_antigravity_transcript(head_dir.path(), conversation_id, &lines[..k]);
        let mut combined = timed(&parse_session_file(&head_path, 0).unwrap().events);
        combined.extend(timed(&parse_session_file(&path, offset).unwrap().events));
        assert_eq!(combined, whole, "split after record {k} (byte {offset})");
    }
}

/// One conversation ran twice at once and both runs wrote one transcript
/// under overlapping step indexes (`golden/antigravity/branched.jsonl`). A
/// parse resumed at any record boundary, as the shipper's and the host's
/// envelopes are, gives every row the id, time and call pairing a whole parse
/// gives it, so no page or rebuild changes which row a reused index names.
#[test]
fn test_antigravity_reused_steps_name_rows_alike_across_every_split() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/golden/antigravity/branched.jsonl");
    let raw = std::fs::read_to_string(&fixture).unwrap();
    let lines: Vec<String> = raw.lines().map(str::to_string).collect();
    let conversation_id = "88888888-8888-4888-8888-888888888888";
    let dir = tempfile::tempdir().unwrap();
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);
    let rows = |events: &[ParsedEvent]| {
        events
            .iter()
            .map(|event| {
                (
                    event.uuid.clone(),
                    event.timestamp,
                    event.tool_call_id.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let whole = rows(&parse_session_file(&path, 0).unwrap().events);
    let ids: std::collections::HashSet<&String> = whole.iter().map(|row| &row.0).collect();
    assert_eq!(ids.len(), whole.len(), "ids repeat: {whole:?}");
    assert!(whole
        .iter()
        .any(|row| row.0 == "antigravity-step-206-tool-result"));
    assert!(whole.iter().any(
        |row| row.0.starts_with("antigravity-step-206-at-") && row.0.ends_with("-tool-result")
    ));

    let mut offset = 0u64;
    for k in 1..lines.len() {
        offset += lines[k - 1].len() as u64 + 1;
        let head_dir = tempfile::tempdir().unwrap();
        let head_path = write_antigravity_transcript(head_dir.path(), conversation_id, &lines[..k]);
        let mut combined = rows(&parse_session_file(&head_path, 0).unwrap().events);
        combined.extend(rows(&parse_session_file(&path, offset).unwrap().events));
        assert_eq!(combined, whole, "split after record {k} (byte {offset})");
    }
}

/// The second run's background-task handle can be stamped before a record of
/// the first run written ahead of it (c59e6d3d, 2026-12-07: step 8921 at
/// 21:44:49 after step 8935 at 21:44:50). It is a real call's result, not a
/// copy, and is served under its own id.
#[test]
fn test_antigravity_reused_running_handle_stamped_early_is_a_row() {
    let conversation_id = "99999999-9999-4999-8999-999999999999";
    let lines: Vec<String> = [
        r#"{"step_index":8933,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-07T21:44:33Z","content":"Created At: 2026-12-07T16:44:33-05:00\nCompleted At: 2026-12-07T16:44:35-05:00\nCommand exited with code 0."}"#,
        r#"{"step_index":8934,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-07T21:44:35Z","content":"","tool_calls":[{"name":"run_command","args":{"CommandLine":"make check-a"}}]}"#,
        r#"{"step_index":8935,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-07T21:44:50Z","content":"Created At: 2026-12-07T16:44:50-05:00\nCompleted At: 2026-12-07T16:44:53-05:00\nCommand exited with code 0."}"#,
        r#"{"step_index":8920,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-07T21:44:37Z","content":"","tool_calls":[{"name":"run_command","args":{"CommandLine":"make check-b"}}]}"#,
        r#"{"step_index":8921,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-07T21:44:49Z","content":"Created At: 2026-12-07T16:44:49-05:00\nTool is running as a background task with task id: 99999999-9999-4999-8999-999999999999/task-8921\nTask Description: make check-b"}"#,
    ]
    .iter()
    .map(|line| line.to_string())
    .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);
    let whole = parse_session_file(&path, 0).unwrap();
    let handle = whole
        .events
        .iter()
        .find(|event| event.uuid.starts_with("antigravity-step-8921-at-"))
        .expect("the second run's handle is a row");
    assert_eq!(handle.role, Role::Tool);
    assert!(handle
        .tool_call_id
        .as_deref()
        .is_some_and(|id| id.starts_with("antigravity-8920-at-")));
    // Resumed right before it, as a shipper or host envelope may be.
    let offset: u64 = lines[..4].iter().map(|line| line.len() as u64 + 1).sum();
    let tail = parse_session_file(&path, offset).unwrap();
    assert_eq!(tail.events.len(), 1);
    assert_eq!(tail.events[0].uuid, handle.uuid);
}

#[test]
fn test_antigravity_result_header_is_stripped_and_background_form_survives() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/antigravity_split/transcript_full.jsonl");
    let lines: Vec<String> = std::fs::read_to_string(&fixture)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let path =
        write_antigravity_transcript(dir.path(), "55555555-5555-4555-8555-555555555555", &lines);
    let rows = antigravity_result_rows(&parse_session_file(&path, 0).unwrap().events);
    let outputs: Vec<&str> = rows.iter().map(|r| r.2.as_deref().unwrap()).collect();
    assert!(outputs[0].starts_with("Tool is running as a background task"));
    assert!(outputs[1].starts_with("Showing lines 1-3 of 3"));
    assert!(outputs
        .iter()
        .all(|o| !o.contains("Created At:") && !o.contains("Completed At:")));
}

#[test]
fn test_non_tool_events_have_no_tool_call_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello"}}"#,
            r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Hi"}]}}"#,
        ],
    );

    let result = parse_session_file(&path, 0).unwrap();
    assert_eq!(result.events.len(), 2);
    assert!(result.events[0].tool_call_id.is_none());
    assert!(result.events[1].tool_call_id.is_none());
}

// === Phase 0 characterization: dynamic-workflow journal.jsonl ===

fn workflow_fixture_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("workflows")
        .join("claude")
}

#[test]
fn baseline_workflow_journal_parses_to_zero_events_with_source_lines() {
    // BASELINE (to be inverted in Phase 1): journal.jsonl carries only
    // {type:"started"|"result"} ledger lines — no role events — but the parser
    // still emits source_lines for them. The shipper only skips when BOTH
    // events AND source_lines are empty, so today this ships as a 0-event
    // session that then pollutes the timeline.
    let journal = workflow_fixture_root()
        .join("11111111-2222-3333-4444-555555555555")
        .join("subagents")
        .join("workflows")
        .join("wf_testrun01")
        .join("journal.jsonl");
    assert!(
        journal.exists(),
        "fixture journal missing: {}",
        journal.display()
    );

    let result = parse_session_file(&journal, 0).unwrap();
    assert_eq!(result.events.len(), 0, "journal has no role events");
    assert!(
        !result.source_lines.is_empty(),
        "BASELINE: journal still produces source lines, so the shipper does not skip it"
    );
    // No timestamps in the ledger -> no started/ended bounds.
    assert!(result.metadata.started_at.is_none());
    assert!(!result.metadata.is_sidechain);
}

#[test]
fn workflow_agent_transcript_resolves_to_parent_subagent() {
    // INVARIANT: agent-*.jsonl resolves to the parent via per-line
    // isSidechain + sessionId, regardless of phase.
    let agent = workflow_fixture_root()
        .join("11111111-2222-3333-4444-555555555555")
        .join("subagents")
        .join("workflows")
        .join("wf_testrun01")
        .join("agent-a049eaf15e4dbcae3.jsonl");
    assert!(
        agent.exists(),
        "fixture agent file missing: {}",
        agent.display()
    );

    let result = parse_session_file(&agent, 0).unwrap();
    assert!(result.metadata.is_sidechain);
    assert_eq!(
        result.metadata.forked_from_session_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(
        result.metadata.subagent_id.as_deref(),
        Some("a049eaf15e4dbcae3")
    );
    // Its own session id is path-derived, not the parent's.
    assert_ne!(
        result.metadata.session_id,
        "11111111-2222-3333-4444-555555555555"
    );
}

#[test]
fn workflow_agent_carries_run_id_and_attribution() {
    // Phase 2 (P2): workflow_run_id comes from the path; attribution_agent /
    // attribution_skill come from the assistant lines.
    let agent = workflow_fixture_root()
        .join("11111111-2222-3333-4444-555555555555")
        .join("subagents")
        .join("workflows")
        .join("wf_testrun01")
        .join("agent-a049eaf15e4dbcae3.jsonl");
    let result = parse_session_file(&agent, 0).unwrap();
    assert_eq!(
        result.metadata.workflow_run_id.as_deref(),
        Some("wf_testrun01")
    );
    assert_eq!(
        result.metadata.attribution_agent.as_deref(),
        Some("workflow-subagent")
    );
    assert_eq!(
        result.metadata.attribution_skill.as_deref(),
        Some("deep-research")
    );
}

#[test]
fn non_workflow_session_has_no_run_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "test-session.jsonl",
        &[
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hi"}}"#,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    assert!(result.metadata.workflow_run_id.is_none());
    assert!(result.metadata.attribution_agent.is_none());
}

#[test]
fn a_bounded_parse_stops_at_the_captured_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut body = String::new();
    for index in 0..5 {
        body.push_str(&format!(
            "{{\"type\":\"user\",\"uuid\":\"u{index}\",\"timestamp\":\"2026-01-01T00:00:0{index}Z\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"line {index}\"}}]}}}}\n"
        ));
    }
    std::fs::write(&path, &body).unwrap();
    let cut: u64 = body.lines().take(3).map(|line| line.len() as u64 + 1).sum();

    let bounded = parse_session_file_bounded(&path, 0, Some(cut), None).unwrap();
    let full = parse_session_file(&path, 0).unwrap();

    assert_eq!(
        bounded.events.len(),
        3,
        "a bounded parse must stop at the captured range"
    );
    assert_eq!(
        full.events.len(),
        5,
        "an unbounded parse still reads the file"
    );
    assert!(bounded.last_good_offset <= cut);
    assert_eq!(full.last_good_offset, body.len() as u64);
}

#[test]
fn claude_nested_subagent_spawn_depth_two_and_dynamic_metadata() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let subagents_dir = dir
        .path()
        .join("11111111-2222-3333-4444-555555555555")
        .join("subagents");
    fs::create_dir_all(&subagents_dir).unwrap();
    let transcript = subagents_dir.join("agent-child99.jsonl");
    let meta = subagents_dir.join("agent-child99.meta.json");
    fs::write(
        &meta,
        r#"{"agentType":"code-reviewer","description":"Nested grandchild","model":"claude-sonnet-4-6","pickedEffortModel":"claude-opus-5","isFork":true,"parentAgentId":"agent-parent1","spawnDepth":2,"finished":true}"#,
    )
    .unwrap();
    fs::write(
        &transcript,
        concat!(
            r#"{"type":"user","isSidechain":true,"agentId":"child99","sessionId":"11111111-2222-3333-4444-555555555555","timestamp":"2026-11-14T10:00:00Z","cwd":"/work/initial","gitBranch":"main","message":{"role":"user","content":"Review diff"}}"#,
            "\n",
            r#"{"type":"assistant","isSidechain":true,"agentId":"child99","sessionId":"11111111-2222-3333-4444-555555555555","timestamp":"2026-11-14T10:00:05Z","cwd":"/work/worktree-a","gitBranch":"feat/subagent-fix","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"thinking","thinking":"","signature":"sig123"},{"type":"text","text":"Looks good."}],"usage":{"input_tokens":10,"output_tokens":20}}}"#,
            "\n"
        ),
    )
    .unwrap();

    let result = parse_session_file(&transcript, 0).unwrap();
    assert_eq!(result.metadata.cwd.as_deref(), Some("/work/worktree-a"));
    assert_eq!(
        result.metadata.git_branch.as_deref(),
        Some("feat/subagent-fix")
    );
    assert_eq!(
        result.metadata.parent_provider_session_id.as_deref(),
        Some("agent-parent1")
    );
    assert_eq!(result.metadata.subagent_depth, Some(2));
    assert_eq!(
        result.metadata.subagent_name.as_deref(),
        Some("Nested grandchild")
    );

    let meta_fact = result
        .provider_facts
        .iter()
        .find(|f| f.kind == "delegation.metadata")
        .expect("offset-0 parse should emit delegation.metadata");
    assert_eq!(meta_fact.payload["metadata"]["agent_type"], "code-reviewer");
    assert_eq!(meta_fact.payload["metadata"]["model"], "claude-opus-5");
    assert_eq!(meta_fact.payload["metadata"]["is_fork"], true);
    assert_eq!(
        meta_fact.payload["metadata"]["parent_agent_id"],
        "agent-parent1"
    );
    assert_eq!(meta_fact.payload["metadata"]["spawn_depth"], 2);
    assert_eq!(meta_fact.payload["metadata"]["finished"], true);

    let thinking_fact = result
        .provider_facts
        .iter()
        .find(|f| f.kind == "step.thinking")
        .expect("signature-only thinking should emit withheld step.thinking");
    assert_eq!(thinking_fact.payload["withheld"], true);
    assert!(result
        .events
        .iter()
        .any(|ev| ev.raw_type == "claude_thinking"
            && ev.content_text.is_none()
            && ev.item == ItemFacts::reasoning(Visibility::Withheld)));
}

/// A tool-result line shaped like a real Antigravity `view_file` of an image:
/// the text only says a binary file was shown; the pixels are a local file
/// named by `media[].uri`.
fn antigravity_image_line(step: u64, uri: &str) -> String {
    format!(
        r#"{{"step_index":{step},"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-10T18:07:18Z","content":"Created At: 2026-11-10T13:07:18-05:00\nCompleted At: 2026-11-10T13:07:18-05:00\nShowing binary file of type image/jpeg","media":[{{"mime_type":"image/jpeg","uri":"{uri}"}}]}}"#
    )
}

const FAKE_JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1, 2, 3,
];

/// `<tmp>/brain/<id>/.system_generated/logs/transcript_full.jsonl` with the
/// given lines, and the conversation directory.
fn antigravity_media_fixture(temp: &tempfile::TempDir, lines: &[String]) -> (PathBuf, PathBuf) {
    let conversation = temp
        .path()
        .join("brain")
        .join("57781a55-2360-4650-b183-5ec341e31de2");
    let transcript = conversation
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
    (transcript, conversation)
}

fn write_media(conversation: &Path, name: &str, bytes: &[u8]) -> String {
    let dir = conversation.join(".system_generated/logs/media");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    format!("file://{}", path.display())
}

#[test]
fn antigravity_tool_result_image_becomes_a_media_object_on_its_line() {
    let temp = tempfile::tempdir().unwrap();
    let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
    let uri = write_media(&conversation, "step_132_media_0.jpg", FAKE_JPEG);
    let line = antigravity_image_line(132, &uri);
    std::fs::write(&transcript, format!("{line}\n")).unwrap();

    let result = parse_session_file(&transcript, 0).unwrap();
    assert_eq!(result.media_objects.len(), 1);
    let media = &result.media_objects[0];
    assert_eq!(media.source_offset, 0);
    assert_eq!(media.mime_type, "image/jpeg");
    assert_eq!(media.bytes, FAKE_JPEG);
    assert_eq!(media.byte_size, FAKE_JPEG.len());
    assert_eq!(
        media.sha256,
        format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(FAKE_JPEG))
    );
    // The raw line stays as written: the URI is small and is the host's key.
    assert_eq!(result.source_lines[0].raw_line, line);
    let result_event = result
        .events
        .iter()
        .find(|event| event.role == Role::Tool)
        .expect("the image result still renders as a tool result");
    assert_eq!(result_event.source_offset, 0);
    assert!(!result_event
        .tool_output_text
        .as_deref()
        .unwrap()
        .contains("image unavailable"));
}

#[test]
fn antigravity_image_that_cannot_be_read_leaves_a_note_not_a_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
    let outside = temp.path().join("secret.jpg");
    std::fs::write(&outside, FAKE_JPEG).unwrap();
    let linked = conversation.join("link.jpg");
    std::os::unix::fs::symlink(&outside, &linked).unwrap();
    let not_image = write_media(&conversation, "notes.jpg", b"plain text, not a picture");
    let lines = [
        // Deleted.
        antigravity_image_line(
            1,
            &format!(
                "file://{}/.system_generated/logs/media/gone.jpg",
                conversation.display()
            ),
        ),
        // Outside the conversation directory.
        antigravity_image_line(2, &format!("file://{}", outside.display())),
        // A symlink inside the directory to a file outside it.
        antigravity_image_line(3, &format!("file://{}", linked.display())),
        // Path traversal.
        antigravity_image_line(
            4,
            &format!("file://{}/../../../secret.jpg", conversation.display()),
        ),
        // Inside, but not an image.
        antigravity_image_line(5, &not_image),
    ];
    std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file(&transcript, 0).unwrap();
    assert!(result.media_objects.is_empty());
    let notes: Vec<_> = result
        .events
        .iter()
        .filter(|event| event.role == Role::Tool)
        .map(|event| event.tool_output_text.clone().unwrap())
        .collect();
    assert_eq!(notes.len(), 5);
    for (note, name) in notes.iter().zip([
        "gone.jpg",
        "secret.jpg",
        "link.jpg",
        "secret.jpg",
        "notes.jpg",
    ]) {
        assert!(
            note.ends_with(&format!("[image unavailable: {name}]")),
            "{note}"
        );
    }
}

#[test]
fn antigravity_image_only_message_shows_no_provider_wrapper() {
    let temp = tempfile::tempdir().unwrap();
    let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
    let uri = write_media(&conversation, "uploaded_media_1.jpg", FAKE_JPEG);
    let line = |media: &str| {
        format!(
            r#"{{"step_index":1262,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-29T17:44:44Z","content":"<USER_REQUEST>\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /x/uploaded_media_1.jpg\n</ADDITIONAL_METADATA>"{media}}}"#
        ) + "\n"
    };
    std::fs::write(
        &transcript,
        line(&format!(
            r#","media":[{{"mime_type":"image/jpeg","uri":"{uri}"}}]"#
        )),
    )
    .unwrap();
    let result = parse_session_file(&transcript, 0).unwrap();
    assert_eq!(result.events.len(), 1);
    assert_eq!(
        result.events[0].content_text.as_deref(),
        Some("[image attached: image/jpeg]")
    );
    assert_eq!(result.media_objects.len(), 1);

    // With no image to stand for it, the record is kept as written.
    std::fs::write(&transcript, line("")).unwrap();
    let bare = parse_session_file(&transcript, 0).unwrap();
    assert!(bare.events[0]
        .content_text
        .as_deref()
        .unwrap()
        .starts_with("<USER_REQUEST>"));
}

#[test]
fn antigravity_image_reaches_a_host_that_holds_only_the_shipped_bytes() {
    use crate::pipeline::source::{CapturingWitness, SourceBytes};
    let temp = tempfile::tempdir().unwrap();
    let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
    let uri = write_media(&conversation, "step_132_media_0.jpg", FAKE_JPEG);
    std::fs::write(&transcript, antigravity_image_line(132, &uri) + "\n").unwrap();

    let source = FileSource::named(&transcript, &transcript);
    let capturing = CapturingWitness::new(&transcript, Utc::now());
    let laptop = parse_source(&source, &capturing, 0, None, None).unwrap();
    let mut captured = capturing.finish(SourceBytes::identity(&source).clone());
    assert_eq!(laptop.media_objects.len(), 1);
    let sha = laptop.media_objects[0].sha256.clone();
    assert_eq!(captured.media_files.get(&uri), Some(&sha));
    // The fact is what travels; the bytes ride as media.
    let shipped: crate::pipeline::source::CapturedWitness =
        serde_json::from_value(serde_json::to_value(&captured).unwrap()).unwrap();
    assert_eq!(shipped.media_files, captured.media_files);
    captured.media.insert(sha.clone(), FAKE_JPEG.to_vec());

    // The host has neither the file nor the brain directory.
    std::fs::remove_dir_all(&conversation).unwrap();
    let host_source = crate::pipeline::source::MemorySource::new(
        SourceBytes::identity(&source).clone(),
        (antigravity_image_line(132, &uri) + "\n").into_bytes(),
    );
    let host = parse_source(&host_source, &captured, 0, None, None).unwrap();
    assert_eq!(host.media_objects.len(), 1);
    assert_eq!(host.media_objects[0].sha256, sha);
    assert_eq!(host.media_objects[0].bytes, FAKE_JPEG);

    // Without the shipped bytes the host says so instead of inventing an image.
    let bare = parse_source(
        &host_source,
        &crate::pipeline::source::NoWitness,
        0,
        None,
        None,
    )
    .unwrap();
    assert!(bare.media_objects.is_empty());
    assert!(bare.events[0]
        .tool_output_text
        .as_deref()
        .unwrap()
        .ends_with("[image unavailable: step_132_media_0.jpg]"));
}

/// Parse `body` as `provider` both ways the parser can read it: buffered,
/// and streamed (a span over the large-file threshold, padded with blank
/// lines that parse to nothing).
fn parse_both_ways(name: &str, provider: &str, body: &[u8]) -> Vec<(ParseResult, u64)> {
    let dir = tempfile::tempdir().unwrap();
    // Blank lines of 1 KiB: a million one-byte ones took 10 s to read in a debug build.
    let blank = [" ".repeat(1023).as_bytes(), b"\n"].concat();
    let mut padded = body.to_vec();
    padded.extend(blank.repeat(LARGE_FILE_THRESHOLD as usize / blank.len() + 1));
    [body.to_vec(), padded]
        .into_iter()
        .map(|bytes| {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            (
                parse_session_file_with_provider(&path, 0, Some(provider)).unwrap(),
                bytes.len() as u64,
            )
        })
        .collect()
}

fn texts(result: &ParseResult) -> Vec<String> {
    result
        .events
        .iter()
        .filter_map(|event| event.content_text.clone())
        .collect()
}

#[test]
fn a_line_that_is_not_utf8_is_passed_over_and_later_lines_still_parse() {
    let mut body = br#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"before"}}"#.to_vec();
    body.push(b'\n');
    body.extend_from_slice(br#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{"content":"bad "#);
    body.extend_from_slice(&[0xff, 0xfe, 0xc3]);
    body.extend_from_slice(b"\"}}\n");
    body.extend_from_slice(br#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:02Z","message":{"content":"after"}}"#);
    body.push(b'\n');
    for (result, length) in parse_both_ways(
        "019c638d-0000-0000-0000-0000000000c1.jsonl",
        "claude",
        &body,
    ) {
        assert_eq!(result.last_good_offset, length);
        let texts = texts(&result);
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(texts[0], "before");
        assert!(
            texts[1].starts_with("A transcript line that was not valid text"),
            "{texts:?}"
        );
        assert_eq!(texts[2], "after");
        let notice = &result.events[1];
        assert_eq!(notice.role, Role::System);
        assert_eq!(notice.raw_type, UNREADABLE_LINE_TYPE);
        assert_eq!(notice.source_offset, 94);
    }
}

#[test]
fn a_malformed_pi_line_is_passed_over_and_later_lines_still_parse() {
    let body = [
        r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00.000Z","cwd":"/tmp/pi"}"#,
        r#"{"type":"message","id":"user-0001","parentId":null,"timestamp":"2026-09-07T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"first prompt"}]}}"#,
        r#"{"type":"message","id":"user-0002","parentId":"user-0001","timestamp":"2026-09-07T00:00:02.000Z","message":{"role":"#,
        r#"{"type":"message","id":"assistant-0001","parentId":"user-0001","timestamp":"2026-09-07T00:00:03.000Z","message":{"role":"assistant","content":[{"type":"text","text":"still here"}],"stopReason":"stop"}}"#,
    ]
    .join("\n")
        + "\n";
    for (result, length) in parse_both_ways(
        "2026-09-07T00-00-00-000Z_aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl",
        "pi",
        body.as_bytes(),
    ) {
        assert_eq!(result.last_good_offset, length);
        let texts = texts(&result);
        assert!(
            texts.iter().any(|t| t.contains("first prompt")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("still here")), "{texts:?}");
    }
}

#[test]
fn a_malformed_cursor_transcript_line_is_passed_over_and_later_lines_still_parse() {
    let body = [
        r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<user_query>first</user_query>"}]}}"#,
        r#"{"role":"assistant","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"te"#,
        r#"{"role":"assistant","timestamp":"2026-07-20T14:00:02Z","message":{"content":[{"type":"text","text":"second"}]}}"#,
    ]
    .join("\n")
        + "\n";
    for (result, length) in parse_both_ways(
        "019c638d-0000-0000-0000-0000000000c2.jsonl",
        "cursor",
        body.as_bytes(),
    ) {
        assert_eq!(result.last_good_offset, length);
        assert_eq!(
            texts(&result),
            vec!["first".to_string(), "second".to_string()]
        );
    }
}

#[test]
fn the_skipped_record_stand_in_is_one_notice_for_every_provider() {
    let skipped = crate::raw_records::SkippedRecord {
        start: 0,
        end: 3 * 1024 * 1024,
    };
    let body = skipped.bytes(skipped.start, skipped.end);
    for provider in ["claude", "codex", "cursor", "pi", "omp", "antigravity"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("019c638d-0000-0000-0000-0000000000c3.jsonl");
        std::fs::write(&path, &body).unwrap();
        let result = parse_session_file_with_provider(&path, 0, Some(provider));
        if provider == "omp" {
            // OMP refuses a file without its session header before any line.
            assert!(result.is_err());
            continue;
        }
        let result = result.unwrap();
        assert_eq!(result.last_good_offset, body.len() as u64, "{provider}");
        assert_eq!(result.events.len(), 1, "{provider}: {:?}", texts(&result));
        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("A transcript record too large to sync (3.0 MiB) was skipped. The rest of this session synced normally.")
        );
    }
}

// ---------------------------------------------------------------------------
// Context compaction
// ---------------------------------------------------------------------------

/// Claude's real shape (441 compactions, 2026-12-10): the marker, then
/// attachment rows chained under it by `parentUuid`, then the summary.
const CLAUDE_COMPACTION: &[&str] = &[
    r#"{"type":"user","uuid":"u0","parentUuid":null,"timestamp":"2026-12-10T10:00:00Z","message":{"role":"user","content":"start"}}"#,
    r#"{"type":"system","subtype":"compact_boundary","uuid":"m1","parentUuid":null,"logicalParentUuid":"u0","content":"Conversation compacted","timestamp":"2026-12-10T10:00:01Z","compactMetadata":{"trigger":"auto","preTokens":167000,"postTokens":9100,"durationMs":41000}}"#,
    r#"{"type":"attachment","uuid":"a1","parentUuid":"m1","timestamp":"2026-12-10T10:00:01Z","attachment":{"type":"date"}}"#,
    r#"{"type":"attachment","uuid":"a2","parentUuid":"a1","timestamp":"2026-12-10T10:00:01Z","attachment":{"type":"session_context"}}"#,
    r#"{"type":"attachment","uuid":"a3","parentUuid":"a2","timestamp":"2026-12-10T10:00:01Z","attachment":{"type":"instructions"}}"#,
    r#"{"type":"user","uuid":"s1","parentUuid":"a3","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"timestamp":"2026-12-10T10:00:02Z","message":{"role":"user","content":"This session is being continued from a previous conversation that ran out of context.\n\nSummary: fix the queue."}}"#,
    r#"{"type":"user","uuid":"u2","parentUuid":"s1","timestamp":"2026-12-10T10:00:03Z","message":{"role":"user","content":"carry on"}}"#,
];

fn compaction_rows(
    result: &ParseResult,
) -> Vec<(&ParsedEvent, &crate::pipeline::items::CompactionFacts)> {
    result
        .events
        .iter()
        .filter_map(|event| event.item.compaction.as_ref().map(|facts| (event, facts)))
        .collect()
}

#[test]
fn claude_compaction_pairs_marker_and_summary_by_parent_chain() {
    use crate::pipeline::items::{CompactionPart, CompactionSummary, ItemKind};
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(dir.path(), "claude-compaction.jsonl", CLAUDE_COMPACTION);
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 2, "marker and summary");
    let (marker, marker_facts) = rows[0];
    let (summary, summary_facts) = rows[1];
    assert_eq!(marker.item.kind, Some(ItemKind::Compaction));
    assert_eq!(
        marker.content_text.as_deref(),
        Some("Conversation compacted")
    );
    assert_eq!(marker_facts.key, "m1");
    assert_eq!(marker_facts.part, CompactionPart::Marker);
    assert_eq!(marker_facts.trigger.as_deref(), Some("auto"));
    assert_eq!(marker_facts.pre_tokens, Some(167_000));
    assert_eq!(marker_facts.post_tokens, Some(9_100));
    assert_eq!(marker_facts.duration_ms, Some(41_000));
    assert!(
        marker_facts.covers.is_empty(),
        "paired in this parse: nothing to carry"
    );
    assert_eq!(summary.role, Role::System);
    assert_eq!(summary_facts.key, "m1");
    assert_eq!(summary_facts.part, CompactionPart::Summary);
    assert_eq!(summary_facts.summary, Some(CompactionSummary::Text));
    assert!(summary
        .content_text
        .as_deref()
        .unwrap()
        .contains("fix the queue"));
}

/// The shipper parses a growing file in chunks; a chunk can end anywhere
/// between the marker and its summary. Every split still pairs exactly: the
/// summary names the marker, or an ancestor the marker lists in `covers`.
#[test]
fn claude_compaction_pairs_across_every_chunk_split() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(dir.path(), "claude-compaction.jsonl", CLAUDE_COMPACTION);
    let bytes = std::fs::read(&path).unwrap();
    let line_starts: Vec<u64> = std::iter::once(0)
        .chain(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'\n')
                .map(|(index, _)| index as u64 + 1),
        )
        .filter(|offset| (*offset as usize) < bytes.len())
        .collect();
    // Splits after the marker line and before the summary line.
    for &split in &line_starts[2..=5] {
        let first = parse_session_file_bounded(&path, 0, Some(split), None).unwrap();
        let second = parse_session_file_bounded(&path, split, None, None).unwrap();
        let marker = compaction_rows(&first)
            .into_iter()
            .find(|(_, facts)| facts.part == crate::pipeline::items::CompactionPart::Marker)
            .expect("marker in the first chunk")
            .1
            .clone();
        let summary = compaction_rows(&second)
            .into_iter()
            .find(|(_, facts)| facts.part == crate::pipeline::items::CompactionPart::Summary)
            .expect("summary in the second chunk")
            .1
            .clone();
        assert!(
            summary.key == marker.key || marker.covers.contains(&summary.key),
            "split at {split}: summary key {} not reachable from marker {:?}",
            summary.key,
            marker
        );
    }
}

#[test]
fn codex_compaction_reads_its_own_usage_and_marks_an_encrypted_summary() {
    use crate::pipeline::items::{CompactionPart, CompactionSummary};
    let dir = tempfile::tempdir().unwrap();
    // The real 0.15x shape (2026-12-06): no plaintext message, the summary
    // is an encrypted `compaction` item, and the usage that triggered the
    // compaction is on the same record.
    let path = make_jsonl_file(
        dir.path(),
        "rollout-2026-12-06T00-00-00-01a24c18-5821-74a0-9dc9-f7818a6ace41.jsonl",
        &[
            r#"{"timestamp":"2026-12-06T18:10:30.537Z","type":"session_meta","payload":{"id":"01a24c18-5821-74a0-9dc9-f7818a6ace41","cwd":"/w"}}"#,
            r#"{"timestamp":"2026-12-06T18:10:30.537Z","ordinal":2390,"type":"compacted","payload":{"message":"","compaction_response_id":"resp_abc","window_number":1,"latest_token_usage_record":{"usage":{"input_tokens":450348,"cached_input_tokens":450176}},"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},{"type":"compaction","id":"cmp_1","encrypted_content":"gAAAA"}]}}"#,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 1);
    let (event, facts) = rows[0];
    assert_eq!(facts.key, "resp_abc");
    assert_eq!(facts.part, CompactionPart::Whole);
    assert_eq!(facts.pre_tokens, Some(450_348));
    assert_eq!(facts.summary, Some(CompactionSummary::Encrypted));
    assert_eq!(
        event.content_text.as_deref(),
        Some("Conversation compacted")
    );
}

#[test]
fn antigravity_checkpoint_is_one_whole_compaction_with_its_call_tokens() {
    use crate::pipeline::items::{CompactionPart, CompactionSummary};
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "transcript_full.jsonl",
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-10T16:19:51Z","content":"<USER_REQUEST>\nplan it\n</USER_REQUEST>"}"#,
            r##"{"step_index":1,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-10T16:19:52Z","input_tokens":7463,"cache_read_tokens":508582,"output_tokens":6243,"content":"# Resuming from a compaction\n\nYou are continuing work on the task."}"##,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 1);
    let (event, facts) = rows[0];
    assert_eq!(event.role, Role::System);
    assert_eq!(facts.part, CompactionPart::Whole);
    assert_eq!(facts.pre_tokens, Some(516_045));
    assert_eq!(facts.derived, vec!["pre_tokens".to_string()]);
    assert_eq!(facts.summary_tokens, Some(6_243));
    assert_eq!(
        facts.post_tokens, None,
        "Antigravity records no context size after"
    );
    assert_eq!(facts.summary, Some(CompactionSummary::Text));
    assert!(event
        .content_text
        .as_deref()
        .unwrap()
        .starts_with("# Resuming"));
}

/// A checkpoint stamped before the step ahead of it keeps the time
/// Antigravity stamped once it is a compaction row, and an output count of
/// zero is no summary size.
#[test]
fn antigravity_checkpoint_keeps_its_stamped_time_and_no_zero_summary_size() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "transcript_full.jsonl",
        &[
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-10T16:19:55Z","content":"<USER_REQUEST>\nplan it\n</USER_REQUEST>"}"#,
            r##"{"step_index":1,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-10T16:19:52Z","input_tokens":7463,"output_tokens":0,"content":"# Resuming from a compaction\n\nYou are continuing work on the task."}"##,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 1);
    let (event, facts) = rows[0];
    assert_eq!(
        event.item.provider_time.as_deref(),
        Some("2026-12-10T16:19:52.000000Z")
    );
    assert_eq!(facts.summary_tokens, None);
}

/// A checkpoint Antigravity did not mark DONE is no compaction: neither the
/// row's facts nor the `context.compaction` fact claim one. Every checkpoint on
/// david010 (533, 2026-12-11) is DONE, so another status is unexplained.
#[test]
fn antigravity_checkpoint_not_done_claims_no_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(
        dir.path(),
        "transcript_full.jsonl",
        &[
            r##"{"step_index":1,"source":"SYSTEM","type":"CHECKPOINT","status":"RUNNING","created_at":"2026-12-10T16:19:52Z","input_tokens":7463,"output_tokens":6243,"content":"# Resuming from a compaction"}"##,
        ],
    );
    let result = parse_session_file(&path, 0).unwrap();
    assert!(compaction_rows(&result).is_empty());
    assert!(
        result
            .provider_facts
            .iter()
            .all(|fact| fact.kind != "context.compaction"),
        "{:?}",
        result.provider_facts
    );
}

/// Rows other than attachments in the chain, JSON with spaces after colons,
/// and blank provider ids: the pairing still follows `parentUuid`, and every
/// key the server would refuse falls back to the row's own id.
#[test]
fn claude_compaction_chain_survives_other_rows_spacing_and_blank_ids() {
    use crate::pipeline::items::CompactionPart;
    let lines: &[&str] = &[
        r#"{"type":"system","subtype":"compact_boundary","uuid":"m1","parentUuid":null,"content":"Conversation compacted","timestamp":"2026-12-10T10:00:01Z","compactMetadata":{"trigger":"an-unusually-long-trigger-name-from-somewhere","preTokens":5}}"#,
        r#"{"type": "attachment", "uuid": "a1", "parentUuid": "m1", "timestamp": "2026-12-10T10:00:01Z", "attachment": {"type": "date"}}"#,
        r#"{"type":"progress","uuid":"p1","parentUuid":"a1","timestamp":"2026-12-10T10:00:01Z","data":{"type":"hook_progress"}}"#,
        r#"{"type":"user","uuid":"s1","parentUuid":"p1","isCompactSummary":true,"timestamp":"2026-12-10T10:00:02Z","message":{"role":"user","content":"This session is being continued.\n\nSummary: x."}}"#,
        r#"{"type":"system","subtype":"compact_boundary","uuid":"  ","parentUuid":null,"content":"Conversation compacted","timestamp":"2026-12-10T10:00:05Z"}"#,
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(dir.path(), "claude-compaction-odd.jsonl", lines);
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].1.key, "m1");
    assert_eq!(
        rows[0].1.trigger, None,
        "a trigger over the server's limit is left out"
    );
    assert_eq!(
        (rows[1].1.part, rows[1].1.key.as_str()),
        (CompactionPart::Summary, "m1")
    );
    assert!(
        !rows[2].1.key.trim().is_empty(),
        "blank uuid falls back to the row id"
    );
    assert_ne!(rows[2].1.key, "m1");
}

/// A microcompact has no summary, so it lists nothing in `covers` even when
/// the conversation that follows chains to it.
#[test]
fn microcompact_lists_no_covers() {
    let lines: &[&str] = &[
        r#"{"type":"system","subtype":"microcompact_boundary","uuid":"mc","parentUuid":null,"content":"Context microcompacted","timestamp":"2026-12-10T10:00:01Z","microcompactMetadata":{"trigger":"auto","tokensSaved":1200}}"#,
        r#"{"type":"user","uuid":"u1","parentUuid":"mc","timestamp":"2026-12-10T10:00:02Z","message":{"role":"user","content":"go on"}}"#,
        r#"{"type":"attachment","uuid":"a1","parentUuid":"u1","timestamp":"2026-12-10T10:00:02Z","attachment":{"type":"date"}}"#,
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = make_jsonl_file(dir.path(), "claude-microcompact.jsonl", lines);
    let result = parse_session_file(&path, 0).unwrap();
    let rows = compaction_rows(&result);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].1.covers.is_empty());
    assert_eq!(rows[0].1.tokens_saved, Some(1_200));
}

#[test]
fn model_only_reminders_and_context_shaking_show_nothing_on_the_timeline() {
    // Claude Code 2.1.337+ writes `attachment/critical_system_reminder` (onlyAsSystemMessage notes to the model,
    // e.g. elapsed time), from 2.1.332 `attachment/hook_permission_decision` (a PermissionRequest hook's
    // verdict on one tool call) and from 2.1.351 `call-started` (a ledger line for a tool call it started, whose
    // assistant tool_use block already carries the call); OMP 19.5.1 writes `custom/shake-delta-v1` (which earlier entries were collapsed in the
    // model's context), and OMP 19.7.0 writes `custom/committed-head` (the prompt-cache head it sent). All are
    // classified in schemas/transcript_shapes/ as hidden state; only the turn shows.
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude.jsonl");
    let claude_lines = [
        json!({"type": "user", "uuid": "u-1", "timestamp": "2026-12-13T00:00:00Z",
               "message": {"role": "user", "content": "run the tests"}}),
        json!({"type": "attachment", "uuid": "a-1", "parentUuid": "u-1", "timestamp": "2026-12-13T00:05:00Z",
               "attachment": {"type": "critical_system_reminder", "onlyAsSystemMessage": true,
                              "content": "5 minutes passed between your tool call and these results."}}),
        json!({"type": "attachment", "uuid": "a-2", "parentUuid": "a-1", "timestamp": "2026-12-13T00:05:01Z",
               "attachment": {"type": "hook_permission_decision", "decision": "allow",
                              "toolUseID": "toolu_1", "hookEvent": "PermissionRequest"}}),
        json!({"type": "call-started", "sessionId": "s-1", "timestamp": "2026-12-13T00:05:02Z",
               "toolUseId": "toolu_1", "name": "Bash", "input": {"command": "make test"},
               "promptUuid": "u-1", "lastRowUuid": "a-2"}),
    ];
    std::fs::write(
        &claude,
        claude_lines
            .iter()
            .map(|l| format!("{l}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let result = parse_session_file_with_provider(&claude, 0, Some("claude")).unwrap();
    assert_eq!(
        result.events.len(),
        1,
        "only the prompt: {:?}",
        result
            .events
            .iter()
            .map(|e| &e.raw_type)
            .collect::<Vec<_>>()
    );
    assert_eq!(result.events[0].role, Role::User);

    let omp = make_jsonl_file(
        dir.path(),
        "2026-12-12T17-16-44-910Z_01a26b41-cfee-71b4-b483-2cd7cf4765c7.jsonl",
        &[
            r#"{"type":"session","version":3,"id":"01a26b41-cfee-71b4-b483-2cd7cf4765c7","timestamp":"2026-12-12T17:16:44.910Z","cwd":"/tmp"}"#,
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-12T17:16:45.000Z","runtime":{"version":"19.5.1"},"message":{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1}}"#,
            r#"{"type":"custom","customType":"shake-delta-v1","id":"c1","parentId":"m1","timestamp":"2026-12-12T17:30:00.000Z","runtime":{"version":"19.5.1"},"data":{"at":1797099143698,"ops":[{"kind":"thinking","entryId":"415fe43a"},{"kind":"toolExchange","entryId":"396c89df","level":"collapse","replacement":"[shaken ~144 tokens - recover: local://0.log (region 2)]","replacementTokens":30,"toolCallId":"call_1","toolName":"bash","callTokens":53,"assistantId":"415fe43a"}]}}"#,
            r#"{"type":"custom","customType":"committed-head","id":"c2","parentId":"c1","timestamp":"2026-12-16T13:46:00.000Z","runtime":{"version":"19.7.0"},"data":{"modelKey":"openrouter/model","systemPrompt":["You are a coding agent."],"parameterHashes":{"bash":"h1"}}}"#,
        ],
    );
    let result = parse_session_file_with_provider(&omp, 0, Some("omp")).unwrap();
    let kinds: Vec<_> = result.events.iter().map(|e| e.raw_type.as_str()).collect();
    assert_eq!(kinds, ["omp_user", "omp_custom", "omp_custom"]);
    // Like every other extension-state custom row (user_todo_edit in the goal-live-turn golden): a text-less
    // system event that keeps the raw line for the archive and carries nothing to show. The committed head's
    // system prompt in particular never becomes timeline text.
    for (state, custom_type) in result.events[1..]
        .iter()
        .zip(["shake-delta-v1", "committed-head"])
    {
        assert_eq!(state.role, Role::System);
        assert!(
            state.content_text.is_none()
                && state.tool_name.is_none()
                && state.tool_output_text.is_none()
        );
        assert!(state
            .raw_line
            .as_deref()
            .is_some_and(|line| line.contains(custom_type)));
    }
}

#[test]
fn ordinary_codex_append_reads_only_new_bytes_in_both_parsers() {
    use crate::pipeline::source::{FileWitness, MemorySource, SourceBytes, SourceIdentity};
    struct Append(MemorySource<'static>);
    const CURSOR: u64 = 14_000_000;
    impl SourceBytes for Append {
        fn identity(&self) -> &SourceIdentity {
            self.0.identity()
        }
        fn len(&self) -> anyhow::Result<u64> {
            self.0.len()
        }
        fn reader(&self, start: u64, end: u64) -> anyhow::Result<Box<dyn std::io::Read + '_>> {
            assert!(start >= CURSOR, "unexpected history replay from {start}");
            self.0.reader(start, end)
        }
    }
    let path = std::path::Path::new("rollout-append.jsonl");
    let bytes = br#"{"timestamp":"2026-01-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}
"#;
    let source = Append(MemorySource::at(
        SourceIdentity::from_path(path),
        CURSOR,
        bytes.to_vec(),
    ));
    let (small, large) = super::io::parse_buffered_and_large_for_test(
        &source,
        &FileWitness::new(path),
        CURSOR,
        None,
        Some("codex"),
    )
    .unwrap();
    for result in [small, large] {
        assert_eq!(result.last_good_offset, CURSOR + bytes.len() as u64);
        assert_eq!(result.events.len(), 1);
    }
}

#[test]
fn test_antigravity_slash_command_and_goal_lifecycle() {
    use crate::pipeline::items::GoalEnd;
    let dir = tempfile::tempdir().unwrap();
    let conversation_id = "99999999-9999-4999-8999-999999999999";
    let goal_input = "<USER_REQUEST>\n/goal convert the codebase to Rust\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-14T10:52:10-05:00.\n\nThe user has mentioned some items in the form @[ITEM]. Here is extra information about the items that were mentioned by the user, in the order that they appear:\n\n/goal is a [Slash Command]:\nThe user has marked this task with /goal, indicating that this task is intended to run for a long time without user input. Once complete, include <!-- GOAL_COMPLETE --> in your response.\n</ADDITIONAL_METADATA>";
    let swarm_input = "<USER_REQUEST>\n/swarm\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-23T16:41:15-05:00.\n\n/swarm is a [Slash Command]:\n<SKILL>The user requested you read and use the \"swarm\" skill.</SKILL>\n</ADDITIONAL_METADATA>";
    let plain_slash = "<USER_REQUEST>\n/tmp/x is broken\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-14T10:52:10-05:00.\n</ADDITIONAL_METADATA>";
    let lines = [
        json!({"step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
               "created_at": "2026-12-14T15:52:10Z", "content": goal_input}).to_string(),
        json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
               "created_at": "2026-12-14T15:52:20Z",
               "content": "Plan: emit `<!-- GOAL_COMPLETE -->` only when done.",
               "tool_calls": [{"name": "view_file", "args": {"Path": "a"}}]}).to_string(),
        json!({"step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
               "created_at": "2026-12-14T17:00:00Z",
               "content": "All crates converted.\n\n<!-- GOAL_COMPLETE -->"}).to_string(),
        json!({"step_index": 4, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
               "created_at": "2026-12-14T17:01:00Z", "content": swarm_input}).to_string(),
        json!({"step_index": 5, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
               "created_at": "2026-12-14T17:02:00Z", "content": plain_slash}).to_string(),
        json!({"step_index": 6, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
               "created_at": "2026-12-14T17:03:00Z",
               "content": "<USER_REQUEST>\n/gaol convert the rest to Rust\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-14T12:03:00-05:00.\n</ADDITIONAL_METADATA>"}).to_string(),
    ];
    let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);
    let result = parse_session_file(&path, 0).unwrap();

    let users: Vec<_> = result
        .events
        .iter()
        .filter(|e| e.role == Role::User)
        .collect();
    assert_eq!(users.len(), 4);
    assert_eq!(
        users[0].content_text.as_deref(),
        Some("/goal convert the codebase to Rust")
    );
    let goal = users[0].item.command.as_ref().expect("goal command");
    assert_eq!(goal.name, "goal");
    assert!(goal.recognized);
    assert!(goal
        .description
        .as_deref()
        .unwrap()
        .starts_with("The user has marked this task with /goal"));
    let swarm = users[1].item.command.as_ref().expect("swarm command");
    assert_eq!(swarm.name, "swarm");
    assert!(swarm.recognized);
    assert_eq!(
        swarm.description.as_deref(),
        Some("The user requested you read and use the \"swarm\" skill.")
    );
    assert!(users[2].item.command.is_none(), "a path is not a command");
    assert!(
        users[3].item.command.is_none(),
        "a missing metadata block does not claim a negative (e.g. /compact has none)"
    );

    let replies: Vec<_> = result
        .events
        .iter()
        .filter(|e| e.role == Role::Assistant && e.tool_name.is_none())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0].item.goal_end, None,
        "a quoted marker ends nothing"
    );
    assert_eq!(replies[1].item.goal_end, Some(GoalEnd::Complete));

    let goals: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "session.goal")
        .collect();
    assert_eq!(goals.len(), 2);
    assert_eq!(goals[0].payload["status"], "active");
    assert_eq!(
        goals[0].payload["objective"],
        "convert the codebase to Rust"
    );
    assert_eq!(goals[1].payload["status"], "complete");
    assert!(goals[1].payload.get("objective").is_none());
}

#[test]
fn antigravity_continuation_with_trailing_goal_emits_command_and_goal() {
    let dir = tempfile::TempDir::new().unwrap();
    let line = json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": "2026-12-14T17:11:33Z",
        "content": "<USER_REQUEST>\n<longhouse_continuation_context>\nContinuing a claude session.\n</longhouse_continuation_context>\n<longhouse_user_message>\nContinue where the previous agent stopped.\n</longhouse_user_message>/goal\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-14T12:11:33-05:00.\n\n/goal is a [Slash Command]:\nThe user has marked this task with /goal.\n</ADDITIONAL_METADATA>"
    })
    .to_string();
    let path =
        write_antigravity_transcript(dir.path(), "ebc9f7c4-40ad-43ca-b633-37215b7dad26", &[line]);
    let result = parse_session_file(&path, 0).unwrap();
    let users: Vec<_> = result
        .events
        .iter()
        .filter(|e| e.role == Role::User)
        .collect();
    assert_eq!(users.len(), 1);
    let cmd = users[0].item.command.as_ref().expect("goal command");
    assert_eq!(cmd.name, "goal");
    assert!(cmd.recognized);
    assert_eq!(
        cmd.description.as_deref(),
        Some("The user has marked this task with /goal.")
    );
    let goals: Vec<_> = result
        .provider_facts
        .iter()
        .filter(|fact| fact.kind == "session.goal")
        .collect();
    assert_eq!(goals.len(), 1);
    assert_eq!(goals[0].payload["status"], "active");
    assert_eq!(
        goals[0].payload["objective"],
        "Continue where the previous agent stopped."
    );
}

#[test]
fn codex_async_agent_message_emits_durable_assistant_row_without_duplicating_normal_messages() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        json!({
            "timestamp": "2026-12-20T04:46:00.000Z",
            "type": "session_meta",
            "payload": {"session_id": "019e0000-0000-7000-8000-000000000099", "id": "019e0000-0000-7000-8000-000000000099", "cli_version": "0.174.0"}
        }),
        // Normal assistant message: both item_completed and response_item exist.
        // Only response_item should produce an event.
        json!({
            "timestamp": "2026-12-20T04:46:02.118Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "AgentMessage",
                    "id": "msg_normal",
                    "content": [{"type": "Text", "text": "Normal commentary."}],
                    "phase": "commentary"
                }
            }
        }),
        json!({
            "timestamp": "2026-12-20T04:46:02.122Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "id": "msg_normal",
                "role": "assistant",
                "phase": "commentary",
                "content": [{"type": "output_text", "text": "Normal commentary."}]
            }
        }),
        // request_user_input_async: no response_item/message exists.
        json!({
            "timestamp": "2026-12-20T04:46:49.962Z",
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "request_user_input_async",
                "call_id": "call_q1",
                "arguments": "{\"questions\":[{\"title\":\"Use broader key?\",\"options\":[\"Expire\",\"Purge\"]}]}"
            }
        }),
        json!({
            "timestamp": "2026-12-20T04:46:50.023Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "AgentMessage",
                    "id": "call_q1",
                    "content": [{"type": "Text", "text": "Use broader key?\n- Expire\n- Purge"}],
                    "phase": "final_answer",
                    "delivery": "async",
                    "questions": [{"title": "Use broader key?", "options": ["Expire", "Purge"]}]
                }
            }
        }),
        json!({
            "timestamp": "2026-12-20T04:46:50.092Z",
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "call_q1",
                "output": "{\"accepted\":true}"
            }
        }),
        // send_message_to_user_async: no response_item/message exists either.
        json!({
            "timestamp": "2026-12-20T04:47:00.000Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {
                    "type": "AgentMessage",
                    "id": "call_m1",
                    "content": [{"type": "Text", "text": "Async status note."}],
                    "phase": "final_answer",
                    "delivery": "async"
                }
            }
        }),
        // User steer sent after the async question.
        json!({
            "timestamp": "2026-12-20T04:47:08.792Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "id": "msg_user",
                "role": "user",
                "content": [{"type": "input_text", "text": "solve it on your own"}]
            }
        }),
    ]
    .map(|v| v.to_string());
    let path = dir.path().join("rollout-async.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let result = parse_session_file(&path, 0).unwrap();
    let messages: Vec<_> = result
        .events
        .iter()
        .filter(|e| e.tool_name.is_none() && (e.role == Role::Assistant || e.role == Role::User))
        .collect();
    assert_eq!(messages.len(), 4);
    assert_eq!(
        messages[0].content_text.as_deref(),
        Some("Normal commentary.")
    );
    assert_eq!(messages[0].raw_type, "codex_assistant");
    assert_eq!(
        messages[1].content_text.as_deref(),
        Some("Use broader key?\n- Expire\n- Purge")
    );
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].raw_type, "codex_assistant_async");
    assert_eq!(messages[1].item.phase, Some(Phase::Final));
    assert_eq!(
        messages[1].item.phase_source,
        Some(crate::pipeline::items::PhaseSource::Native)
    );
    assert_eq!(
        messages[2].content_text.as_deref(),
        Some("Async status note.")
    );
    assert_eq!(messages[2].raw_type, "codex_assistant_async");
    assert_eq!(
        messages[3].content_text.as_deref(),
        Some("solve it on your own")
    );
    assert_eq!(messages[3].role, Role::User);
}

#[test]
fn claude_usage_names_the_route_its_response_id_carries() {
    let route = |id: &str| {
        let mut file = tempfile::Builder::new()
            .suffix(".jsonl")
            .tempfile()
            .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"a1","timestamp":"2026-12-28T00:00:01Z","message":{{"id":{id},"role":"assistant","model":"claude-opus-5-6","content":[{{"type":"text","text":"hi"}}],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#
        )
        .unwrap();
        let result = parse_session_file(file.path(), 0).unwrap();
        let usage = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "step.usage")
            .unwrap();
        usage.payload.get("native_provider").cloned()
    };
    assert_eq!(route(r#""msg_011CiUiJyEVoFr""#), Some(json!("anthropic")));
    assert_eq!(route(r#""msg_bdrk_01D9TRPz""#), Some(json!("bedrock")));
    assert_eq!(route(r#""msg_vrtx_01D9TRPz""#), Some(json!("vertex")));
    assert_eq!(route(r#""gateway-7""#), None);
    assert_eq!(route("7"), None);
}
