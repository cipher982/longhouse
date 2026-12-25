from __future__ import annotations

import json
from pathlib import Path

import pytest

from zerg.qa import pi_family_helm as helm
from zerg.qa.console_served_state_core import MarkerAnswerCountError
from zerg.qa.live_kit import RuntimeHostError
from zerg.qa.pi_family_helm import RuntimeConvergenceTimeout
from zerg.qa.pi_family_helm import _cleanup_receipt
from zerg.qa.pi_helm_lifecycle import FAMILY as PI_FAMILY
from zerg.qa.pi_native import pi_native_shadow_taxonomy
from zerg.qa.pi_native import pi_transcript_rows


def test_helm_retained_evidence_excludes_live_channel_authority() -> None:
    secret, token = "ephemeral-control-authority", "qualification-agents-token"
    state = {"session_id": "session", "run_id": "run", "channel_token": secret}
    retained = helm._redacted(
        {"owner": state, "frame": {"auth_token": secret, "session_id": "session"}, "error": f"refused {token}"}, [token]
    )
    assert secret not in json.dumps(retained) and token not in json.dumps(retained)
    assert retained["owner"]["session_id"] == "session"


def test_helm_auth_failure_is_not_hidden_as_a_convergence_timeout(monkeypatch) -> None:
    def rejected(*args):
        raise RuntimeHostError(403, "access denied")

    monkeypatch.setattr(helm, "_runtime_snapshot", rejected)
    with pytest.raises(RuntimeHostError) as error:
        _pi_converge(monkeypatch, [], session_file=Path("/native/session.jsonl"), timeout=1, patch_snapshot=False)
    assert error.value.status == 403


_PI_MARKER = "PI_HELM_SEND_0123456789abcdef"
# A turn that works through tools narrates before it answers: the narration names
# the marker inside a sentence, the final reply puts it alone on its last line.
_PI_NARRATION = f"The read has not returned yet, so I may not reply with `{_PI_MARKER}`.\n\n- read: running"
_PI_FINAL_REPLY = f"The read returned.\n\n{_PI_MARKER}"


def _pi_snapshot(events: list[dict[str, object]]) -> dict[str, object]:
    actions = {"send_input": {"state": "available"}, "terminate": {"state": "available"}}
    return {
        "detail": {"id": "session-1", "provider": "pi", "provider_session_id": "native-1"},
        "thread": {"root_session_id": "session-1", "head_session_id": "session-1", "sessions": [{"id": "session-1"}]},
        # A page read to its end, as the Runtime Host serves one: under a generation, on the head branch, with its total.
        "events": {
            "events": events,
            "has_more": False,
            "next_cursor": None,
            "generation_id": "generation-1",
            "branch_mode": "head",
            "total": len(events),
        },
        "diagnostic": {"served_path": "canonical_session_detail", "shadow": {"control": {"actions": actions}}},
    }


def _pi_converge(
    monkeypatch,
    events: list[dict[str, object]],
    *,
    reads: list[int] | None = None,
    native_answers: dict[str, int] | None = None,
    patch_snapshot: bool = True,
    **kwargs: object,
):
    """Converge, as Pi's lifecycle does, on a fixed served page. ``native_answers`` is what Pi's own transcript
    answers with: entry id to count, by default the one entry ``reply``."""

    def snapshot(*_args: object) -> dict[str, object]:
        if reads is not None:
            reads.append(1)
        return _pi_snapshot(events)

    if patch_snapshot:
        monkeypatch.setattr(helm, "_runtime_snapshot", snapshot)
    # A refusal has to stand; these tests do not wait for the window, only for the second read.
    monkeypatch.setattr("zerg.qa.console_served_state_core.SERVED_ANSWER_SETTLE_SECONDS", kwargs.pop("settle", 0.0))
    if "session_file" not in kwargs:
        answers = {"reply": 1} if native_answers is None else native_answers
        monkeypatch.setattr("zerg.qa.provider_console_lifecycle._native_answer_rows", lambda *_a, **_k: (dict(answers), "read"))
    arguments = {"native_reply_id": "reply", "timeout": 30, **kwargs}
    return helm._runtime_convergence(
        "https://runtime.invalid",
        "fixture",
        family=PI_FAMILY,
        session_id="session-1",
        native_session_id="native-1",
        marker=str(arguments.pop("marker", _PI_MARKER)),
        flush={},
        native_source_path=str(arguments.pop("session_file", "/native/session.jsonl")),
        **arguments,
    )


def test_pi_runtime_convergence_counts_the_answer_not_the_narration_that_quotes_it(monkeypatch) -> None:
    events = [
        {"id": "prompt", "role": "user", "content_text": f"Reply with exactly {_PI_MARKER} and no other text."},
        {"id": "narration", "role": "assistant", "content_text": _PI_NARRATION},
        {"id": "narration-tool-call-1", "role": "assistant", "tool_name": "read", "content_text": _PI_MARKER},
        {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY},
    ]
    reads: list[int] = []

    runtime = _pi_converge(monkeypatch, events, reads=reads)

    assert runtime["served_projection"]["marker_event_ids"] == ["reply"]
    assert reads == [1]


def test_pi_runtime_convergence_serves_the_providers_own_answers_however_many(monkeypatch) -> None:
    twice = [
        {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY},
        {"id": "again", "role": "assistant", "content_text": _PI_MARKER},
    ]
    reads: list[int] = []

    # Pi's transcript answers in two entries and the page serves both: converged.
    runtime = _pi_converge(monkeypatch, twice, reads=reads, native_answers={"reply": 1, "again": 1})
    assert reads == [1]
    assert runtime["served_projection"]["marker_event_ids"] == ["reply", "again"]
    assert runtime["answer_correspondence"]["native_answer_rows"] == {"reply": 1, "again": 1}


def test_pi_runtime_convergence_fails_at_once_on_an_answer_the_transcript_does_not_account_for(monkeypatch) -> None:
    # Pi answered once, and the page carries a second answering event of no entry.
    twice = [
        {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY},
        {"id": "again", "role": "assistant", "content_text": _PI_MARKER},
    ]
    reads: list[int] = []
    with pytest.raises(MarkerAnswerCountError) as raised:
        _pi_converge(monkeypatch, twice, reads=reads)
    # Raised on the second read: the first only starts the clock.
    assert reads == [1, 1]
    assert "served_answer_without_native_row: " in str(raised.value)
    assert "has 2 answering served assistant event(s)" in str(raised.value)
    assert "timed out" not in str(raised.value)
    assert raised.value.observation["served_projection"]["marker_event_ids"] == ["reply", "again"]

    # The one entry that answered, served twice.
    reply = {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY}
    with pytest.raises(MarkerAnswerCountError) as raised:
        _pi_converge(monkeypatch, [reply, dict(reply)])
    assert "native_answer_served_more_than_once: " in str(raised.value)

    # The page carries the first event of the native reply row and nothing on
    # it answers. The answering block may still be on its way, so the wait
    # polls to its deadline and then says what it saw, not that it timed out.
    served_without_answer = [{"id": "reply", "role": "assistant", "content_text": _PI_NARRATION}]
    reads.clear()
    with pytest.raises(MarkerAnswerCountError) as raised:
        _pi_converge(monkeypatch, served_without_answer, reads=reads, timeout=0.5)
    assert len(reads) > 2
    assert "marker_reply_served_without_answer: " in str(raised.value)
    assert "timed out" not in str(raised.value)
    assert len(raised.value.observation["served_projection"]["marker_mention_events"]) == 1


_PI_HEADER = json.dumps({"type": "session", "id": "native-1", "version": 3, "cwd": "/workspace"})


def _pi_native_entry(entry_id: str, role: str, text: str) -> str:
    message = {
        "role": role,
        "content": [{"type": "text", "text": text}],
        **({"stopReason": "stop", "model": "fixture"} if role == "assistant" else {}),
    }
    return json.dumps({"type": "message", "id": entry_id, "parentId": None, "timestamp": "2026-01-01T00:00:01Z", "message": message})


@pytest.mark.parametrize(
    ("state", "write"),
    [
        # Present and not readable: a directory where the transcript should be.
        ("unreadable", lambda path: path.mkdir()),
        ("empty", lambda path: path.write_text("", encoding="utf-8")),
        # Pi is in the middle of appending the entry: the last line has no newline yet.
        (
            "mid_write",
            lambda path: path.write_text(
                _PI_HEADER + "\n" + _pi_native_entry("reply", "assistant", _PI_FINAL_REPLY)[:-9], encoding="utf-8"
            ),
        ),
        ("unreadable", lambda path: None),
    ],
)
def test_pi_runtime_convergence_gives_no_verdict_on_a_transcript_it_did_not_read(monkeypatch, tmp_path, state, write) -> None:
    """A transcript that was not read to the end is unknown, not empty: the served answer is neither refused nor accepted."""

    session_file = tmp_path / "session.jsonl"
    write(session_file)
    reply = {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY}
    reads: list[int] = []
    with pytest.raises(RuntimeConvergenceTimeout, match="timed out waiting") as raised:
        _pi_converge(monkeypatch, [reply], reads=reads, session_file=session_file, timeout=0.6)

    # It kept polling: an answering served page with no transcript to hold it to is not a product finding.
    assert len(reads) > 2
    assert raised.value.observation["answer_correspondence"]["native_transcript_state"] == state


def test_pi_runtime_convergence_waits_for_an_entry_the_page_served_before_the_read_saw_it(monkeypatch, tmp_path) -> None:
    """Pi appends the answering entry, the engine ships it, and this process's read of the file is the last to see it."""

    session_file = tmp_path / "session.jsonl"
    session_file.write_text(
        _PI_HEADER + "\n" + _pi_native_entry("prompt", "user", f"Reply with exactly {_PI_MARKER}.") + "\n", encoding="utf-8"
    )
    reply = {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY}
    reads: list[int] = []

    def snapshot(*_args: object) -> dict[str, object]:
        reads.append(1)
        if len(reads) == 2:
            with session_file.open("a", encoding="utf-8") as handle:
                handle.write(_pi_native_entry("reply", "assistant", _PI_FINAL_REPLY) + "\n")
        return _pi_snapshot([reply])

    monkeypatch.setattr(helm, "_runtime_snapshot", snapshot)
    runtime = _pi_converge(monkeypatch, [reply], session_file=session_file, patch_snapshot=False)

    # The first read lacked the entry and refused nothing; the second read has it.
    assert len(reads) == 2
    assert runtime["answer_correspondence"]["native_answer_rows"] == {"reply": 1}


def test_pi_runtime_convergence_refuses_a_served_answer_only_after_later_reads_still_lack_its_entry(monkeypatch, tmp_path) -> None:
    session_file = tmp_path / "session.jsonl"
    session_file.write_text(
        _PI_HEADER + "\n" + _pi_native_entry("prompt", "user", f"Reply with exactly {_PI_MARKER}.") + "\n", encoding="utf-8"
    )
    reply = {"id": "reply", "role": "assistant", "content_text": _PI_FINAL_REPLY}

    # Inside the window nothing is refused: the wait runs to its own deadline.
    with pytest.raises(RuntimeConvergenceTimeout):
        _pi_converge(monkeypatch, [reply], session_file=session_file, settle=30.0, timeout=0.6)
    # Once the same fault has stood for the window, on a transcript that was read each time, it is final.
    reads: list[int] = []
    with pytest.raises(MarkerAnswerCountError, match="served_answer_without_native_row: ") as raised:
        _pi_converge(monkeypatch, [reply], reads=reads, session_file=session_file, settle=0.4, timeout=30)
    assert len(reads) >= 3
    assert raised.value.observation["answer_correspondence"]["native_transcript_state"] == "read"


def test_pi_runtime_convergence_keeps_waiting_until_the_reply_row_is_served(monkeypatch) -> None:
    only_narration = [{"id": "narration", "role": "assistant", "content_text": _PI_NARRATION}]
    reads: list[int] = []
    with pytest.raises(RuntimeConvergenceTimeout) as raised:
        _pi_converge(monkeypatch, only_narration, reads=reads, timeout=0.5)

    assert len(reads) > 1
    assert "timed out waiting for Runtime Host convergence for Pi marker" in str(raised.value)
    # The deadline reports the last read, not None.
    assert "'answer_event_count': 0" in str(raised.value)
    assert "'mention_event_count': 1" in str(raised.value)


def test_pi_runtime_convergence_reads_a_recalled_phrase_by_presence(monkeypatch) -> None:
    resume, phrase = "PI_HELM_RESUME_0123456789abcdef", "PI_HELM_CONTEXT_fedcba9876543210"
    events = [{"id": "reply", "role": "assistant", "content_text": f"The context phrase I was asked to remember is: {phrase}\n\n{resume}"}]

    # The marker is the answer; it may share a line with the phrase.
    assert _pi_converge(monkeypatch, events, marker=resume, alongside=(phrase,))["status"] == "pass"
    # The phrase is a recall, which a model may put in a sentence.
    assert _pi_converge(monkeypatch, events, marker=phrase, recalled=True)["served_projection"]["marker_event_ids"] == ["reply"]


def _pi_native_row(entry_id: str, text: str, *, stop: str, parent: str | None, tool_call: bool = False) -> str:
    content: list[dict[str, object]] = [{"type": "text", "text": text}]
    if tool_call:
        content.append({"type": "toolCall", "id": "call-1", "name": "read", "arguments": {"path": "a.txt"}})
    message = {"role": "assistant", "stopReason": stop, "content": content, "model": "fixture"}
    return json.dumps({"type": "message", "id": entry_id, "parentId": parent, "timestamp": "2026-01-01T00:00:01Z", "message": message})


def test_pi_wait_native_marker_returns_on_the_answer_and_counts_the_narration_apart(monkeypatch, tmp_path) -> None:
    session_file = tmp_path / "session.jsonl"
    header = json.dumps({"type": "session", "id": "native-1", "version": 3, "cwd": "/workspace"})
    narration = _pi_native_row("narration", _PI_NARRATION, stop="toolUse", parent=None, tool_call=True)
    session_file.write_text(f"{header}\n{narration}\n", encoding="utf-8")
    monkeypatch.setattr(helm, "_wait", lambda predicate, **_kwargs: predicate())

    # Marker only in narration: the turn has not answered yet.
    assert helm._wait_native_marker(session_file, _PI_MARKER) is None

    reply = _pi_native_row("reply", _PI_FINAL_REPLY, stop="stop", parent="narration")
    session_file.write_text(f"{header}\n{narration}\n{reply}\n", encoding="utf-8")
    row = helm._wait_native_marker(session_file, _PI_MARKER)
    native = helm._native_marker_evidence(row, session_file, marker=_PI_MARKER, minimum_offset=0, native_session_id="native-1")

    assert (native["event_id"], native["native_source_bound"], native["marker_count"]) == ("reply", True, 1)
    assert native["assistant_answer_rows"] == 1
    # Rows that name the marker, which the factory recounts from the retained bytes.
    assert native["assistant_marker_rows"] == 2
    assert (native["native_header_session_id"], native["native_model"], native["user_marker_rows"]) == ("native-1", "fixture", 0)
    assert native["native_file"]["present"] is True and native["source_end_offset"] == session_file.stat().st_size


def test_pi_native_taxonomy_pairs_native_tool_call_and_result() -> None:
    rows = [
        {"type": "assistant", "role": "assistant", "tool_call_id": "call-1"},
        {"type": "tool_result", "role": "toolresult", "tool_call_id": "call-1"},
        {"type": "assistant", "role": "assistant", "tool_call_id": "call-without-result"},
    ]
    taxonomy = pi_native_shadow_taxonomy(
        rows,
        {
            "has_header": True,
            "provider_session_id": "session-1",
            "native_shapes": {
                "session": 1,
                "message/assistant/text+thinking+toolCall": 1,
                "message/toolResult": 1,
            },
        },
    )

    assert taxonomy["source"] == "pi_native_session_jsonl"
    assert taxonomy["tool_pairs"] == ["call-1"]
    assert taxonomy["tool_calls_without_results"] == ["call-without-result"]
    assert taxonomy["tool_results_without_calls"] == []


@pytest.mark.parametrize(
    "rows",
    [
        [
            {"type": "tool_result", "role": "toolresult", "tool_call_id": "call-1", "tool_name": "read"},
            {"type": "assistant", "role": "assistant", "tool_call_id": "call-1", "tool_name": "read"},
        ],
        [
            {"type": "assistant", "role": "assistant", "tool_call_id": "call-1", "tool_name": "read"},
            {"type": "tool_result", "role": "toolresult", "tool_call_id": "call-1", "tool_name": "write"},
        ],
    ],
)
def test_pi_native_taxonomy_rejects_reordered_or_mismatched_tool_pairs(rows) -> None:
    taxonomy = pi_native_shadow_taxonomy(
        rows,
        {"native_shapes": {}, "has_header": True, "provider_session_id": "session-1"},
    )

    assert taxonomy["tool_pairs"] == []
    assert taxonomy["tool_calls_without_results"] == ["call-1"]
    assert taxonomy["tool_results_without_calls"] == ["call-1"]


def test_pi_helm_cleanup_oracle_does_not_accept_missing_process_identity() -> None:
    receipt = _cleanup_receipt(
        [
            {"label": "launcher", "pid": -1, "pgid": -1, "birth_matches": False},
            {"label": "provider", "pid": -1, "pgid": -1, "birth_matches": False},
        ]
    )
    assert receipt["status"] == "fail"
    assert receipt["provider_process_dead"] is False
    assert receipt["no_orphan_provider_processes"] is False


def test_pi_native_snapshot_contract_keeps_metadata_and_taxonomy_distinct(tmp_path) -> None:
    native = tmp_path / "session.jsonl"
    native.write_text(
        '{"type":"session","id":"native-session"}\n'
        '{"type":"message","id":"reply","message":{"role":"assistant","model":"fixture-model","content":"reply"}}\n',
        encoding="utf-8",
    )

    rows, _provider_session_id, metadata = pi_transcript_rows(native)
    taxonomy = pi_native_shadow_taxonomy(rows, metadata)

    assert rows
    assert metadata["provider_session_id"] == "native-session"
    assert metadata["source_end_offset"] == native.stat().st_size
    assert taxonomy["provider_session_id"] == "native-session"
    assert taxonomy["source"] == "pi_native_session_jsonl"


def test_pi_native_parser_and_taxonomy_account_for_every_tool_call_in_one_message(tmp_path) -> None:
    native = tmp_path / "multi-tool.jsonl"
    events = [
        {"type": "session", "id": "native-session"},
        {
            "type": "message",
            "id": "assistant-tools",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "toolCall", "id": "call-read", "name": "read", "arguments": {"path": "a"}},
                    {"type": "toolCall", "id": "call-write", "name": "write", "arguments": {"path": "b"}},
                ],
            },
        },
        {
            "type": "message",
            "id": "result-read",
            "message": {
                "role": "toolResult",
                "toolCallId": "call-read",
                "toolName": "read",
                "content": [{"type": "text", "text": "read result"}],
            },
        },
        {
            "type": "message",
            "id": "result-write",
            "message": {
                "role": "toolResult",
                "toolCallId": "call-write",
                "toolName": "write",
                "content": [{"type": "text", "text": "write result"}],
            },
        },
    ]
    native.write_text("\n".join(json.dumps(event) for event in events) + "\n", encoding="utf-8")

    rows, _session_id, metadata = pi_transcript_rows(native)
    taxonomy = pi_native_shadow_taxonomy(rows, metadata)

    assistant = next(row for row in rows if row.get("type") == "assistant")
    assert assistant["tool_call_ids"] == ["call-read", "call-write"]
    assert assistant["tool_call_count"] == 2
    assert taxonomy["tool_call_ids"] == ["call-read", "call-write"]
    assert taxonomy["tool_result_ids"] == ["call-read", "call-write"]
    assert taxonomy["tool_pairs"] == ["call-read", "call-write"]
    assert taxonomy["tool_calls_without_results"] == []
    assert taxonomy["tool_results_without_calls"] == []
    assert taxonomy["shadow_classes"]["transcript:assistant_tool"] == 1
    assert taxonomy["shadow_classes"]["provider_tool:result"] == 2
    assert [fact["call_arguments"] for fact in taxonomy["tool_pair_facts"]] == [{"path": "a"}, {"path": "b"}]


def test_pi_native_thinking_plus_text_fixture_preserves_both_blocks(tmp_path) -> None:
    native = tmp_path / "thinking-text.jsonl"
    native.write_text(
        "\n".join(
            [
                json.dumps({"type": "session", "id": "native-session"}),
                json.dumps(
                    {
                        "type": "message",
                        "id": "assistant-thinking-text",
                        "message": {
                            "role": "assistant",
                            "model": "fixture-model",
                            "provider": "fixture-provider",
                            "content": [
                                {"type": "thinking", "thinking": "reason first"},
                                {"type": "text", "text": "final answer"},
                            ],
                            "stopReason": "stop",
                            "usage": {"output": 1},
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    rows, _session_id, metadata = pi_transcript_rows(native)
    taxonomy = pi_native_shadow_taxonomy(rows, metadata)
    assistant = next(row for row in rows if row.get("type") == "assistant")

    assert assistant["text"] == "final answer"
    assert assistant["thinking"] == ["reason first"]
    assert metadata["native_shapes"]["message/assistant/text+thinking"] == 1
    assert taxonomy["shadow_classes"]["transcript:assistant_reasoning"] == 1


@pytest.mark.parametrize(("host_fails", "declared"), ((True, "runtime_host"), (False, None)))
def test_pi_control_identity_wait_declares_the_runtime_host_only_for_a_read_it_failed(monkeypatch, host_fails, declared) -> None:
    from zerg.qa import wait_kind

    def diagnostic(*_args):
        if host_fails:
            raise RuntimeHostError(503, "unavailable")
        # Served, and without the identity: the engine may not have registered the lease yet.
        return {"shadow": {"fact_sources": {"control": {"subject_key": "connection:other:lease"}}}}

    ticks = iter((0.0, 0.0, 31.0))
    monkeypatch.setattr(helm, "_runtime_get", diagnostic)
    monkeypatch.setattr(helm.time, "monotonic", lambda: next(ticks))
    monkeypatch.setattr(helm.time, "sleep", lambda _seconds: None)

    with pytest.raises(RuntimeError, match="timed out waiting for Runtime Host managed control identity") as timed_out:
        helm._wait_runtime_control_identity(
            "https://runtime.example",
            "token",
            family=PI_FAMILY,
            session_id="session-1",
            state={"connection_id": "c", "lease_generation": "l"},
            timeout=30,
            bound=PI_FAMILY.control_bound,
        )
    assert wait_kind.waited_on(timed_out.value) == declared
