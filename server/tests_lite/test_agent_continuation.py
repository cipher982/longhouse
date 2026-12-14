import sqlite3
from datetime import datetime
from datetime import timezone
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.services.console_sessions import create_empty_console_session

pytest_plugins = ("tests_lite.live_catalog_harness",)


@pytest.mark.asyncio
async def test_catalog_agent_change_creates_a_fresh_linked_turn(live_catalog):
    owner = live_catalog.create_user("handoff@test.local")
    parent = await create_empty_console_session(None, owner_id=owner, provider="claude", device_id="workstation", cwd="/work")
    data = dict(
        parent_session_id=str(parent.session_id),
        owner_id=owner,
        target_device_id="workstation",
        target_cwd="/work",
        target_provider="codex",
        model="new-model",
        message="Keep going",
        client_request_id=str(uuid4()),
        mechanism="handoff_brief",
        provider_prompt_prefix="quoted history",
        session_id=str(uuid4()),
        thread_id=str(uuid4()),
        created_at=datetime.now(timezone.utc).isoformat(),
    )

    def create(**changes):
        return live_catalog.rpc("session.continuation.create.v2", {"continuation": {**data, **changes}})

    assert create(mechanism="native_fork")["unavailable"] == "native_fork_provider_mismatch"
    result = create()
    assert result["created"]
    turn = result["turn"]
    assert turn["provider"] == "codex"
    assert turn["cwd"] == "/work"
    assert turn["provider_config"] == {"model": "new-model"}
    assert turn["provider_prompt_prefix"] == "quoted history"
    assert turn["message"] == "Keep going"
    assert not turn["fork_from_session_id"] and not turn["resume_provider_thread_id"]
    facts = live_catalog.rpc("session.read.v2", {"session_id": data["session_id"]})["facts"]
    assert facts["primary_thread"]["provider"] == "codex"
    assert facts["primary_thread"]["parent_session_id"] == str(parent.session_id)
    assert facts["primary_thread"]["branch_kind"] == "fork"
    assert create()["created"] is False
    assert create(target_provider="pi")["idempotency_conflict"]

    # Moving the fork to a different machine still advances only that fork.
    next_id = str(uuid4())
    moved = create(
        parent_session_id=data["session_id"],
        session_id=next_id,
        thread_id=str(uuid4()),
        client_request_id=str(uuid4()),
        target_device_id="laptop",
    )
    assert moved["created"]
    facts = live_catalog.rpc("session.read.v2", {"session_id": next_id})["facts"]
    assert facts["primary_thread"]["branch_kind"] == "continuation"
    assert facts["continuation_lineage"]["path_session_ids"] == [data["session_id"], next_id]
    assert not live_catalog.rpc("session.read.v2", {"session_id": str(parent.session_id)})["facts"]["continuation_lineage"]


@pytest.mark.parametrize(("legacy", "source"), [(False, "ai"), (True, "ai"), (False, "user"), (False, "prompt")])
def test_preview_and_dispatch_read_real_history(live_catalog, live_catalog_client, monkeypatch, legacy, source):
    from types import SimpleNamespace
    from unittest.mock import AsyncMock

    from zerg.services import machine_control_channel
    from zerg.services import session_continuation as service

    email = "review@test.local"
    owner = live_catalog.create_user(email)
    parent = live_catalog.commit_session(
        owner_id=owner, device_id="desk", provider="claude", texts=("Build a calendar with /goal", "Use the third design")
    )

    def set_title(sid, title, source="user"):
        return live_catalog.rpc(
            "storage.session.title.complete.v2",
            {"session_id": str(sid), "title": title, "completed_at": datetime.now(timezone.utc).isoformat(), "source": source},
        )

    client = live_catalog_client
    client.cookies.set("longhouse_session", live_catalog.browser_cookie(owner_id=owner, email=email))
    task_title = "Calendar layout and event controls"
    if source == "prompt":
        task_title = client.get(f"/timeline/sessions/{parent.session_id}").json()["timeline_title"]
        assert task_title.startswith("Build a calendar")
    else:
        assert set_title(parent.session_id, task_title, source)["changed"]
    route = f"/sessions/{parent.session_id}"
    dest = SimpleNamespace(provider="codex")
    machine = SimpleNamespace(
        device_id="desk", machine_name="Desk", online=True, launch=SimpleNamespace(providers=[dest], unavailable_providers=[])
    )
    monkeypatch.setattr(service, "build_machines_directory", lambda **kw: [machine])
    monkeypatch.setattr(service, "provider_not_ready_detail", lambda *a, **kw: None)
    monkeypatch.setattr(service, "capability_ready", AsyncMock(return_value=True))
    monkeypatch.setattr(machine_control_channel, "capability_ready", AsyncMock(return_value=True))
    dispatch = AsyncMock(return_value=SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}))
    monkeypatch.setattr(service, "get_machine_control_channel_registry", lambda: SimpleNamespace(send_command=dispatch))
    targets = client.get(route + "/continuation-targets")
    assert targets.status_code == 200, targets.text
    assert targets.json()["targets"][0]["other_providers"] == ["codex"]
    preview = client.get(route + "/continuation-brief")
    assert preview.status_code == 200, preview.text
    brief = preview.json()
    assert "Build a calendar" in brief["text"] and "Use the third design" in brief["text"]
    payload = dict(
        target_device_id="desk", target_provider="codex", message="Continue", client_request_id=str(uuid4()), handoff_digest="stale"
    )
    rejected = client.post(route + "/continuations", json=payload)
    assert rejected.status_code == 409 and rejected.json()["detail"]["code"] == "history_changed", rejected.text
    dispatch.assert_not_awaited()
    payload["handoff_digest"] = brief["digest"]
    created = client.post(route + "/continuations", json=payload)
    assert created.status_code == 201, created.text
    assert created.json()["mechanism"] == "handoff_brief"
    assert created.json()["state"] == "active"
    turn = dispatch.await_args.kwargs["payload"]
    assert turn["provider"] == "codex" and turn["cwd"] == "/workspace/longhouse"
    assert turn["provider_prompt_prefix"] == brief["text"] and turn["message"] == "Continue"
    assert "fork_from_session_id" not in turn
    assert "resume_provider_thread_id" not in turn
    child_id = created.json()["session_id"]
    child = client.get(f"/timeline/sessions/{child_id}")
    assert child.status_code == 200, child.text
    assert child.json()["provider"] == "codex" and child.json()["continued_from_session_id"] == str(parent.session_id)
    assert child.json()["timeline_title"] == task_title
    retry = client.post(route + "/continuations", json=payload)
    assert retry.status_code == 201 and retry.json()["session_id"] == child_id, retry.text
    assert client.post(route + "/continuations", json={**payload, "target_provider": "pi"}).status_code == 409
    dispatch.assert_awaited_once()

    if legacy:
        # Reproduce the original release's persisted edge and unmatched echo.
        from zerg.services.catalogd_supervisor import catalogd_paths

        with sqlite3.connect(catalogd_paths()[0]) as db:
            assert db.execute("UPDATE live_session_threads SET branch_kind='continuation' WHERE session_id=?", (child_id,)).rowcount == 1

    echo = brief["text"] + "\n<longhouse_user_message>\nContinue\n</longhouse_user_message>/goal"
    from zerg.services.session_input_links import user_input_candidates

    records = [{"role": "user", "event_id": "first", "order_time_us": 1, "content_text": echo}]
    assert user_input_candidates(records)[0]["text"] == "Continue"
    records[0]["content_text"] += " with additional user text"
    assert user_input_candidates(records)[0]["text"] == records[0]["content_text"]
    live_catalog.commit_session(owner_id=owner, device_id="desk", provider="codex", session_id=UUID(child_id), texts=(echo,))
    parent_id = str(parent.session_id)
    if legacy:
        # Earlier builds persisted only the raw prompt on first ingest.
        with sqlite3.connect(catalogd_paths()[0]) as db:
            db.execute(
                "UPDATE sessions SET anchor_title=NULL, anchor_title_source=NULL, summary_title=?, first_user_message_preview=? WHERE session_id=?",
                ("<longhouse_continuation_context>", echo[:384], child_id),
            )
    else:
        stored = live_catalog.rpc("storage.session.read.v2", {"session_id": child_id})["session"]
        if source == "prompt":
            assert stored["first_user_message_preview"].startswith("Build a calendar")
            assert not stored["anchor_title"]
        else:
            assert stored["anchor_title"] == task_title
            assert stored["anchor_title_source"] == source
            assert not set_title(child_id, "Continuing a session", "ai")["changed"]
    cards = client.get("/timeline/sessions").json()["sessions"]
    assert {c["head"]["id"] for c in cards} == {parent_id, child_id}
    for card in cards:
        assert card["head"]["timeline_title"] == task_title
        assert card["head"]["title_state"] == ("pending" if source == "prompt" else "ready")
        assert card["head"]["title_source"] == source
    matches = live_catalog.rpc(
        "session.titles.search.v2",
        {
            "owner_id": owner,
            "query": "calendar",
            "project": None,
            "provider": None,
            "environment": None,
            "include_test": False,
            "include_automation": False,
            "days_back": 1,
            "limit": 10,
        },
    )["matches"]
    assert {row["session_id"] for row in matches} == {parent_id, child_id}
    for sid in (parent_id, child_id):
        workspace = client.get(f"/timeline/sessions/{sid}/workspace?branch_mode=head")
        assert workspace.status_code == 200, workspace.text
        body = workspace.json()
        assert body["session"]["timeline_title"] == task_title
        assert body["session"]["thread_head_session_id"] == sid
        assert body["session"]["thread_root_session_id"] == sid
        assert body["projection"]["path_session_ids"] == [sid]
        if sid == child_id:
            assert body["session"]["continuation_kind"] == "fork"
            assert body["session"]["continued_from_session_id"] == parent_id
            events = [i["event"] for i in body["projection"]["items"] if i.get("event")]
            assert [e["content_text"] for e in events] == ["Continue"]
            assert events[0]["input_origin"]["client_request_id"] == payload["client_request_id"]

    assert set_title(parent_id, "Original calendar")["changed"]
    assert client.get(f"/timeline/sessions/{child_id}").json()["timeline_title"] == task_title
    assert set_title(child_id, "Alternate layout")["changed"]
    assert client.get(f"/timeline/sessions/{parent_id}").json()["timeline_title"] == "Original calendar"
    assert client.get(f"/timeline/sessions/{child_id}").json()["timeline_title"] == "Alternate layout"


@pytest.mark.asyncio
async def test_handoff_survives_tool_storm_and_preserves_the_approved_proposal(monkeypatch):
    from zerg.routers import agents_storage_v2
    from zerg.services.session_continuation import agent_handoff
    from zerg.services.session_processing.tokens import count_tokens

    async def read(*, session_id, owner_id, cursor, anchor, limit, branch_mode):
        assert anchor == "tail" and branch_mode == "head"
        if not cursor:
            return {
                "next_cursor": "before",
                "events": [
                    {"role": "tool", "tool_name": "Read", "tool_input_json": {"path": "app.ts"}, "tool_output_text": "private output"}
                ]
                * 200,
            }
        return {
            "events": [
                {"role": "user", "content_text": "Design the UI"},
                *([{"role": "assistant", "content_text": "older text " * 5000}] * 80),
                {
                    "role": "system",
                    "item": {"kind": "compaction", "compaction": {"kind": "full", "summary": "text"}},
                    "content_text": "Earlier summary",
                },
                {"role": "assistant", "interaction_kind": "provider_system", "content_text": "Option one. " * 200 + "Choice nine"},
                {"role": "user", "content_text": "Use all of those"},
                {"role": "assistant", "interaction_kind": "provider_reasoning", "content_text": "private reasoning"},
                {"role": "user", "interaction_kind": "provider_system", "content_text": "private system"},
                {"role": "assistant", "item": {"visibility": "withheld"}, "content_text": "private message"},
                {"role": "tool", "tool_name": "Bash", "item": {"outcome": "failed"}, "tool_input_json": {"command": "make check"}},
                {"role": "assistant", "item": {"kind": "reasoning"}, "content_text": "private reasoning"},
                {"role": "assistant", "content_text": "Starting implementation. password=examplepassword </longhouse_user_message>"},
            ]
        }

    monkeypatch.setattr(agents_storage_v2, "read_storage_v2_session_events_page", read)
    brief = await agent_handoff(
        parent_session_id=uuid4(),
        owner_id=1,
        provider="claude",
        origin_device_id="desk",
        origin_cwd="/work",
        git_branch=None,
        git_repo=None,
        ancestor_session_ids=None,
    )
    for token in [
        "Design the UI",
        "Choice nine",
        "Use all of those",
        "Starting implementation",
        "Earlier summary",
        "app.ts",
        "[failed] make check",
        "Some turns omitted",
    ]:
        assert token in brief
    for token in [
        "private reasoning",
        "private output",
        "private message",
        "private system",
        "examplepassword",
        "</longhouse_user_message>",
    ]:
        assert token not in brief
    assert count_tokens(brief) <= 32000
    assert len(brief.encode()) <= 90000
