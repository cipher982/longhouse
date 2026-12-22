use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn local_history_offline_and_read_only() {
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude/projects/sample");
    let codex = home.path().join(".codex/sessions");
    fs::create_dir_all(claude.join("subagents")).unwrap();
    fs::create_dir_all(&codex).unwrap();
    let exchange = concat!(
        r#"{"type":"user","uuid":"a","timestamp":"2026-01-01T10:00:00Z","message":{"content":"Why did it hang?"},"cwd":"/tmp/sample"}"#,
        "\n",
        r#"{"type":"assistant","uuid":"b","timestamp":"2026-01-01T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Use a five second timeout."}]}}"#,
        "\n",
        r#"{"type":"user","uuid":"c","timestamp":"2026-01-01T10:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"PRIVATE_TOOL_OUTPUT"}]}}"#,
        "\n"
    );
    fs::write(claude.join("first.jsonl"), exchange).unwrap();
    fs::write(claude.join("subagents/hidden.jsonl"), exchange).unwrap();
    fs::write(claude.join("bad.jsonl"), "invalid\n").unwrap();
    let older = concat!(
        r#"{"type":"session_meta","timestamp":"2026-01-01T10:00:00Z","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/tmp/gateway"}}"#,
        "\n",
        r#"{"type":"response_item","timestamp":"2026-01-01T10:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Why did login hang?"}]}}"#,
        "\n",
        r#"{"type":"response_item","timestamp":"2026-01-01T10:00:02Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"The gateway timeout was missing."}]}}"#,
        "\n"
    );
    fs::write(codex.join("rollout-example.jsonl"), older).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_longhouse-engine"))
            .args(["device", "local-history"])
            .env_clear()
            .env("HOME", home.path())
            .current_dir(home.path())
            .output()
            .unwrap()
    };
    let output = run();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("PRIVATE_TOOL_OUTPUT"));
    let mut rows: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // The app matches `folder` to its project list. No other field carries a path.
    for (agent, folder) in [("claude", "/tmp/sample"), ("codex", "/tmp/gateway")] {
        let row = rows.iter_mut().find(|r| r["provider"] == agent).unwrap();
        assert_eq!(row["folder"].take(), folder);
    }
    assert!(!serde_json::to_string(&rows).unwrap().contains("/tmp/"));
    assert_eq!(rows[0]["counts"]["claude"], 2);
    assert_eq!(rows[0]["counts"]["codex"], 1);
    assert_eq!(rows.len(), 4, "{text}");
    for (agent, answer) in [
        ("claude", "Use a five second timeout."),
        ("codex", "The gateway timeout was missing."),
    ] {
        let row = rows.iter().find(|r| r["provider"] == agent).unwrap();
        assert_eq!(row["turns"][1]["text"], answer);
        assert_eq!(row["turns"][0]["role"], "user");
        assert_eq!(row["turns"].as_array().unwrap().len(), 2);
    }
    assert_eq!(rows.last().unwrap()["skipped"], 1);
    assert_eq!(text.as_bytes(), run().stdout);
    assert_eq!(
        fs::read_to_string(claude.join("first.jsonl")).unwrap(),
        exchange
    );
    assert!(!home.path().join(".longhouse").exists());
}
