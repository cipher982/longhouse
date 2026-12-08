"""Tool results recovered from one archived Claude line (the orphan tool-result repair)."""

import json

from zerg.services.shipper.parser import parse_tool_result_events_from_raw_line


def _results(*contents: object) -> list[tuple[str | None, str | None]]:
    out = []
    for index, content in enumerate(contents):
        line = json.dumps(
            {
                "type": "user",
                "uuid": f"u{index}",
                "timestamp": "2026-01-01T00:00:02Z",
                "message": {"content": [{"type": "tool_result", "tool_use_id": f"toolu_{index}", "content": content}]},
            }
        )
        for event in parse_tool_result_events_from_raw_line(line, session_id="s1", offset=index):
            assert event.role == "tool"
            out.append((event.tool_call_id, event.tool_output_text))
    return out


def test_non_text_results_get_placeholders():
    assert _results(
        [{"type": "image", "source": {"type": "base64", "data": "abc123"}}],
        [{"type": "tool_reference", "tool_name": name} for name in ("TaskCreate", "TaskUpdate", "TaskList")],
    ) == [
        ("toolu_0", "[image result]"),
        ("toolu_1", "[tool references: TaskCreate, TaskUpdate, TaskList]"),
    ]


def test_empty_success_results_get_the_empty_placeholder():
    assert _results("", [{"type": "text", "text": ""}], [], None) == [
        ("toolu_0", "[empty tool result]"),
        ("toolu_1", "[empty tool result]"),
        ("toolu_2", "[empty tool result]"),
        ("toolu_3", "[empty tool result]"),
    ]


def test_json_results_are_serialized():
    assert _results({"status": "ok", "count": 0}, False) == [
        ("toolu_0", '{"status":"ok","count":0}'),
        ("toolu_1", "false"),
    ]


def test_only_user_lines_carry_tool_results():
    assistant = json.dumps({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_x", "name": "Bash"}]}})
    assert parse_tool_result_events_from_raw_line(assistant, session_id="s1", offset=0) == []
    assert parse_tool_result_events_from_raw_line("not json", session_id="s1", offset=0) == []
