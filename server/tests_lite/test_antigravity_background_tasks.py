"""Antigravity background tasks, failed calls and task notices, as the server serves them.

Fixtures are hand-written in the shape engine/src/pipeline/parser.rs emits for
Antigravity (engine/tests/fixtures/golden/antigravity/background.*): result
rows carry ``item.outcome`` (``failed`` or ``background``), a background handle
records a ``running`` ``delegation.background`` fact naming the call that
started it, and a finished, cancelled or fired task notice records a
``delegation.task_notification`` fact.
"""

from __future__ import annotations

import json
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from uuid import uuid4

import pytest

from zerg.provider_contract.provider_interaction_semantics import INTERACTION_PROVIDER_NOTIFICATION
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_PROVIDER_SYSTEM
from zerg.provider_contract.provider_interaction_semantics import classify_provider_interaction
from zerg.provider_contract.provider_interaction_semantics import semantic_event_included
from zerg.provider_contract.provider_interaction_semantics import semantic_projection_facts
from zerg.provider_contract.provider_interaction_semantics import title_eligible_provider_event

CONV = "11111111-2222-4333-8444-555555555555"
PREAMBLE = (
    "The following is a <SYSTEM_MESSAGE> not actually sent by the user. "
    "It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n"
)


@pytest.fixture(autouse=True)
def _test_settings(monkeypatch):
    monkeypatch.setenv("DATABASE_URL", "sqlite://")
    monkeypatch.setenv("TESTING", "1")


def _system_message(body: str, *, sender: str = f"{CONV}/task-18", source: str = "SYSTEM") -> dict[str, object]:
    return {
        "step_index": 34,
        "source": source,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-11-23T20:16:46Z",
        "content": f"{PREAMBLE}[Message] timestamp=2026-11-23T20:16:17Z sender={sender} priority=MESSAGE_PRIORITY_HIGH content={body}\n"
        "</SYSTEM_MESSAGE>",
    }


# --- S1: item outcome is an accepted item fact ------------------------------


@pytest.mark.parametrize("outcome", ["failed", "background"])
def test_render_object_accepts_tool_outcome(tmp_path, outcome):
    from tests_lite.test_storage_v2_render_objects import _spec
    from zerg.storage_v2.render_objects import read_render_object
    from zerg.storage_v2.render_objects import seal_render_object

    base = _spec()
    spec = replace(base, records=(replace(base.records[0], item={"outcome": outcome}),))
    sealed = seal_render_object(tmp_path, spec)
    decoded = read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)
    assert decoded.spec.records[0].item == {"outcome": outcome}


def test_render_object_rejects_unknown_tool_outcome():
    from tests_lite.test_storage_v2_render_objects import _spec
    from zerg.storage_v2.render_objects import RenderObjectValidationError
    from zerg.storage_v2.render_objects import encode_render_object

    base = _spec()
    with pytest.raises(RenderObjectValidationError):
        encode_render_object(replace(base, records=(replace(base.records[0], item={"outcome": "running"}),)))


def test_served_item_facts_and_tool_state_accept_the_new_values():
    from zerg.services.session_views import EventResponse

    served = EventResponse.model_validate(
        {
            "id": "e1",
            "role": "tool",
            "timestamp": "2026-11-23T20:16:46Z",
            "tool_name": "run_command",
            "item": {"outcome": "failed"},
            "tool_call_state": "failed",
        }
    )
    assert served.item is not None and served.item.outcome == "failed"
    assert served.tool_call_state is not None and served.tool_call_state.value == "failed"


# --- S2: task notices are provider notifications ----------------------------


@pytest.mark.parametrize(
    "body",
    [
        f'Task id "{CONV}/task-18" finished with result:\nCommand exited with code 0.',
        f'Task id "{CONV}/task-1376" was canceled with result:\nTool execution was canceled',
        "Check if the frame extraction finished, then start the next phase.",
    ],
    ids=["finished", "canceled", "timer-fire"],
)
def test_antigravity_task_notice_is_a_provider_notification(body):
    raw = _system_message(body)
    stripped = body
    classification = classify_provider_interaction("antigravity", role="system", content_text=stripped, raw_json=json.dumps(raw))
    assert classification["interaction_kind"] == INTERACTION_PROVIDER_NOTIFICATION
    assert classification["title_eligible"] is False
    # The write path (storage wire) reads it the same way, and raw evidence wins.
    facts = semantic_projection_facts(
        "antigravity", role="system", content_text=stripped, raw_json=raw, interaction_kind=INTERACTION_PROVIDER_SYSTEM
    )
    assert facts["interaction_kind"] == INTERACTION_PROVIDER_NOTIFICATION
    # Out of search, titles and turns.
    assert not semantic_event_included("antigravity", role="system", content_text=stripped, raw_json=raw)
    assert not semantic_event_included(
        "antigravity", role="system", content_text=stripped, interaction_kind=INTERACTION_PROVIDER_NOTIFICATION
    )
    assert not title_eligible_provider_event("antigravity", role="system", content_text=stripped, raw_json=raw)


@pytest.mark.parametrize(
    "raw",
    [
        # Progress pings are polling noise.
        _system_message("Background command is still running after 180s: git pull --rebase origin main"),
        # A hook injection comes from SYSTEM_SDK.
        _system_message(f'Task id "{CONV}/task-18" finished with result:\nok', source="SYSTEM_SDK"),
        # A subagent's message has a conversation sender, not a task.
        _system_message("I finished the audit.", sender=CONV),
        # Antigravity's efficiency nag has no [Message] envelope.
        {"source": "SYSTEM", "type": "SYSTEM_MESSAGE", "content": "Reminder: work efficiently. In this turn, issue in parallel ..."},
        # A pasted envelope in a user prompt is not system evidence.
        {"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": _system_message("x")["content"]},
    ],
    ids=["progress-ping", "system-sdk", "subagent-message", "reminder", "user-paste"],
)
def test_other_antigravity_system_text_stays_hidden(raw):
    role = "user" if raw["source"] == "USER_EXPLICIT" else "system"
    kind = classify_provider_interaction("antigravity", role=role, content_text=str(raw["content"]), raw_json=raw)["interaction_kind"]
    assert kind != INTERACTION_PROVIDER_NOTIFICATION
    if role == "system":
        assert kind == INTERACTION_PROVIDER_SYSTEM
        assert not semantic_event_included("antigravity", role="system", content_text=str(raw["content"]), interaction_kind=kind)


GOLDEN = Path(__file__).resolve().parents[2] / "engine" / "tests" / "fixtures" / "golden" / "antigravity"


def test_golden_fixture_notices_match_the_engine():
    """Every SYSTEM_MESSAGE in the engine's background fixture classifies as the engine typed it."""
    raw_records = [json.loads(line) for line in (GOLDEN / "background.jsonl").read_text().splitlines() if line.strip()]
    expected = json.loads((GOLDEN / "background.expected.json").read_text())["events"]
    engine_system_types = [
        event["raw_type"] for event in expected if event["raw_type"] in {"antigravity_system", "antigravity_task_notification"}
    ]
    system_records = [raw for raw in raw_records if raw.get("type") == "SYSTEM_MESSAGE"]
    assert len(system_records) == len(engine_system_types)
    for raw, raw_type in zip(system_records, engine_system_types, strict=True):
        kind = classify_provider_interaction("antigravity", role="system", content_text=None, raw_json=raw)["interaction_kind"]
        assert (kind == INTERACTION_PROVIDER_NOTIFICATION) == (raw_type == "antigravity_task_notification"), raw["content"][-200:]


def test_task_notice_envelope_is_antigravity_only():
    raw = _system_message(f'Task id "{CONV}/task-18" finished with result:\nok')
    assert classify_provider_interaction("claude", role="system", content_text="x", raw_json=raw)["interaction_kind"] != (
        INTERACTION_PROVIDER_NOTIFICATION
    )


# --- S3: served tool states, task join and notice enrichment ----------------


def _session(*, provider: str = "antigravity", lifecycle: str = "open"):
    return SimpleNamespace(provider=provider, runtime_display=SimpleNamespace(lifecycle=lifecycle), session_state=None)


def _event(event_id, pos, *, role, tool_name=None, tool_input=None, call_id=None, item=None, content=None, kind=None, sub=0):
    return {
        "event_id": event_id,
        "cursor": f"c-{event_id}",
        "timestamp": datetime(2026, 12, 2, 16, 21, pos % 60, tzinfo=UTC).isoformat(),
        "role": role,
        "content_text": content,
        "interaction_kind": kind,
        "tool_name": tool_name,
        "tool_input_json": tool_input,
        "tool_output_text": None,
        "tool_call_id": call_id,
        "branch_kind": None,
        "item": item,
        "raw_locator": {"source_position": pos, "event_subordinal": sub, "source_envelope_id": "env-1"},
    }


def _fact(kind, pos, payload):
    return {"kind": kind, "at": datetime(2026, 12, 2, 16, 21, pos % 60, tzinfo=UTC).isoformat(), "source_position": pos, "payload": payload}


def _started(task, call_id, pos, summary="Launch the training run"):
    return _fact(
        "delegation.background",
        pos,
        {
            "task_id": task,
            "tool_use_id": call_id,
            "status": "running",
            "summary": summary,
            "tool_name": "run_command",
            "source": "antigravity_task_started",
        },
    )


def _notice(task, status, pos):
    # The engine leaves a notice's output on the notice row, not in its fact.
    return _fact("delegation.task_notification", pos, {"task_id": task, "status": status, "source": "antigravity_task_notice"})


def _page(events, facts, *, lifecycle="open"):
    from zerg.services.storage_v2_workspace import _page_items

    items, _ = _page_items(
        owner_id=42,
        session_id=uuid4(),
        session=_session(lifecycle=lifecycle),
        anchor="tail",
        cursor=None,
        page={"events": events, "total": len(events), "has_more": False, "next_cursor": None},
        receipts=[],
        facts=facts,
        media_refs=None,
    )
    return {item["event"]["id"]: item["event"] for item in items}


def _background_call(call_id, pos):
    return [
        _event(
            f"call-{call_id}",
            pos,
            role="assistant",
            tool_name="run_command",
            tool_input={"CommandLine": "python train.py"},
            call_id=call_id,
        ),
        _event(
            f"result-{call_id}",
            pos + 1,
            role="tool",
            tool_name="run_command",
            call_id=call_id,
            item={"outcome": "background"},
        ),
    ]


def test_failed_result_marks_the_call_and_the_result_failed():
    events = [
        _event("call", 10, role="assistant", tool_name="read_file", tool_input={"Path": "/x"}, call_id="antigravity-10-0"),
        _event("result", 11, role="tool", tool_name="read_file", call_id="antigravity-10-0", item={"outcome": "failed"}),
        _event("ok-call", 12, role="assistant", tool_name="read_file", tool_input={"Path": "/y"}, call_id="antigravity-12-0"),
        _event("ok-result", 13, role="tool", tool_name="read_file", call_id="antigravity-12-0"),
    ]
    served = _page(events, [])
    assert served["call"]["tool_call_state"] == "failed"
    assert served["result"]["tool_call_state"] == "failed"
    assert served["ok-call"]["tool_call_state"] == "completed"


def test_background_call_runs_until_its_task_notice_arrives():
    events = _background_call("antigravity-20-0", 20)
    started = _started("task-21", "antigravity-20-0", 21)

    running = _page(events, [started])
    assert running["call-antigravity-20-0"]["tool_call_state"] == "running"
    assert running["result-antigravity-20-0"]["tool_call_state"] == "running"

    finished = _page(events, [_notice("task-21", "completed", 40), started])
    assert finished["call-antigravity-20-0"]["tool_call_state"] == "completed"

    fired = _page(events, [_notice("task-21", "fired", 40), started])
    assert fired["call-antigravity-20-0"]["tool_call_state"] == "completed"

    cancelled = _page(events, [_notice("task-21", "cancelled", 40), started])
    assert cancelled["call-antigravity-20-0"]["tool_call_state"] == "dropped"


def test_a_runtime_restart_ends_every_task_started_before_it():
    events = _background_call("antigravity-20-0", 20) + _background_call("antigravity-50-0", 50)
    stop_all = _fact("delegation.task_notification", 30, {"task_id": "*", "status": "cancelled", "source": "antigravity_all_tasks_stopped"})
    facts = [
        _started("task-51", "antigravity-50-0", 51),
        stop_all,
        _started("task-21", "antigravity-20-0", 21),
    ]
    served = _page(events, facts)
    assert served["call-antigravity-20-0"]["tool_call_state"] == "dropped"
    # A task started after the restart is unaffected.
    assert served["call-antigravity-50-0"]["tool_call_state"] == "running"


def test_claude_pending_agent_count_is_not_a_task():
    events = _background_call("antigravity-20-0", 20)
    claude_background = _fact("delegation.background", 21, {"pending_background_agents": 2})
    served = _page(events, [claude_background])
    assert served["call-antigravity-20-0"]["tool_call_state"] == "completed"


def test_background_call_without_task_facts_reads_completed():
    # History recorded before the engine wrote task facts must never show running.
    served = _page(_background_call("antigravity-20-0", 20), [])
    assert served["call-antigravity-20-0"]["tool_call_state"] == "completed"
    assert served["result-antigravity-20-0"]["tool_call_state"] == "completed"


def test_background_call_in_a_closed_session_reads_completed():
    events = _background_call("antigravity-20-0", 20)
    served = _page(events, [_started("task-21", "antigravity-20-0", 21)], lifecycle="closed")
    assert served["call-antigravity-20-0"]["tool_call_state"] == "completed"


def test_task_notice_is_served_with_the_call_that_started_it():
    events = [
        *_background_call("antigravity-20-0", 20),
        _event(
            "notice",
            40,
            role="system",
            content='Task id "x/task-21" finished with result:\nok',
            kind="provider_notification",
        ),
    ]
    served = _page(events, [_notice("task-21", "completed", 40), _started("task-21", "antigravity-20-0", 21)])
    notification = served["notice"]["task_notification"]
    assert notification["task_id"] == "task-21"
    assert notification["status"] == "completed"
    assert notification["tool_use_id"] == "antigravity-20-0"
    assert notification["summary"] == "Launch the training run"
    assert notification["tool_name"] == "run_command"
    assert notification["result"] == "ok"


def test_fired_timer_keeps_its_own_summary():
    events = [_event("fire", 50, role="system", content="Check the run", kind="provider_notification")]
    fired = _fact("delegation.task_notification", 50, {"task_id": "task-30", "status": "fired", "summary": "Check the run"})
    started = _started("task-30", "antigravity-29-0", 30, summary="in 45m")
    notification = _page(events, [fired, started])["fire"]["task_notification"]
    assert notification["summary"] == "Check the run"
    assert notification["tool_use_id"] == "antigravity-29-0"


def test_manage_task_rows_name_their_task():
    kill = {"Action": "kill", "TaskId": f"{CONV}/task-21"}
    status = {"Action": "status", "TaskId": f"{CONV}/task-21"}
    unknown = {"Action": "kill", "TaskId": f"{CONV}/task-99"}
    events = [
        _event("kill", 60, role="assistant", tool_name="manage_task", tool_input=kill, call_id="antigravity-60-0"),
        _event("status", 60, role="assistant", tool_name="manage_task", tool_input=status, call_id="antigravity-60-1", sub=1),
        _event("unknown", 60, role="assistant", tool_name="manage_task", tool_input=unknown, call_id="antigravity-60-2", sub=2),
    ]
    served = _page(events, [_started("task-21", "antigravity-20-0", 21)])
    assert served["kill"]["tool_intent"] == "Stop: Launch the training run"
    assert served["kill"]["tool_intent_source"] == "derived"
    assert served["kill"]["tool_target"] == "task-21"
    assert served["kill"]["tool_presentation"]["tier"] == "action"
    assert served["status"]["tool_intent"] == "Check: Launch the training run"
    assert served["status"]["tool_presentation"]["tier"] == "noise"
    assert served["unknown"]["tool_intent"] == "Stop task-99"
    assert served["unknown"]["tool_target"] == "task-99"


# --- S4: manage_task presentation -------------------------------------------


@pytest.mark.parametrize(
    ("args", "tier", "aggregate", "color", "icon"),
    [
        ({"Action": "kill", "TaskId": f"{CONV}/task-7"}, "action", None, "warning", "$"),
        ({"Action": '"kill"', "TaskId": f'"{CONV}/task-7"'}, "action", None, "warning", "$"),
        ({"Action": "send_input", "TaskId": f"{CONV}/task-7"}, "action", None, "warning", "$"),
        ({"Action": "status", "TaskId": f"{CONV}/task-7"}, "noise", "wait", "tertiary", "…"),
        ({"Action": "list"}, "noise", "wait", "tertiary", "…"),
    ],
    ids=["kill", "kill-json-quoted", "send-input", "status", "list"],
)
def test_manage_task_presentation_depends_on_action(args, tier, aggregate, color, icon):
    from zerg.services.tool_presentation import project_tool_presentation

    presentation = project_tool_presentation("manage_task", args, provider="antigravity")
    assert presentation is not None
    assert presentation["label"] == "Shell"
    assert (presentation["tier"], presentation["aggregate"], presentation["color"], presentation["icon"]) == (tier, aggregate, color, icon)
    # The raw input is untouched.
    assert presentation["tool_input_json"] == args


def test_manage_task_call_text_without_a_task_map():
    from zerg.services.tool_presentation import call_text_for

    assert call_text_for("manage_task", {"Action": '"kill"', "TaskId": f'"{CONV}/task-7"'}, provider="antigravity") == {
        "tool_intent": "Stop task-7",
        "tool_intent_source": "derived",
        "tool_target": "task-7",
    }
    assert call_text_for("manage_task", json.dumps({"Action": "status", "TaskId": f"{CONV}/task-7"}))["tool_intent"] == "Check task-7"
    assert call_text_for("manage_task", {"Action": "send_input", "TaskId": f"{CONV}/task-7"})["tool_intent"] == "Send input to task-7"
    assert call_text_for("manage_task", {"Action": "list"}) == {
        "tool_intent": "List background tasks",
        "tool_intent_source": "derived",
        "tool_target": None,
    }


@pytest.mark.parametrize(
    ("tool", "phrase"),
    [
        ("manage_task", "Checking a background task"),
        ('manage_task {"Action": "status", "TaskId": "c/task-7"}', "Checking a background task"),
        ('manage_task {"Action": "kill", "TaskId": "c/task-7"}', "Stopping a background task"),
        ('manage_task {"Action": "send_input", "TaskId": "c/task-7"}', "Sending input to a background task"),
        ("ask_question", "Asking a question"),
    ],
)
def test_manage_task_status_phrase(tool, phrase):
    from zerg.services.tool_presentation import tool_status_phrase

    assert tool_status_phrase(tool) == phrase


# --- S6: live Console tool previews -----------------------------------------


def _live_tool_event(tool_name, command):
    payload = {
        "progress_kind": "console_live_tool_item",
        "turn_id": "turn-1",
        "item_id": "run-1:tool:call-1",
        "command": command,
        "output": "",
        "status": "running",
        "seq": 3,
        "completed": False,
    }
    if tool_name is not None:
        payload["tool_name"] = tool_name
    return SimpleNamespace(
        session_id=uuid4(),
        provider="antigravity",
        source="antigravity_acp",
        kind="progress_signal",
        payload=payload,
        thread_id=None,
        occurred_at=datetime(2026, 12, 2, 16, 21, tzinfo=UTC),
    )


def test_live_preview_serves_a_command_only_for_command_tools():
    from zerg.services.session_live_previews import preview_payload_from_runtime_event

    shell = preview_payload_from_runtime_event(_live_tool_event("run_command", "python train.py"), observation_id="o1")
    assert shell is not None
    assert shell["tool_name"] == "run_command"
    assert shell["tool_input_json"] == {"command": "python train.py"}
    assert shell["tool_intent"] == "python train.py"

    unnamed = preview_payload_from_runtime_event(_live_tool_event(None, "sleep 6"), observation_id="o1")
    assert unnamed is not None and unnamed["tool_name"] == "exec" and unnamed["tool_input_json"] == {"command": "sleep 6"}

    kill = preview_payload_from_runtime_event(_live_tool_event("manage_task", "stop task-7"), observation_id="o1")
    assert kill is not None
    assert kill["tool_name"] == "manage_task"
    assert kill["tool_input_json"] == {"summary": "stop task-7"}
    assert kill["tool_intent"] == "stop task-7"
    assert kill["tool_intent_source"] == "derived"

    read = preview_payload_from_runtime_event(_live_tool_event("read_file", "/work/docs/b.md"), observation_id="o1")
    assert read is not None and read["tool_input_json"] == {"summary": "/work/docs/b.md"}


def test_compact_timeline_facts_include_open_background_tasks_matching_detail(tmp_path):
    """Open sessions on compact timeline reads keep delegation background facts so row == detail."""
    from zerg.catalogd.models import SessionProviderFact
    from zerg.catalogd.schema import create_catalog_engine
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import _assemble_session_facts
    from zerg.models.live_store import LiveSessionCatalog

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    now = datetime(2026, 12, 3, 22, 0, tzinfo=UTC)
    sid = str(uuid4())
    try:
        with engine.begin() as conn:
            conn.execute(
                LiveSessionCatalog.__table__.insert().values(
                    session_id=sid,
                    provider="antigravity",
                    environment="development",
                    started_at=now,
                    ended_at=None,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    tool_calls=1,
                    created_at=now,
                    updated_at=now,
                )
            )
            conn.execute(
                SessionProviderFact.__table__.insert().values(
                    session_id=sid,
                    kind="delegation.background",
                    at=now,
                    source_epoch=str(uuid4()),
                    source_position=21,
                    payload_json=json.dumps(
                        {
                            "task_id": "task-21",
                            "tool_use_id": "antigravity-20-0",
                            "status": "running",
                            "summary": "Launch the training run",
                            "tool_name": "run_command",
                            "source": "antigravity_task_started",
                        }
                    ),
                    commit_seq=1,
                    created_at=now,
                )
            )

        with engine.connect() as conn:
            compact_rows = _assemble_session_facts(conn, session_ids=[sid], compact=True, observed_at=now)
            detail_rows = _assemble_session_facts(conn, session_ids=[sid], compact=False, observed_at=now)

        assert len(compact_rows) == 1 and len(detail_rows) == 1
        compact_kinds = {f["kind"] for f in compact_rows[0].get("provider_facts", [])}
        detail_kinds = {f["kind"] for f in detail_rows[0].get("provider_facts", [])}
        assert "delegation.background" in compact_kinds
        assert compact_kinds == detail_kinds
    finally:
        engine.dispose()
