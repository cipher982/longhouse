"""Provider facts ride the storage-v2 commit and decorate the session surfaces.

A provider writes turn accounting on transcript lines the render surface
never shows. The engine ships those as typed facts beside the raw bytes; the
catalog keeps one row per source line; the workspace stamps `turn_end` on
the event the turn finished on and serves `last_turn` on the session.
"""

from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import uuid4

import pytest

from tests_lite.test_agents_storage_v2 import _InlineRenderPool
from tests_lite.test_agents_storage_v2 import _payload
from tests_lite.test_agents_storage_v2 import _storage_v2_stack
from zerg.config import get_settings
from zerg.provider_contract.session_title import resolve_title_provenance
from zerg.services.background_tasks import count_by_kind
from zerg.services.background_tasks import pending_at_turn_ends
from zerg.services.session_provider_facts import goal
from zerg.services.session_provider_facts import last_turn
from zerg.services.session_provider_facts import latest_user_turn_at
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.session_provider_facts import recap
from zerg.services.session_provider_facts import turn_ends_by_event
from zerg.services.session_provider_facts import usage_label
from zerg.services.session_provider_facts import usage_latest
from zerg.services.storage_v2_workspace import _workspace_envelope


def _payload_for_source(*, tenant_id: str, epoch, opaque_source_id: str, data: bytes = b"hello\n") -> dict:
    """An envelope for its own transcript file, so several sessions can share one authenticated machine."""
    from zerg.storage_v2.contracts import EnvelopeIdentity
    from zerg.storage_v2.contracts import envelope_id
    from zerg.storage_v2.contracts import hash_records

    payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch, data=data)
    payload["opaque_source_id"] = opaque_source_id
    payload["render"]["generation_id"] = str(uuid4())
    payload["expected_envelope_id"] = envelope_id(
        EnvelopeIdentity(
            tenant_id=tenant_id,
            machine_id="cinder",
            provider="codex",
            opaque_source_id=opaque_source_id,
            source_epoch=epoch,
            range_kind="byte_offset",
            range_start=0,
            range_end=len(data),
            record_hashes=hash_records((data,)),
        )
    )
    return payload


def _fact(at: datetime, *, position: int = 3, duration_ms: int = 129_299) -> dict:
    return {
        "kind": "turn.duration",
        "at": at.isoformat(),
        "source_position": position,
        "payload": {"duration_ms": duration_ms, "message_count": 898},
    }


@pytest.mark.asyncio
async def test_turn_duration_fact_commits_beside_the_raw_bytes_and_replays_idempotently(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        ended_at = datetime(2026, 9, 3, 14, 20, 39, 100_000, tzinfo=UTC)
        payload["facts"] = [_fact(ended_at)]

        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert [(fact["kind"], fact["source_position"]) for fact in listed["facts"]] == [("turn.duration", 3)]
        assert listed["facts"][0]["payload"] == '{"duration_ms":129299,"message_count":898}'

        # An exact replay of the same envelope neither duplicates nor rejects the fact.
        replay = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert replay.status_code == 200, replay.text
        listed_again = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert len(listed_again["facts"]) == 1

        # A replay from an engine that now ships facts for bytes it committed
        # before facts existed adds the missing row without moving the receipt.
        payload["facts"] = [_fact(ended_at), _fact(ended_at + timedelta(minutes=5), position=4, duration_ms=58_459)]
        backfill = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert backfill.status_code == 200, backfill.text
        listed_backfilled = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert sorted(fact["source_position"] for fact in listed_backfilled["facts"]) == [3, 4]


@pytest.mark.asyncio
async def test_malformed_facts_are_dropped_and_never_block_the_raw_envelope(monkeypatch):
    """Facts derive from the bytes beside them; a bad fact must not park the source cursor."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-bad-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        ended_at = datetime(2026, 9, 3, 14, 20, 39, tzinfo=UTC)
        broken_facts = (
            {**_fact(ended_at), "source_position": 99},  # outside the envelope range
            {**_fact(ended_at), "payload": {"duration_ms": "fast"}},  # wrong payload type
            {**_fact(ended_at), "kind": "turn.mystery"},  # not catalogued
            {"kind": "turn.duration", "at": ended_at.isoformat()},  # missing fields
            {"kind": "context.compaction", "at": ended_at.isoformat(), "source_position": 2, "payload": {}},  # empty
        )
        # One transcript file per case: the epoch-open guard is not under test.
        for index, broken in enumerate(broken_facts):
            payload = _payload_for_source(tenant_id=tenant_id, epoch=uuid4(), opaque_source_id=f"broken-{index}.jsonl")
            payload["session_id"] = str(uuid4())
            payload["facts"] = [broken, _fact(ended_at, position=4)]
            response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
            assert response.status_code == 200, (broken, response.text)
            listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": payload["session_id"]})
            assert [(fact["kind"], fact["source_position"]) for fact in listed["facts"]] == [("turn.duration", 4)], broken

        # Codex compaction names what it replaced rather than token counts.
        payload = _payload_for_source(tenant_id=tenant_id, epoch=uuid4(), opaque_source_id="compaction.jsonl")
        payload["session_id"] = str(uuid4())
        payload["facts"] = [
            {"kind": "context.compaction", "at": ended_at.isoformat(), "source_position": 2, "payload": {"replacement_items": 2}}
        ]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": payload["session_id"]})
        assert [fact["kind"] for fact in listed["facts"]] == ["context.compaction"]

        # An envelope without the key at all is the pre-facts engine and stays valid.
        payload = _payload_for_source(tenant_id=tenant_id, epoch=uuid4(), opaque_source_id="legacy.jsonl")
        payload["session_id"] = str(uuid4())
        assert "facts" not in payload
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text


@pytest.mark.asyncio
async def test_source_replacement_retires_the_predecessor_epochs_facts(monkeypatch):
    """A rewritten transcript must not keep the old epoch's turns eligible for last_turn or the recap."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-epoch-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        first_epoch = uuid4()
        t0 = datetime(2026, 9, 3, 14, 20, 39, tzinfo=UTC)
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=first_epoch)
        payload["session_id"] = str(session_id)
        payload["facts"] = [
            _fact(t0 + timedelta(hours=2), position=3, duration_ms=999_999),
            {"kind": "session.recap", "at": (t0 + timedelta(hours=2)).isoformat(), "source_position": 4, "payload": {"text": "old recap"}},
        ]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        replacement = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4(), data=b"hello again\n")
        replacement["session_id"] = str(session_id)
        replacement["predecessor_source_epoch"] = str(first_epoch)
        replacement["epoch_opened_at"] = "2026-07-12T13:00:00+00:00"
        replacement["facts"] = [_fact(t0, position=3, duration_ms=58_459)]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=replacement, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert [(fact["kind"], fact["source_epoch"]) for fact in listed["facts"]] == [("turn.duration", replacement["source_epoch"])]
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        facts = provider_facts_from_rows(read["provider_facts"])
        assert last_turn(facts, {})["duration_ms"] == 58_459
        assert recap(facts) is None


@pytest.mark.asyncio
async def test_session_read_serves_the_newest_session_facts_and_every_turn_duration(monkeypatch):
    """A long session's turn facts must never evict the recap, title or usage the chrome shows."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-split-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        epoch = uuid4()
        t0 = datetime(2026, 9, 3, 10, 0, 0, tzinfo=UTC)
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch)
        payload["session_id"] = str(session_id)
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        facts = [
            {"kind": "session.recap", "at": t0.isoformat(), "source_position": 1, "payload": {"text": "first recap"}},
            {
                "kind": "session.recap",
                "at": (t0 + timedelta(minutes=1)).isoformat(),
                "source_position": 2,
                "payload": {"text": "newest recap"},
            },
            {"kind": "session.title", "at": t0.isoformat(), "source_position": 3, "payload": {"title": "The provider's name"}},
            {
                "kind": "session.goal",
                "at": t0.isoformat(),
                "source_position": 4,
                "payload": {"objective": "Ship v2", "status": "active", "tokens_used": 1},
            },
            {
                "kind": "session.goal",
                "at": (t0 + timedelta(minutes=1)).isoformat(),
                "source_position": 5,
                "payload": {"objective": "Ship v2", "status": "active", "tokens_used": 97_761},
            },
        ]
        for turn in range(400):
            at = t0 + timedelta(minutes=2 + turn)
            facts.append({"kind": "step.usage", "at": at.isoformat(), "source_position": 10 + 2 * turn, "payload": {"output_tokens": turn}})
            facts.append(
                {"kind": "turn.duration", "at": at.isoformat(), "source_position": 11 + 2 * turn, "payload": {"duration_ms": 1_000 + turn}}
            )
        await stack.catalog.call(
            "session.provider_facts.insert.v2",
            {"session_id": str(session_id), "source_epoch": str(epoch), "provider_facts": facts},
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        served = provider_facts_from_rows(read["provider_facts"])
        by_kind: dict[str, list] = {}
        for fact in served:
            by_kind.setdefault(fact["kind"], []).append(fact)
        assert len(by_kind["turn.duration"]) == 400, "every turn keeps its footer"
        assert [fact["payload"]["text"] for fact in by_kind["session.recap"]] == ["newest recap"]
        assert [fact["payload"]["title"] for fact in by_kind["session.title"]] == ["The provider's name"]
        assert [fact["payload"]["tokens_used"] for fact in by_kind["session.goal"]] == [97_761]
        assert [fact["payload"]["output_tokens"] for fact in by_kind["step.usage"]] == [399]
        # The flat list RPC keeps its newest-N view for other callers.
        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert len(listed["facts"]) == 200


def test_turn_end_never_crosses_a_user_boundary_or_leaves_its_page():
    t0 = datetime(2026, 9, 3, 14, 0, 0, tzinfo=UTC)
    events = [
        _event("u-1", "user", t0),
        _event("a-1", "assistant", t0 + timedelta(minutes=1)),
        _event("u-2", "user", t0 + timedelta(minutes=2)),
    ]
    # Turn two was stopped before any output: its fact decorates nothing,
    # never the previous turn's reply.
    aborted = {"kind": "turn.duration", "at": t0 + timedelta(minutes=5), "payload": {"duration_ms": 180_000, "outcome": "aborted"}}
    assert turn_ends_by_event([aborted], events, page_is_tail=True) == {}
    # Turn one's fact still lands on its reply.
    finished = {"kind": "turn.duration", "at": t0 + timedelta(minutes=1, seconds=1), "payload": {"duration_ms": 61_000}}
    assert set(turn_ends_by_event([finished], events)) == {"a-1"}
    # On an older page, a fact later than every event belongs to a turn that
    # is not on this page; only the newest page may claim it.
    old_page = [_event("u-1", "user", t0), _event("a-1", "assistant", t0 + timedelta(minutes=1))]
    newest = {"kind": "turn.duration", "at": t0 + timedelta(days=30), "payload": {"duration_ms": 5}}
    assert turn_ends_by_event([newest], old_page, page_is_tail=False) == {}
    assert set(turn_ends_by_event([newest], old_page, page_is_tail=True)) == {"a-1"}


def _task_start(task: str, tool: str, position: int) -> tuple[int, str, dict[str, object]]:
    return (position, "delegation.background", {"task_id": task, "tool_name": tool, "status": "running"})


def _task_notice(task: str, status: str, position: int) -> tuple[int, str, dict[str, object]]:
    return (position, "delegation.task_notification", {"task_id": task, "status": status})


def test_each_turn_end_counts_the_work_still_running_before_it_in_source_order():
    """The 2026-12-10 incident shape: agy answered with commands still running
    in the background. Its loop had stopped, so the turn ended, but the
    record must say what kept running, never "Turn finished"."""
    task_facts = [
        _task_start("task-1", "run_command", 10),
        _task_start("timer-1", "schedule", 11),
        _task_notice("task-1", "completed", 30),
        _task_notice("timer-1", "fired", 35),
        _task_start("task-2", "run_command", 40),
        _task_start("task-3", "run_command", 45),
        _task_notice("*", "stopped", 90),  # agy dropped every task
    ]
    ends = [5, 20, 70, 110]
    expected = {
        5: {},
        20: {"task-1": "shell", "timer-1": "timer"},
        70: {"task-2": "shell", "task-3": "shell"},
        110: {},
    }
    assert pending_at_turn_ends(task_facts, ends) == expected
    # Order in, same answer out: the walk sorts by source position.
    assert pending_at_turn_ends(list(reversed(task_facts)), list(reversed(ends))) == expected
    assert count_by_kind(expected[20]) == {"shell": 1, "timer": 1}
    # Folding on from the seal at 20 reads only what came after it and gives the same answer.
    later = [fact for fact in task_facts if fact[0] >= 20]
    assert pending_at_turn_ends(later, [70, 110], open_before=expected[20]) == {70: expected[70], 110: {}}
    # Claude's background Bash commands and async agents are tasks too.
    claude = [_task_start("b7yd22m0l", "Bash", 10), _task_start("a3d88a73", "Agent", 11), _task_notice("b7yd22m0l", "stopped", 30)]
    assert pending_at_turn_ends(claude, [20, 40]) == {20: {"b7yd22m0l": "shell", "a3d88a73": "subagent"}, 40: {"a3d88a73": "subagent"}}


@pytest.mark.parametrize("status", ["completed", "failed", "killed"])
def test_notice_before_bash_handle_does_not_reopen_command(status):
    tasks = [
        _task_notice("fast", status, 1),
        _task_start("fast", "Bash", 2),
        _task_start("slow", "Bash", 3),
        _task_notice("slow", status, 5),
    ]
    assert pending_at_turn_ends(tasks, [4, 6]) == {4: {"slow": "shell"}, 6: {}}
    now = datetime(2026, 12, 10, tzinfo=UTC)
    facts = [{"kind": kind, "source_position": pos, "payload": payload, "at": now} for pos, kind, payload in tasks]
    facts.extend(
        [
            {"kind": "turn.end", "source_position": 4, "payload": {}, "at": now},
            {"kind": "turn.pending_background", "source_position": 4, "payload": {"open": {"fast": "shell", "slow": "shell"}}, "at": now},
        ]
    )
    ends = turn_ends_by_event(facts, [_event("reply", "assistant", now)])
    pending = ends["reply"]["pending_background"]
    assert pending["summary"] == "1 command"
    assert pending["details"] == [f"{status.capitalize()} · slow"]
    assert last_turn(facts, ends)["pending_background"] == pending


def test_a_turn_end_reads_the_count_sealed_at_its_own_position():
    t0 = datetime(2026, 12, 10, 5, 0, 0, tzinfo=UTC)
    events = [
        _event("u-1", "user", t0),
        _event("a-1", "assistant", t0 + timedelta(seconds=20)),
        _event("a-2", "assistant", t0 + timedelta(seconds=70)),
    ]

    def end(seconds: int) -> dict[str, object]:
        at = t0 + timedelta(seconds=seconds)
        return {"kind": "turn.end", "at": at, "source_epoch": "e", "source_position": seconds, "payload": {"outcome": "completed"}}

    sealed = {
        "kind": "turn.pending_background",
        "at": t0 + timedelta(seconds=70),
        "source_epoch": "e",
        "source_position": 70,
        "payload": {"count": 2, "kinds": {"shell": 2}},
    }
    facts = [end(20), end(70), sealed]
    ends = turn_ends_by_event(facts, events)
    assert "pending_background" not in ends["a-1"]
    assert ends["a-2"]["pending_background"] == {"count": 2, "kinds": {"shell": 2}, "summary": "2 commands"}
    assert last_turn(facts, ends)["pending_background"]["summary"] == "2 commands"
    # A seal from another source epoch at the same offset belongs to a different end.
    assert "pending_background" not in turn_ends_by_event([end(20), end(70), {**sealed, "source_epoch": "other"}], events)["a-2"]


def test_a_providers_own_agent_count_stands_in_for_the_sealed_one():
    """Claude counts its own pending agents at `turn_duration`; its shells come
    only from the seal."""
    t0 = datetime(2026, 12, 10, 5, 0, 0, tzinfo=UTC)
    events = [_event("u-1", "user", t0), _event("a-1", "assistant", t0 + timedelta(seconds=20))]

    def seal(position: int, kinds: dict[str, int]) -> dict[str, object]:
        return {
            "kind": "turn.pending_background",
            "at": t0 + timedelta(seconds=position),
            "source_epoch": "e",
            "source_position": position,
            "payload": {"count": sum(kinds.values()), "kinds": kinds},
        }

    duration = {
        "kind": "turn.duration",
        "at": t0 + timedelta(seconds=30),
        "source_epoch": "e",
        "source_position": 30,
        "payload": {"duration_ms": 9000, "pending_background_agents": 3},
    }
    facts = [duration, seal(30, {"shell": 1, "subagent": 1})]
    ends = turn_ends_by_event(facts, events)
    assert ends["a-1"]["pending_background"] == {"count": 4, "kinds": {"shell": 1, "subagent": 3}, "summary": "3 agents and 1 command"}
    assert last_turn(facts, ends)["pending_background"]["summary"] == "3 agents and 1 command"
    # The stop hook's end, written after, has only its seal: two shells and no agent.
    stop = {
        "kind": "turn.end",
        "at": t0 + timedelta(seconds=31),
        "source_epoch": "e",
        "source_position": 31,
        "payload": {"outcome": "stop_hook_summary", "source": "stop_hook_summary"},
    }
    # It ends the same turn, so the agents Claude counted still stand beside its seal.
    ends = turn_ends_by_event([*facts, stop, seal(31, {"shell": 2})], events)
    assert ends["a-1"]["pending_background"]["summary"] == "3 agents and 2 commands"
    # A seal that says the shell stopped is the newer record.
    assert turn_ends_by_event([*facts, stop, seal(31, {})], events)["a-1"]["pending_background"]["summary"] == "3 agents"


@pytest.mark.asyncio
async def test_catalogd_seals_what_a_turn_end_left_running_when_it_writes_it(monkeypatch):
    """Starts shipped in one batch and the turn end in a later one: the seal
    reads the stored starts. Every end is sealed with the tasks open there, and
    a later batch folds on from the newest seal. A seal marks where work was
    running and where it all stopped; ends with nothing running before or
    after get none."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-seal-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        epoch = uuid4()
        t0 = datetime(2026, 12, 10, 5, 0, 0, tzinfo=UTC)
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch)
        payload["session_id"] = str(session_id)
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        def fact(kind: str, position: int, body: dict[str, object]) -> dict[str, object]:
            return {"kind": kind, "at": (t0 + timedelta(seconds=position)).isoformat(), "source_position": position, "payload": body}

        async def insert(facts: list[dict[str, object]]) -> None:
            await stack.catalog.call(
                "session.provider_facts.insert.v2",
                {"session_id": str(session_id), "source_epoch": str(epoch), "provider_facts": facts},
            )

        start = {"tool_name": "run_command", "status": "running", "source": "antigravity_task_started"}
        await insert(
            [
                fact("delegation.background", 100, {**start, "task_id": "task-1"}),
                fact("delegation.background", 200, {**start, "task_id": "task-2"}),
            ]
        )
        await insert(
            [
                fact("turn.end", 300, {"outcome": "completed", "source": "antigravity_planner"}),
                fact("delegation.task_notification", 400, {"task_id": "task-1", "status": "completed"}),
                fact("turn.end", 500, {"outcome": "completed", "source": "antigravity_planner"}),
                fact("turn.duration", 600, {"duration_ms": 9, "pending_background_agents": 3}),
            ]
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        sealed = {
            fact["source_position"]: fact["payload"]
            for fact in provider_facts_from_rows(read["provider_facts"])
            if fact["kind"] == "turn.pending_background"
        }
        assert sealed == {
            300: {"count": 2, "kinds": {"shell": 2}, "open": {"task-1": "shell", "task-2": "shell"}},
            500: {"count": 1, "kinds": {"shell": 1}, "open": {"task-2": "shell"}},
            600: {"count": 1, "kinds": {"shell": 1}, "open": {"task-2": "shell"}},
        }
        # task-2 started before the seal at 600 and ends after it; a Claude shell starts after.
        await insert(
            [
                fact("delegation.task_notification", 700, {"task_id": "task-2", "status": "completed"}),
                fact("delegation.background", 750, {"task_id": "b7yd22m0l", "tool_name": "Bash"}),
                fact("turn.end", 800, {"outcome": "stop_hook_summary", "source": "stop_hook_summary"}),
            ]
        )
        await insert([fact("turn.end", 900, {"outcome": "completed"})])
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        sealed = {
            fact["source_position"]: fact["payload"]["open"]
            for fact in provider_facts_from_rows(read["provider_facts"])
            if fact["kind"] == "turn.pending_background"
        }
        assert sealed[800] == {"b7yd22m0l": "shell"}
        assert sealed[900] == {"b7yd22m0l": "shell"}
        await insert(
            [
                fact("delegation.task_notification", 950, {"task_id": "b7yd22m0l", "status": "completed"}),
                fact("turn.end", 1000, {"outcome": "completed"}),
                fact("turn.end", 1100, {"outcome": "completed"}),
            ]
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        sealed = {
            fact["source_position"]: fact["payload"]["count"]
            for fact in provider_facts_from_rows(read["provider_facts"])
            if fact["kind"] == "turn.pending_background"
        }
        assert sealed[1000] == 0
        assert 1100 not in sealed


@pytest.mark.asyncio
async def test_ai_title_promotes_a_provider_fallback_once_and_then_is_never_rewritten(monkeypatch):
    """The Longhouse AI title is the single title authority; a provider name is only a fallback."""
    from zerg.services import storage_session_titles

    scheduled: list[dict] = []
    monkeypatch.setattr(storage_session_titles, "schedule_storage_session_title", lambda candidate: scheduled.append(candidate) or True)

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-title-race-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        assert len(scheduled) == 1, "the prompt-only batch schedules the AI title"

        # The provider names the session first (a pre-facts engine catching
        # up). It fills the empty anchor as an immediate fallback, but it does
        # not block or preempt the AI title generation already scheduled above.
        payload["facts"] = [
            {"kind": "session.title", "at": "1970-01-01T00:00:00+00:00", "source_position": 0, "payload": {"title": "Claude's own name"}}
        ]
        replay = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert replay.status_code == 200, replay.text
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("Claude's own name", "provider")

        # The AI title lands and promotes the provider fallback -- the single
        # title authority wins the anchor once it is ready.
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "LLM guess", "completed_at": datetime.now(UTC).isoformat(), "source": "ai"},
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("LLM guess", "ai")

        # An AI anchor is frozen against a later provider rename and a later AI guess.
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "Renamed later", "completed_at": datetime.now(UTC).isoformat(), "source": "provider"},
        )
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "Late LLM guess", "completed_at": datetime.now(UTC).isoformat(), "source": "ai"},
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("LLM guess", "ai")


def _event(event_id: str, role: str, at: datetime) -> dict[str, object]:
    return {
        "event_id": event_id,
        "cursor": event_id,
        "role": role,
        "content_text": event_id,
        "timestamp": at.isoformat(),
        "tool_name": None,
        "tool_call_id": None,
        "tool_input_json": None,
        "tool_output_text": None,
        "branch_kind": None,
    }


def test_turn_end_anchors_to_the_last_non_user_event_before_the_fact():
    t0 = datetime(2026, 9, 3, 14, 18, 30, tzinfo=UTC)
    events = [
        _event("u-1", "user", t0),
        _event("a-1", "assistant", t0 + timedelta(minutes=2)),
        _event("t-1", "tool", t0 + timedelta(minutes=2, seconds=5)),
        _event("u-2", "user", t0 + timedelta(minutes=3)),
        _event("a-2", "assistant", t0 + timedelta(minutes=4)),
    ]
    facts = [
        {"kind": "turn.duration", "at": t0 + timedelta(minutes=2, seconds=9), "payload": {"duration_ms": 129_299, "message_count": 898}},
        {"kind": "turn.duration", "at": t0 + timedelta(minutes=4, seconds=1), "payload": {"duration_ms": 58_459}},
        # A fact before any non-user event has no anchor and decorates nothing.
        {"kind": "turn.duration", "at": t0 - timedelta(minutes=1), "payload": {"duration_ms": 49}},
    ]
    ends = turn_ends_by_event(facts, events)
    assert ends == {
        "t-1": {"duration_ms": 129_299, "ended_at": facts[0]["at"].isoformat(), "message_count": 898, "outcome": "completed"},
        "a-2": {"duration_ms": 58_459, "ended_at": facts[1]["at"].isoformat(), "message_count": None, "outcome": "completed"},
    }
    assert last_turn(facts, ends) == {
        "duration_ms": 58_459,
        "ended_at": facts[1]["at"].isoformat(),
        "event_id": "a-2",
        "outcome": "completed",
    }
    # Off-page anchors still surface as the session's last turn, without an event.
    assert last_turn(facts, {}) == {
        "duration_ms": 58_459,
        "ended_at": facts[1]["at"].isoformat(),
        "event_id": None,
        "outcome": "completed",
    }


def test_workspace_envelope_stamps_turn_end_and_last_turn():
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 9, 3, 14, 18, 30, tzinfo=UTC)
    events = [_event("u-1", "user", t0), _event("a-1", "assistant", t0 + timedelta(minutes=2))]
    facts = [{"kind": "turn.duration", "at": t0 + timedelta(minutes=2, seconds=9), "payload": {"duration_ms": 129_299}}]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="7",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": t0.isoformat()}},
        page={"events": events, "total": 2, "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
    )
    items = envelope["projection"]["items"]
    assert items[0]["event"]["turn_end"] is None
    assert items[1]["event"]["turn_end"] == {
        "duration_ms": 129_299,
        "ended_at": facts[0]["at"].isoformat(),
        "message_count": None,
        "outcome": "completed",
    }
    assert envelope["session"]["last_turn"] == {
        "duration_ms": 129_299,
        "ended_at": facts[0]["at"].isoformat(),
        "event_id": "a-1",
        "outcome": "completed",
    }


def test_a_stopped_codex_turn_is_served_as_aborted_not_as_work_done():
    t0 = datetime(2026, 9, 3, 14, 26, 0, tzinfo=UTC)
    events = [_event("u-1", "user", t0), _event("a-1", "assistant", t0 + timedelta(minutes=1))]
    facts = [
        {
            "kind": "turn.duration",
            "at": t0 + timedelta(hours=3),
            "payload": {"duration_ms": 10_839_735, "outcome": "aborted", "reason": "interrupted", "turn_id": "t-2"},
        }
    ]
    decorations = turn_ends_by_event(facts, events)
    assert decorations["a-1"]["outcome"] == "aborted"
    assert last_turn(facts, decorations) == {
        "duration_ms": 10_839_735,
        "ended_at": facts[0]["at"].isoformat(),
        "event_id": "a-1",
        "outcome": "aborted",
    }


@pytest.mark.asyncio
async def test_provider_title_is_only_a_fallback_and_never_blocks_the_ai_title(monkeypatch):
    """Claude names its own session as an immediate fallback; Longhouse still buys a real AI title."""
    from zerg.services import storage_session_titles

    scheduled: list[dict] = []
    monkeypatch.setattr(storage_session_titles, "schedule_storage_session_title", lambda candidate: scheduled.append(candidate) or True)

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-title-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        payload["facts"] = [
            {
                "kind": "session.title",
                "at": "1970-01-01T00:00:00+00:00",
                "source_position": 0,
                "payload": {"title": "G55 app tablet UI beautification"},
            }
        ]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert read["found"] is True
        assert read["session"]["anchor_title"] == "G55 app tablet UI beautification"
        assert read["session"]["anchor_title_source"] == "provider"
        assert len(scheduled) == 1, "the AI title is still scheduled even though the provider already named the session"

        # A later provider title never rewrites the frozen fallback anchor
        # (the first provider name wins the fallback slot).
        payload["facts"] = [
            {
                "kind": "session.title",
                "at": "1970-01-01T00:00:00+00:00",
                "source_position": 1,
                "payload": {"title": "Something else entirely"},
            }
        ]
        again = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert again.status_code == 200, again.text
        read_again = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert read_again["session"]["anchor_title"] == "G55 app tablet UI beautification"
        assert read_again["session"]["anchor_title_source"] == "provider"

        # The AI title, once generated, promotes over the provider fallback.
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "Real AI title", "completed_at": datetime.now(UTC).isoformat(), "source": "ai"},
        )
        read_promoted = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read_promoted["session"]["anchor_title"], read_promoted["session"]["anchor_title_source"]) == ("Real AI title", "ai")


def test_title_provenance_names_the_provider_when_it_wrote_the_anchor():
    assert resolve_title_provenance(
        anchor_title="G55 app tablet UI beautification",
        first_user_message="make it beautiful",
        user_messages=1,
        title_retry_at=None,
        anchor_title_source="provider",
    ) == ("ready", "provider")
    assert resolve_title_provenance(
        anchor_title="Console session bugs and UX",
        first_user_message="fix it",
        user_messages=1,
        title_retry_at=None,
    ) == ("ready", "ai")


def test_recap_is_the_newest_provider_recap_and_never_synthesised():
    t0 = datetime(2026, 9, 2, 23, 10, 5, tzinfo=UTC)
    facts = [
        {"kind": "session.recap", "at": t0, "payload": {"text": "Rebuilt the DRIVE page. Next: check it in the truck."}},
        {
            "kind": "session.recap",
            "at": t0 + timedelta(minutes=14),
            "payload": {"text": "Fixed 15 defects. Next: deploy the gateway build."},
        },
        {"kind": "turn.duration", "at": t0 + timedelta(minutes=20), "payload": {"duration_ms": 10}},
    ]
    assert recap(facts) == {"text": "Fixed 15 defects. Next: deploy the gateway build.", "at": (t0 + timedelta(minutes=14)).isoformat()}
    assert recap([facts[2]]) is None


def test_workspace_envelope_serves_the_recap():
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 9, 2, 23, 10, 5, tzinfo=UTC)
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="7",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": t0.isoformat()}},
        page={"events": [], "total": 0, "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=[{"kind": "session.recap", "at": t0, "payload": {"text": "Next: check it in the truck."}}],
    )
    assert envelope["session"]["recap"] == {"text": "Next: check it in the truck.", "at": t0.isoformat()}
    assert envelope["session"]["last_turn"] is None


def test_goal_is_the_newest_goal_fact_and_leaving_goal_mode_clears_it():
    t0 = datetime(2026, 12, 4, 0, 49, 18, tzinfo=UTC)
    active = {
        "kind": "session.goal",
        "at": t0,
        "payload": {
            "provider": "omp",
            "mode": "goal",
            "objective": "Ship v2",
            "status": "active",
            "tokens_used": 0,
            "time_used_seconds": 0,
        },
    }
    progress = {
        "kind": "session.goal",
        "at": t0 + timedelta(minutes=16),
        "payload": {
            "provider": "omp",
            "mode": "goal",
            "objective": "Ship v2",
            "status": "active",
            "tokens_used": 97_761,
            "token_budget": 500_000,
            "time_used_seconds": 948,
        },
    }
    cleared = {"kind": "session.goal", "at": t0 + timedelta(hours=1), "payload": {"provider": "omp", "mode": "none", "status": "cleared"}}
    assert goal([progress, active]) == {
        "objective": "Ship v2",
        "status": "active",
        "at": (t0 + timedelta(minutes=16)).isoformat(),
        "tokens_used": 97_761,
        "token_budget": 500_000,
        "time_used_seconds": 948,
    }
    assert goal([active, progress, cleared]) is None
    assert goal([{"kind": "session.recap", "at": t0, "payload": {"text": "x"}}]) is None


def test_goal_ends_when_the_provider_records_it_complete_or_cancelled():
    t0 = datetime(2026, 12, 14, 15, 52, tzinfo=UTC)
    started = {
        "kind": "session.goal",
        "at": t0,
        "payload": {"provider": "antigravity", "objective": "Convert to Rust", "status": "active"},
    }
    assert goal([started]) == {"objective": "Convert to Rust", "status": "active", "at": t0.isoformat()}
    for status in ("complete", "cancelled"):
        ended = {"kind": "session.goal", "at": t0 + timedelta(hours=2), "payload": {"provider": "antigravity", "status": status}}
        assert goal([started, ended]) is None
    # Codex rewrites the whole goal, objective included, when it completes.
    codex_done = {"kind": "session.goal", "at": t0, "payload": {"provider": "codex", "objective": "Ship", "status": "complete"}}
    assert goal([codex_done]) is None


def _tool_event(event_id: str, role: str, at: datetime, *, call_id: str, position: int, start: bool = False) -> dict[str, object]:
    return {
        **_event(event_id, role, at),
        "content_text": None if role == "assistant" else "output",
        "tool_name": "bash",
        "tool_call_id": call_id,
        "item": {"kind": "tool_start"} if start else None,
        "raw_locator": {"source_position": position, "event_subordinal": 0},
    }


def test_workspace_envelope_serves_the_goal_and_finishes_earlier_tool_start_batches():
    """While a Cursor-backed OMP turn runs, only its newest batch of announced tools reads running."""
    session_id = uuid4()
    session = SimpleNamespace(
        provider="omp",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=False),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 4, 0, 49, 18, tzinfo=UTC)
    events = [
        {**_event("u1", "user", t0), "raw_locator": {"source_position": 0, "event_subordinal": 0}},
        _tool_event("s-a0", "assistant", t0 + timedelta(seconds=10), call_id="0_tool_aaa", position=1, start=True),
        _tool_event("s-a1", "assistant", t0 + timedelta(seconds=11), call_id="1_tool_aaa", position=2, start=True),
        _tool_event("s-b0", "assistant", t0 + timedelta(seconds=30), call_id="0_tool_bbb", position=3, start=True),
        _tool_event("s-b1", "assistant", t0 + timedelta(seconds=31), call_id="1_tool_bbb", position=4, start=True),
    ]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="7",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": t0.isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=[
            {
                "kind": "session.goal",
                "at": t0,
                "payload": {"provider": "omp", "mode": "goal", "objective": "Ship v2", "status": "active"},
            }
        ],
    )
    assert envelope["session"]["goal"] == {"objective": "Ship v2", "status": "active", "at": t0.isoformat()}
    states = {
        item["event"]["id"]: item["event"]["tool_call_state"]
        for item in envelope["projection"]["items"]
        if (item.get("event") or {}).get("tool_name")
    }
    assert states == {"s-a0": "completed", "s-a1": "completed", "s-b0": "running", "s-b1": "running"}


def test_usage_latest_is_the_newest_step_usage_with_context_size():
    t0 = datetime(2026, 9, 3, 14, 18, 40, tzinfo=UTC)
    facts = [
        {
            "kind": "step.usage",
            "at": t0,
            "payload": {
                "model": "claude-opus-5",
                "effort": "high",
                "input_tokens": 2,
                "cache_read_input_tokens": 401_000,
                "cache_creation_input_tokens": 300,
                "output_tokens": 177,
                "thinking_tokens": 12,
            },
        },
        {
            "kind": "step.usage",
            "at": t0 - timedelta(minutes=5),
            "payload": {"model": "claude-opus-5", "input_tokens": 2, "cache_read_input_tokens": 300_000, "output_tokens": 40},
        },
        {"kind": "step.usage", "at": t0 + timedelta(minutes=1), "payload": {"model": "claude-opus-5", "output_tokens": "many"}},
    ]
    assert usage_latest(facts) == {
        "model": "claude-opus-5",
        "model_label": "claude-opus-5",
        "effort": "high",
        "context_tokens": 401_302,
        "context_window": None,
        "context_window_source": None,
        "output_tokens": 177,
        "thinking_tokens": 12,
        "at": t0.isoformat(),
        "label": "claude-opus-5 · high · 401k ctx",
    }
    assert usage_latest([]) is None


def test_usage_latest_skips_claudes_synthetic_error_messages():
    """A failed launch (bad model id) leaves only a "<synthetic>" usage row; it names no model."""
    t0 = datetime(2026, 12, 7, 22, 20, tzinfo=UTC)
    real = {"kind": "step.usage", "at": t0, "payload": {"model": "claude-opus-5-5", "input_tokens": 10, "output_tokens": 5}}
    synthetic = {
        "kind": "step.usage",
        "at": t0 + timedelta(minutes=1),
        "payload": {"model": "<synthetic>", "input_tokens": 0, "output_tokens": 0},
    }
    assert usage_latest([synthetic]) is None
    latest = usage_latest([real, synthetic])
    assert latest is not None and latest["model"] == "claude-opus-5-5"


def test_usage_latest_trusts_the_providers_own_context_accounting():
    """Codex names its context size and window; its input classes overlap, so a sum would be wrong."""
    t0 = datetime(2026, 9, 3, 11, 25, 31, tzinfo=UTC)
    facts = [
        {
            "kind": "step.usage",
            "at": t0,
            "payload": {
                "model": "gpt-5.6-luna",
                "effort": "xhigh",
                "input_tokens": 25_000,
                "cache_read_input_tokens": 24_700,
                "cache_creation_input_tokens": 300,
                "output_tokens": 210,
                "thinking_tokens": 90,
                "context_tokens": 25_210,
                "context_window": 258_400,
            },
        }
    ]
    assert usage_latest(facts) == {
        "model": "gpt-5.6-luna",
        "model_label": "gpt-5.6-luna",
        "effort": "xhigh",
        "context_tokens": 25_210,
        "context_window": 258_400,
        "context_window_source": "native",
        "output_tokens": 210,
        "thinking_tokens": 90,
        "at": t0.isoformat(),
        "label": "gpt-5.6-luna · xhigh · 25k/258k ctx",
    }


@pytest.mark.parametrize(
    ("model", "effort", "context_tokens", "context_window", "label"),
    [
        # Raw model ids are preserved verbatim so no routing/profile info is hidden.
        ("deepseek/deepseek-v4.1-flash", None, 226_400, None, "deepseek/deepseek-v4.1-flash · 226k ctx"),
        ("openrouter/z-ai/glm-5.3-flash", "low", 900, None, "openrouter/z-ai/glm-5.3-flash · low · 900 ctx"),
        ("claude-fable-5-1", "xhigh", 1_260_000, 1_000_000, "claude-fable-5-1 · xhigh · 1.3M/1.0M ctx"),
        # Rounding up to a thousand k reads as millions, never "1000k".
        ("  ", "  ", 999_500, None, "1.0M ctx"),
        (None, None, 1_500, None, "2k ctx"),
    ],
)
def test_usage_label_is_the_one_line_clients_render(model, effort, context_tokens, context_window, label):
    assert usage_label(model, effort, context_tokens, context_window) == label


@pytest.mark.asyncio
async def test_usage_error_and_compaction_facts_are_accepted_and_listed(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-usage-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        at = datetime(2026, 9, 3, 14, 18, 40, tzinfo=UTC).isoformat()
        payload["facts"] = [
            {
                "kind": "step.usage",
                "at": at,
                "source_position": 1,
                "payload": {"model": "claude-opus-5", "effort": "high", "cache_read_input_tokens": 401_000, "output_tokens": 177},
            },
            {
                "kind": "step.api_error",
                "at": at,
                "source_position": 2,
                "payload": {"error": "API Error: 529 Overloaded", "retry_attempt": 1, "max_retries": 10, "retry_in_ms": 1000},
            },
            {
                "kind": "context.compaction",
                "at": at,
                "source_position": 3,
                "payload": {"trigger": "manual", "pre_tokens": 269_584, "post_tokens": 15_694, "duration_ms": 144_947},
            },
        ]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert sorted(fact["kind"] for fact in listed["facts"]) == ["context.compaction", "step.api_error", "step.usage"]

        payload["facts"] = [{"kind": "step.usage", "at": at, "source_position": 4, "payload": {"model": "x"}}]
        rejected = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert rejected.status_code == 422, rejected.text


@pytest.mark.asyncio
async def test_session_read_carries_provenance_so_the_workspace_needs_no_extra_reads(monkeypatch):
    """A busy catalog rejected the separate list calls; the session read carries both now."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-provenance-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        payload["facts"] = [_fact(datetime(2026, 9, 3, 14, 20, 39, tzinfo=UTC))]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text

        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert read["found"] is True
        assert [fact["kind"] for fact in read["provider_facts"]] == ["turn.duration"]
        assert read["input_receipts"] == []

        calls: list[str] = []
        original = stack.catalog.call

        async def recording(method, params=None, **kwargs):
            calls.append(method)
            return await original(method, params, **kwargs)

        monkeypatch.setattr(stack.catalog, "call", recording)
        from zerg.services import storage_v2_workspace

        live_session = SimpleNamespace(
            provider="codex",
            origin_kind=None,
            runtime_display=SimpleNamespace(lifecycle="open"),
            capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
            model_dump=lambda mode: {"id": str(session_id)},
        )
        monkeypatch.setattr(storage_v2_workspace, "get_catalogd_client", lambda: stack.catalog)
        monkeypatch.setattr(storage_v2_workspace, "read_live_catalog_session", lambda sid, owner_id: (live_session, None, "1"))

        workspace = await storage_v2_workspace.build_storage_v2_workspace(session_id=session_id, owner_id=1, branch_mode="head", limit=50)
        assert workspace is not None
        assert workspace["session"]["last_turn"]["duration_ms"] == 129_299
        assert "session.provider_facts.list.v2" not in calls
        assert "session.input.receipts.list.v2" not in calls


@pytest.mark.asyncio
async def test_capture_witness_is_accepted_but_never_listed_as_a_provider_fact(monkeypatch):
    """One capture witness rides every envelope; it must not crowd the bounded fact list."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-capture-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        at = datetime(2026, 11, 14, 12, 0, tzinfo=UTC)
        payload["facts"] = [
            {
                "kind": "capture.witness",
                "at": at.isoformat(),
                "source_position": 0,
                "payload": {"identity": {"format": "jsonl", "location_session_id": str(session_id)}, "fallback_time": at.isoformat()},
            },
            _fact(at),
        ]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert [fact["kind"] for fact in listed["facts"]] == ["turn.duration"]
        # Stored for the host normalizer, though never listed.
        import sqlite3

        from zerg.catalogd.models import SessionProviderFact

        with sqlite3.connect(stack.object_root.parent / "catalog.db") as db:
            stored = db.execute(
                f"SELECT kind FROM {SessionProviderFact.__tablename__} WHERE session_id = ? ORDER BY kind",
                (str(session_id),),
            ).fetchall()
        assert [row[0] for row in stored] == ["capture.witness", "turn.duration"]


@pytest.mark.asyncio
async def test_an_oversized_capture_witness_never_blocks_an_exact_replay(monkeypatch):
    """The commit drops a witness over the cap; replaying the same bytes must still answer with the receipt."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-capture-big-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        at = datetime(2026, 11, 14, 12, 0, tzinfo=UTC)
        payload["facts"] = [
            {"kind": "capture.witness", "at": at.isoformat(), "source_position": 0, "payload": {"blob": "x" * 70_000}},
            _fact(at),
        ]
        first = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert first.status_code == 200, first.text
        replay = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert replay.status_code == 200, replay.text
        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        assert [fact["kind"] for fact in listed["facts"]] == ["turn.duration"]


@pytest.mark.asyncio
async def test_user_rename_title_overrides_provider_and_ai_and_never_reverts(monkeypatch):
    """Explicit /rename (source='user') wins over provider/ai and stays pinned against later non-user updates."""
    from zerg.services import storage_session_titles
    from zerg.storage_v2.contracts import EnvelopeIdentity
    from zerg.storage_v2.contracts import envelope_id
    from zerg.storage_v2.contracts import hash_records

    monkeypatch.setattr(storage_session_titles, "schedule_storage_session_title", lambda candidate: True)

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-user-title-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        t0 = datetime(2026, 11, 14, 12, 0, tzinfo=UTC)
        epoch = uuid4()
        data = b"hello\n"
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch, data=data)
        payload["session_id"] = str(session_id)
        payload["provider"] = "claude"
        payload["expected_envelope_id"] = envelope_id(
            EnvelopeIdentity(
                tenant_id=tenant_id,
                machine_id="cinder",
                provider="claude",
                opaque_source_id="history.jsonl",
                source_epoch=epoch,
                range_kind="byte_offset",
                range_start=0,
                range_end=len(data),
                record_hashes=hash_records((data,)),
            )
        )
        payload["facts"] = [{"kind": "session.title", "at": t0.isoformat(), "source_position": 0, "payload": {"title": "Auto fallback"}}]
        res = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert res.status_code == 200, res.text
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("Auto fallback", "provider")

        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "Generated AI title",
                "completed_at": (t0 + timedelta(seconds=1)).isoformat(),
                "source": "ai",
            },
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("Generated AI title", "ai")

        # User /rename overrides both provider and ai titles.
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "My custom /rename",
                "completed_at": (t0 + timedelta(seconds=2)).isoformat(),
                "source": "user",
            },
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("My custom /rename", "user")

        # Subsequent ai or provider titles must not overwrite a user anchor.
        for bad_source, title in (("ai", "Stale AI overwrite"), ("provider", "Stale provider overwrite")):
            await stack.catalog.call(
                "storage.session.title.complete.v2",
                {
                    "session_id": str(session_id),
                    "title": title,
                    "completed_at": (t0 + timedelta(seconds=3)).isoformat(),
                    "source": bad_source,
                },
            )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("My custom /rename", "user")

        # A second user /rename does update it.
        await stack.catalog.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "Renamed again by user",
                "completed_at": (t0 + timedelta(seconds=4)).isoformat(),
                "source": "user",
            },
        )
        read = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert (read["session"]["anchor_title"], read["session"]["anchor_title_source"]) == ("Renamed again by user", "user")


@pytest.mark.asyncio
async def test_claude_fidelity_facts_are_accepted_and_projected_into_hud(monkeypatch):
    """All 12 Claude fidelity provider fact kinds validate, store, and fold cleanly into HUD projections."""
    from zerg.services.session_provider_facts import project_session_hud
    from zerg.storage_v2.contracts import EnvelopeIdentity
    from zerg.storage_v2.contracts import envelope_id
    from zerg.storage_v2.contracts import hash_records

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-fidelity-facts-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        t0 = datetime(2026, 11, 14, 15, 0, tzinfo=UTC)
        epoch = uuid4()
        data = b"".join(f"line-{i}\n".encode() for i in range(16))
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch, data=data)
        payload["session_id"] = str(session_id)
        payload["provider"] = "claude"
        payload["expected_envelope_id"] = envelope_id(
            EnvelopeIdentity(
                tenant_id=tenant_id,
                machine_id="cinder",
                provider="claude",
                opaque_source_id="history.jsonl",
                source_epoch=epoch,
                range_kind="byte_offset",
                range_start=0,
                range_end=len(data),
                record_hashes=hash_records((data,)),
            )
        )
        payload["facts"] = [
            {"kind": "delegation.waiting", "at": t0.isoformat(), "source_position": 0, "payload": {"count": 3}},
            {
                "kind": "delegation.background",
                "at": (t0 + timedelta(seconds=1)).isoformat(),
                "source_position": 1,
                "payload": {"task_id": "bash-1", "kind": "shell", "status": "running"},
            },
            {
                "kind": "delegation.scheduled",
                "at": (t0 + timedelta(seconds=2)).isoformat(),
                "source_position": 2,
                "payload": {"id": "cron-1", "action": "create", "schedule": "*/5 * * * *", "recurring": True, "prompt": "check health"},
            },
            {
                "kind": "delegation.scheduled",
                "at": (t0 + timedelta(seconds=3)).isoformat(),
                "source_position": 3,
                "payload": {"id": "cron-2", "action": "create", "schedule": "0 * * * *", "recurring": False},
            },
            {
                "kind": "delegation.scheduled",
                "at": (t0 + timedelta(seconds=4)).isoformat(),
                "source_position": 4,
                "payload": {"id": "cron-2", "action": "cancel"},
            },
            {
                "kind": "delegation.task_notification",
                "at": (t0 + timedelta(seconds=5)).isoformat(),
                "source_position": 5,
                "payload": {"task_id": "agent-1", "status": "completed", "duration_ms": 1200},
            },
            {
                "kind": "turn.end",
                "at": (t0 + timedelta(seconds=6)).isoformat(),
                "source_position": 6,
                "payload": {"outcome": "interrupted", "stop_hook_continued": True, "stop_hook_summary": "hook ran", "source": "hook"},
            },
            {
                "kind": "step.thinking",
                "at": (t0 + timedelta(seconds=7)).isoformat(),
                "source_position": 7,
                "payload": {"block_count": 1, "withheld": True},
            },
            {
                "kind": "step.api_error",
                "at": (t0 + timedelta(seconds=8)).isoformat(),
                "source_position": 8,
                "payload": {"error": "API Error: 529 Overloaded", "retry_attempt": 2, "max_retries": 5, "retry_in_ms": 1500},
            },
            {
                "kind": "message.phase",
                "at": (t0 + timedelta(seconds=9)).isoformat(),
                "source_position": 9,
                "payload": {"phase": "commentary"},
            },
            {
                "kind": "tool.intent",
                "at": (t0 + timedelta(seconds=10)).isoformat(),
                "source_position": 10,
                "payload": {"tool_use_id": "tu-1", "intent": "Check cluster health"},
            },
            {
                "kind": "context.compaction",
                "at": (t0 + timedelta(seconds=11)).isoformat(),
                "source_position": 11,
                "payload": {"trigger": "auto", "tokens_saved": 42_000},
            },
            {
                "kind": "session.worktree",
                "at": (t0 + timedelta(seconds=12)).isoformat(),
                "source_position": 12,
                "payload": {"name": "wt-feat", "branch": "feat/x", "path": "/repo/.wt/wt-feat"},
            },
            {
                "kind": "session.permission_mode",
                "at": (t0 + timedelta(seconds=13)).isoformat(),
                "source_position": 13,
                "payload": {"mode": "bypassPermissions"},
            },
            {
                "kind": "session.cost",
                "at": (t0 + timedelta(seconds=14)).isoformat(),
                "source_position": 14,
                "payload": {"cost_usd": 53.89, "cumulative_duration_ms": 28_860_000},
            },
            {
                "kind": "step.usage",
                "at": (t0 + timedelta(seconds=15)).isoformat(),
                "source_position": 15,
                "payload": {
                    "model": "claude-opus-5-5",
                    "effort": "medium",
                    "input_tokens": 10,
                    "cache_read_input_tokens": 130_000,
                    "output_tokens": 27,
                },
            },
        ]

        res = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert res.status_code == 200, res.text

        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        kinds = {fact["kind"] for fact in listed["facts"]}
        assert {
            "delegation.waiting",
            "delegation.background",
            "delegation.scheduled",
            "delegation.task_notification",
            "turn.end",
            "step.thinking",
            "step.api_error",
            "message.phase",
            "tool.intent",
            "context.compaction",
            "session.worktree",
            "session.permission_mode",
            "session.cost",
            "step.usage",
        }.issubset(kinds)

        hud = project_session_hud(listed["facts"], base_hud={"provider": "claude"})
        assert hud["usage_latest"]["context_window"] == 1_000_000
        assert hud["usage_latest"]["context_window_source"] == "derived"
        assert hud["usage_latest"]["used_percent"] == 13.0
        assert hud["usage_latest"]["cost_usd"] == pytest.approx(53.89)
        assert hud["usage_latest"]["cumulative_duration_ms"] == 28_860_000
        assert hud["permission_mode"] == "bypassPermissions"
        assert hud["worktree"]["branch"] == "feat/x"
        assert hud["session_crons"] == [{"id": "cron-1", "schedule": "*/5 * * * *", "recurring": True, "prompt": "check health"}]

        # Re-projecting (as storage_v2_workspace does over live_catalog_timeline's
        # session JSON) must preserve derived vs native context_window_source.
        reprojected = project_session_hud(listed["facts"], base_hud={"provider": "claude", **hud})
        assert reprojected["usage_latest"]["context_window"] == 1_000_000
        assert reprojected["usage_latest"]["context_window_source"] == "derived"

        native_base = {
            "provider": "claude",
            "usage_latest": {**hud["usage_latest"], "context_window_source": "native"},
        }
        reprojected_native = project_session_hud(listed["facts"], base_hud=native_base)
        assert reprojected_native["usage_latest"]["context_window"] == 1_000_000
        assert reprojected_native["usage_latest"]["context_window_source"] == "native"


def test_workspace_envelope_projects_claude_fidelity_fields_and_dedups_task_notifications():
    """Workspace projection populates tool_intent, phase, withheld thinking, turn_end, api_error, and task_notification dedup."""
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 11, 14, 16, 0, tzinfo=UTC)
    t1 = t0 + timedelta(seconds=1)
    t1_tool = t0 + timedelta(seconds=2)
    t1_think = t0 + timedelta(seconds=3)
    t2 = t0 + timedelta(seconds=4)
    t3 = t0 + timedelta(seconds=5)
    t4 = t0 + timedelta(seconds=6)
    t5 = t0 + timedelta(seconds=8)

    events = [
        {
            **_event("u-prompt", "user", t0),
            "content_text": "check background work",
            "raw_locator": {"source_position": 0, "event_subordinal": 0},
        },
        {
            **_event("a-commentary", "assistant", t1),
            "content_text": "Running a quick check",
            "raw_locator": {"source_position": 1, "event_subordinal": 0},
        },
        {
            **_event("a-tool", "assistant", t1_tool),
            "content_text": None,
            # Claude's tool.intent fact counts only where description is the
            # purpose (shell and subagent calls), not on an arbitrary tool.
            "tool_name": "Bash",
            "tool_call_id": "tc-1",
            "tool_input_json": {"raw": 1},
            "raw_locator": {"source_position": 2, "event_subordinal": 0},
        },
        {
            **_event("a-withheld", "assistant", t1_think),
            "content_text": "Thinking:\n[Reasoning withheld]",
            "interaction_kind": "provider_reasoning",
            "raw_locator": {"source_position": 3, "event_subordinal": 0},
        },
        # Rich user-record task notification and a duplicate queue-operation copy for the same (task_id, status).
        {
            **_event("n-user", "user", t2),
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "Worker" completed',
            "raw_locator": {"source_position": 4, "event_subordinal": 0},
        },
        {
            **_event("n-queue-dup", "system", t2),
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "Worker" completed',
            "raw_locator": {"source_position": 5, "event_subordinal": 0},
        },
        # A mid-turn queue-operation notification with no matching rich user record MUST stay visible.
        {
            **_event("n-queue-unique", "system", t3),
            "interaction_kind": "provider_notification",
            "content_text": "Waiting for 2 background agents to finish",
            "raw_locator": {"source_position": 6, "event_subordinal": 0},
        },
        {
            **_event("a-final", "assistant", t4),
            "content_text": "Done.",
            "raw_locator": {"source_position": 7, "event_subordinal": 0},
        },
    ]
    facts = [
        {"kind": "message.phase", "at": t1, "source_position": 1, "payload": {"phase": "commentary"}},
        {"kind": "tool.intent", "at": t1_tool, "source_position": 2, "payload": {"tool_call_id": "tc-1", "intent": "Run fast unit checks"}},
        {"kind": "step.thinking", "at": t1_think, "source_position": 3, "payload": {"block_count": 1, "withheld": True, "chars": 0}},
        {
            "kind": "delegation.task_notification",
            "at": t2,
            "source_position": 4,
            "payload": {
                "task_id": "bg-1",
                "status": "completed",
                "source": "user",
                "subagent_tokens": 194_200,
                "duration_ms": 3_283_000,
                "result": "All good",
            },
        },
        {
            "kind": "delegation.task_notification",
            "at": t2,
            "source_position": 5,
            "payload": {
                "task_id": "bg-1",
                "status": "completed",
                "source": "queue_operation",
            },
        },
        {
            "kind": "delegation.task_notification",
            "at": t3,
            "source_position": 6,
            "payload": {
                "task_id": "bg-2",
                "status": "running",
                "source": "queue_operation",
            },
        },
        {"kind": "delegation.waiting", "at": t3, "source_position": 6, "payload": {"count": 2}},
        {"kind": "message.phase", "at": t4, "source_position": 7, "payload": {"phase": "final_answer"}},
        {"kind": "turn.duration", "at": t4, "source_position": 7, "payload": {"duration_ms": 4200, "message_count": 5}},
        {
            "kind": "turn.end",
            "at": t4,
            "source_position": 7,
            "payload": {
                "outcome": "interrupted",
                "interrupted": True,
                "stop_hook_continued": True,
                "stop_hook_summary": "re-queued",
                "source": "hook",
            },
        },
        {
            "kind": "step.api_error",
            "at": t5,
            "source_position": 8,
            "payload": {"error": "API Error: 529 Overloaded", "retry_attempt": 1, "max_retries": 3, "retry_in_ms": 800},
        },
    ]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="11",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "11", "session": {"updated_at": t5.isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
    )
    items = envelope["projection"]["items"]
    by_id = {item.get("event", {}).get("id"): item for item in items if item.get("event")}
    assert "n-user" in by_id
    assert "n-queue-dup" not in by_id
    assert "n-queue-unique" in by_id
    assert by_id["n-user"]["event"]["task_notification"]["duration_ms"] == 3_283_000
    assert by_id["n-user"]["event"]["task_notification"]["subagent_tokens"] == 194_200
    assert by_id["n-user"]["event"]["task_notification"]["result"] == "All good"
    assert by_id["a-commentary"]["event"]["message_phase"] == "commentary"
    assert by_id["a-tool"]["event"]["tool_intent"] == "Run fast unit checks"
    assert by_id["a-tool"]["event"]["tool_intent_source"] == "authored"
    assert by_id["a-withheld"]["event"]["reasoning_withheld"] is True
    assert by_id["n-queue-unique"]["event"]["waiting_background_agents"] == 2
    assert by_id["a-final"]["event"]["message_phase"] == "final_answer"
    assert by_id["a-final"]["event"]["turn_end"]["outcome"] == "interrupted"
    assert by_id["a-final"]["event"]["turn_end"]["stop_hook_continued"] is True
    assert by_id["a-final"]["event"]["turn_end"]["stop_hook_summary"] == "re-queued"

    error_notices = [item for item in items if (item.get("event") or {}).get("api_error")]
    assert len(error_notices) == 1
    assert error_notices[0]["event"]["api_error"]["retry_attempt"] == 1
    assert "529 Overloaded" in error_notices[0]["event"]["api_error"]["error"]


def test_a_monitor_event_delivered_as_a_user_row_hides_only_its_own_queue_copy():
    """A Monitor's events share a task id and have no status; only the copy of the same event is a duplicate."""
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 4, 17, 48, tzinfo=UTC)
    events, facts = [], []
    rows = [
        ("q-tick-1", "system", "queue_operation", "tick 1"),
        ("q-tick-2", "system", "queue_operation", "tick 2"),
        ("u-tick-2", "user", "user_message", "tick 2"),
    ]
    for position, (event_id, role, source, text) in enumerate(rows):
        at = t0 + timedelta(seconds=position)
        events.append(
            {
                **_event(event_id, role, at),
                "interaction_kind": "provider_notification",
                "content_text": 'Monitor event: "lane.py alpasim pilot progress"',
                "raw_locator": {"source_position": position, "event_subordinal": 0},
            }
        )
        facts.append(
            {
                "kind": "delegation.task_notification",
                "at": at,
                "source_position": position,
                "payload": {"task_id": "bhpflwe8p", "source": source, "event": text},
            }
        )
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="3",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": (t0 + timedelta(seconds=3)).isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
    )
    ids = [item["event"]["id"] for item in envelope["projection"]["items"] if item.get("event")]
    assert ids == ["q-tick-1", "u-tick-2"]


def test_a_repeated_monitor_event_delivered_once_as_a_user_row_hides_one_queue_copy():
    """A Monitor repeats its text ("GPU H100 unavailable"); one user-row copy stands for one queued copy."""
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 4, 17, 48, tzinfo=UTC)
    events, facts = [], []
    rows = [
        ("q-1", "system", "queue_operation"),
        ("q-2", "system", "queue_operation"),
        ("q-3", "system", "queue_operation"),
        ("u-3", "user", "user_message"),
    ]
    for position, (event_id, role, source) in enumerate(rows):
        at = t0 + timedelta(seconds=position)
        events.append(
            {
                **_event(event_id, role, at),
                "interaction_kind": "provider_notification",
                "content_text": 'Monitor event: "lane"',
                "raw_locator": {"source_position": position, "event_subordinal": 0},
            }
        )
        facts.append(
            {
                "kind": "delegation.task_notification",
                "at": at,
                "source_position": position,
                "payload": {"task_id": "bhpflwe8p", "source": source, "event": "GPU H100 unavailable"},
            }
        )
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="4",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "4", "session": {"updated_at": (t0 + timedelta(seconds=4)).isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
    )
    ids = [item["event"]["id"] for item in envelope["projection"]["items"] if item.get("event")]
    assert len(ids) == 3 and "u-3" in ids


def test_a_finished_agent_shows_once_when_a_page_boundary_splits_its_two_copies():
    """Claude writes a finished agent as a queue enqueue and, 10 ms later, a user line.

    Session 723eef98 (2026-12-08): a tail page ending at the user line
    served the queue copy on the older page, and the web showed "finished"
    twice. The pairing reads the session's facts, so either page alone serves
    at most one copy.
    """
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 8, 14, 37, 58, 928_000, tzinfo=UTC)
    finished = 'Agent "Fix the flaky import test" finished'
    rows = [
        ("e24ebe80", "assistant", None, 7_560_000, t0 - timedelta(seconds=30)),
        ("queue-task-7568617", "system", "queue_operation", 7_568_617, t0),
        ("b6d75265", "user", "user_message", 7_572_907, t0 + timedelta(milliseconds=9)),
        ("a-reply", "assistant", None, 7_580_000, t0 + timedelta(seconds=5)),
    ]
    events, facts = [], []
    for event_id, role, source, position, at in rows:
        event = {**_event(event_id, role, at), "raw_locator": {"source_position": position, "event_subordinal": 0}}
        if source is not None:
            event |= {"interaction_kind": "provider_notification", "content_text": finished}
            facts.append(
                {
                    "kind": "delegation.task_notification",
                    "at": at,
                    "source_position": position,
                    "payload": {"task_id": "a5f0c3e1d2b4a6978", "status": "completed", "summary": finished, "source": source},
                }
            )
        events.append(event)
    # An agent absorbed mid-turn has only its queue copy: it stays a row.
    absorbed_at = t0 + timedelta(seconds=2)
    events.append(
        {
            **_event("queue-task-7575000", "system", absorbed_at),
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "Other" finished',
            "raw_locator": {"source_position": 7_575_000, "event_subordinal": 0},
        }
    )
    facts.append(
        {
            "kind": "delegation.task_notification",
            "at": absorbed_at,
            "source_position": 7_575_000,
            "payload": {"task_id": "b000000000000001", "status": "completed", "source": "queue_operation"},
        }
    )
    events.sort(key=lambda event: event["raw_locator"]["source_position"])

    def served_ids(page_events: list[dict[str, object]], *, cursor: str | None) -> list[str]:
        envelope = _workspace_envelope(
            owner_id=7,
            session_id=session_id,
            session=session,
            session_commit_seq="9",
            branch_mode="head",
            anchor="tail",
            cursor=cursor,
            storage={"commit_seq": "9", "session": {"updated_at": (t0 + timedelta(seconds=6)).isoformat()}},
            page={"events": page_events, "total": len(events), "generation_id": "g1", "next_cursor": None},
            receipts=[],
            facts=facts,
        )
        return [item["event"]["id"] for item in envelope["projection"]["items"] if item.get("event")]

    # The older page ends between the two copies; the newer page starts at the user line.
    older = served_ids(events[:2], cursor="b6d75265")
    newer = served_ids(events[2:], cursor=None)
    assert older == ["e24ebe80"]
    assert newer == ["b6d75265", "queue-task-7575000", "a-reply"]
    # One page holding both copies serves the user copy only.
    assert served_ids(events, cursor=None) == ["e24ebe80", "b6d75265", "queue-task-7575000", "a-reply"]


@pytest.mark.asyncio
async def test_engine_wire_fact_shapes_project_worktree_cron_waiting_and_dedup(monkeypatch):
    """Engine parser.rs fact keys validate through catalogd and project onto HUD and workspace items."""
    from zerg.services.session_provider_facts import project_session_hud

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-facts-wire-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        t0 = datetime(2026, 11, 14, 16, 0, tzinfo=UTC)
        payload = _payload_for_source(tenant_id=tenant_id, epoch=uuid4(), opaque_source_id="wire-shapes.jsonl")
        payload["session_id"] = str(session_id)
        payload["facts"] = [
            {
                "kind": "session.worktree",
                "at": (t0 + timedelta(seconds=1)).isoformat(),
                "source_position": 1,
                "payload": {
                    "active": True,
                    "worktree_name": "wt-rs",
                    "worktree_branch": "feat/rs",
                    "worktree_path": "/repo/.claude/worktrees/wt-rs",
                    "original_cwd": "/repo",
                },
            },
            {
                "kind": "delegation.scheduled",
                "at": (t0 + timedelta(seconds=2)).isoformat(),
                "source_position": 2,
                "payload": {
                    "task_id": "cron-rs",
                    "task_kind": "cron",
                    "cron": "*/10 * * * *",
                    "cron_kind": "recurring",
                    "prompt": "Poll RS",
                },
            },
            {
                "kind": "delegation.waiting",
                "at": (t0 + timedelta(seconds=3)).isoformat(),
                "source_position": 3,
                "payload": {"pending_background_agents": 3},
            },
        ]

        res = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert res.status_code == 200, res.text

        listed = await stack.catalog.call("session.provider_facts.list.v2", {"session_id": str(session_id)})
        facts = provider_facts_from_rows(listed["facts"])
        hud = project_session_hud(
            facts,
            None,
            delegation=SimpleNamespace(state="unknown", items=None, kinds=None),
            base_hud={"provider": "claude"},
        )
        assert hud["worktree"] == {
            "name": "wt-rs",
            "branch": "feat/rs",
            "path": "/repo/.claude/worktrees/wt-rs",
            "original_cwd": "/repo",
        }
        assert hud["session_crons"] == [{"id": "cron-rs", "schedule": "*/10 * * * *", "recurring": True, "prompt": "Poll RS"}]
        assert hud["pending_background_agent_count"] == 3

    # Verify user_message source on rich task_notification dedups duplicate queue_operation rows.
    t1 = t0 + timedelta(seconds=5)
    t2 = t0 + timedelta(seconds=6)
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    events = [
        {
            "event_id": "ev-user-msg",
            "cursor": 1,
            "role": "system",
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "Worker" completed',
            "timestamp": t1.isoformat(),
            "raw_locator": {"source_position": 1, "event_subordinal": 0},
        },
        {
            "event_id": "ev-queue-dup",
            "cursor": 2,
            "role": "system",
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "Worker" completed',
            "timestamp": t2.isoformat(),
            "raw_locator": {"source_position": 2, "event_subordinal": 0},
        },
    ]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="2",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "2", "session": {"updated_at": t2.isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=[
            {
                "kind": "delegation.task_notification",
                "at": t1,
                "source_position": 1,
                "payload": {"task_id": "bg-rs", "status": "completed", "source": "user_message", "result": "OK"},
            },
            {
                "kind": "delegation.task_notification",
                "at": t2,
                "source_position": 2,
                "payload": {"task_id": "bg-rs", "status": "completed", "source": "queue_operation"},
            },
        ],
    )
    projected_ids = [item["event"]["id"] for item in envelope["projection"]["items"] if item.get("event")]
    assert projected_ids == ["ev-user-msg"]


def test_a_user_interrupted_claude_turn_is_servable_as_last_turn():
    """The engine ships `turn.end` outcome=interrupted for Claude's interrupt marker.

    `last_turn` carries that outcome through, so the served `LastTurnResponse`
    must accept it. When it did not, the session state read failed with a 503
    after every Claude interrupt and Runtime Host never offered send_input again.
    """
    from zerg.services.session_views import LastTurnResponse

    t0 = datetime(2026, 11, 15, 20, 0, 0, tzinfo=UTC)
    facts = [
        {
            "kind": "turn.end",
            "at": t0,
            "source_position": 9,
            "payload": {"outcome": "interrupted", "source": "user_interrupt"},
        }
    ]
    turn = last_turn(facts, {})
    assert turn is not None and turn["outcome"] == "interrupted"
    assert LastTurnResponse.model_validate(turn).outcome == "interrupted"


def test_session_checklist_projection_replace_upsert_and_retirement():
    """session.checklist folds replace/upsert facts, tracks counts, and retires stale plans."""
    from zerg.services.session_provider_facts import checklist as project_checklist
    from zerg.services.session_views import SessionChecklistResponse

    t0 = datetime(2026, 11, 28, 16, 20, 0, tzinfo=UTC)
    t1 = t0 + timedelta(seconds=5)
    t2 = t0 + timedelta(seconds=10)
    t3 = t0 + timedelta(seconds=15)
    t4 = t0 + timedelta(seconds=20)
    t5 = t0 + timedelta(seconds=30)

    # Full-replace projection + incremental TaskCreate / TaskUpdate / delete fold.
    facts = [
        {
            "kind": "session.checklist",
            "at": t0,
            "source_position": 10,
            "payload": {
                "op": "replace",
                "provider_tool": "TodoWrite",
                "items": [
                    {"id": "a", "title": "Add parser fact", "status": "completed"},
                    {"id": "b", "title": "Wire catalogd", "status": "pending"},
                ],
            },
        },
        {
            "kind": "session.checklist",
            "at": t1,
            "source_position": 20,
            "payload": {
                "op": "upsert",
                "provider_tool": "TaskCreate",
                "items": [{"id": "3", "title": "Ship web dock", "active_title": "Shipping web dock", "status": "pending"}],
            },
        },
        {
            "kind": "session.checklist",
            "at": t2,
            "source_position": 30,
            "payload": {
                "op": "upsert",
                "provider_tool": "TaskUpdate",
                "items": [{"id": "3", "status": "in_progress"}],
            },
        },
        {
            "kind": "session.checklist",
            "at": t3,
            "source_position": 40,
            "payload": {
                "op": "upsert",
                "provider_tool": "TaskUpdate",
                "items": [{"id": "b", "status": "deleted"}],
            },
        },
    ]
    projected = project_checklist(facts)
    assert projected is not None
    validated = SessionChecklistResponse.model_validate(projected)
    assert validated.counts.total == 2
    assert validated.counts.done == 1
    assert validated.counts.in_progress == 1
    assert validated.current_title == "Shipping web dock"
    assert validated.state == "active"
    assert [item.title for item in validated.items] == ["Add parser fact", "Ship web dock"]

    # Incomplete checklist becomes stale once a newer user turn ended without updating it.
    stale_incomplete = project_checklist(
        facts + [{"kind": "turn.end", "at": t5, "source_position": 60, "payload": {"outcome": "completed"}}],
        last_user_input_at=t4,
        activity_state="idle",
    )
    assert stale_incomplete is not None and stale_incomplete["state"] == "stale"

    # Complete checklist stays `complete` until a newer user message arrives, then becomes `stale`.
    done_facts = [
        {
            "kind": "session.checklist",
            "at": t0,
            "source_position": 10,
            "payload": {
                "op": "replace",
                "provider_tool": "update_steps",
                "items": [
                    {"title": "Step 1", "status": "completed"},
                    {"title": "Step 2", "status": "skipped"},
                ],
            },
        }
    ]
    completed = project_checklist(done_facts, last_user_input_at=t0 - timedelta(seconds=5), activity_state="idle")
    assert completed is not None and completed["state"] == "complete"
    assert completed["counts"] == {"total": 2, "done": 1, "in_progress": 0}
    retired = project_checklist(done_facts, last_user_input_at=t1, activity_state="thinking")
    assert retired is not None and retired["state"] == "stale"

    # A message typed straight into the provider's terminal never updates
    # Longhouse's input time; the turn it started still retires the plan.
    typed_in_terminal = project_checklist(
        done_facts,
        last_user_input_at=latest_user_turn_at(t0 - timedelta(hours=1), t1),
        activity_state="idle",
    )
    assert typed_in_terminal is not None and typed_in_terminal["state"] == "stale"
    assert latest_user_turn_at(None, t1.isoformat(), t0) == t1
    assert latest_user_turn_at(None, None) is None


def test_workspace_envelope_surfaces_projected_checklist():
    """The workspace envelope carries session.checklist from provider facts."""
    session_id = uuid4()
    t0 = datetime(2026, 11, 28, 16, 20, 0, tzinfo=UTC)
    t1 = t0 + timedelta(seconds=7)
    session = SimpleNamespace(
        provider="antigravity",
        origin_kind=None,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        session_state=SimpleNamespace(
            last_user_input_at=t0,
            turn=None,
            activity=SimpleNamespace(state="thinking"),
            delegation=None,
        ),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="3",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": t1.isoformat()}},
        page={"events": [], "total": 0, "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=[
            {
                "kind": "session.checklist",
                "at": t1,
                "source_position": 177,
                "payload": {
                    "op": "replace",
                    "provider_tool": "update_steps",
                    "items": [
                        {"title": "Kill livelocked git fetch", "status": "completed"},
                        {"title": "Gate Kopia backup", "status": "in_progress"},
                    ],
                },
            }
        ],
    )
    cl = envelope["session"]["checklist"]
    assert cl is not None
    assert cl["counts"] == {"total": 2, "done": 1, "in_progress": 1}
    assert cl["current_title"] == "Gate Kopia backup"
    assert cl["state"] == "active"
    assert cl["provider_tool"] == "update_steps"


def test_tool_presentation_formats_checklist_tool_summaries():
    """Checklist tools get compact served summaries instead of falling back to 'OK'."""
    from zerg.services.tool_presentation import extract_derived_tool_intent

    assert (
        extract_derived_tool_intent(
            "update_steps",
            {
                "steps": [
                    {"status": "done", "title": "Kill git fetch"},
                    {"status": "in_progress", "title": "Gate Kopia backup"},
                    {"status": "pending", "title": "Check Low Power Mode"},
                ]
            },
        )
        == "1/3 · Gate Kopia backup"
    )
    assert (
        extract_derived_tool_intent(
            "TodoWrite",
            {
                "todos": [
                    {"content": "Step 1", "status": "completed"},
                    {"content": "Step 2", "status": "completed"},
                ]
            },
        )
        == "2/2 done"
    )
    assert (
        extract_derived_tool_intent(
            "update_plan",
            {"explanation": "Running checks", "plan": [{"step": "Run pytest", "status": "in_progress"}]},
        )
        == "0/1 · Run pytest"
    )
    assert extract_derived_tool_intent("TaskCreate", {"subject": "Ship web dock"}) == "Add: Ship web dock"
    assert extract_derived_tool_intent("TaskUpdate", {"taskId": "2", "status": "in_progress"}) == "#2 → in_progress"
    assert extract_derived_tool_intent("todo", {"op": "done", "task": "Read code"}) == "✓ Read code"


def _failed_console_envelope(*, facts):
    from zerg.services.session_input_links import input_receipts_from_rows

    session_id = uuid4()
    session = SimpleNamespace(
        provider="codex",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 8, 2, 0, 0, tzinfo=UTC)
    events = [_event("u-1", "user", t0)]
    receipts = input_receipts_from_rows(
        [
            {
                "id": "r-1",
                "intent": "auto",
                "status": "delivered",
                "text": "hi",
                "created_at": t0.isoformat(),
                "updated_at": (t0 + timedelta(seconds=4)).isoformat(),
                "turn_state": "failed",
                "error_json": json.dumps(
                    {
                        "code": "provider_quota_exceeded",
                        "message": "run_failed: Codex turn ended with status failed: You exceeded your current quota.",
                    }
                ),
            }
        ]
    )
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="3",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": t0.isoformat()}},
        page={"events": events, "total": 1, "generation_id": "g1", "next_cursor": None},
        receipts=receipts,
        facts=facts(t0),
    )
    return envelope


def test_a_console_turn_the_provider_failed_shows_its_words_on_the_timeline_once():
    """Codex reports an out-of-credits turn only on the wire; the timeline still says so, in its words."""

    envelope = _failed_console_envelope(facts=lambda t0: [])
    notices = [item["event"] for item in envelope["projection"]["items"] if (item.get("event") or {}).get("api_error")]
    assert [notice["id"] for notice in notices] == ["receipt:r-1:failure"]
    assert notices[0]["role"] == "system"
    assert notices[0]["content_text"] == "Usage limit reached: You exceeded your current quota."
    assert notices[0]["api_error"]["failure_class"] == "quota"
    # The projection's own fields never reach the served receipt.
    assert set(envelope["session"]["input_receipts"][0]) & {"id", "error_json", "updated_at"} == set()

    # A provider that wrote the error into its transcript already shows it.
    envelope = _failed_console_envelope(
        facts=lambda t0: [
            {
                "kind": "step.api_error",
                "at": t0 + timedelta(seconds=3),
                "source_position": 2,
                "payload": {"error": "You exceeded your current quota."},
            }
        ]
    )
    notices = [item["event"] for item in envelope["projection"]["items"] if (item.get("event") or {}).get("api_error")]
    assert [notice["id"] for notice in notices] == ["fact:api_error:2"]


def test_a_terminal_provider_that_crashed_shows_it_on_the_timeline_once():
    """A Helm provider killed mid-turn writes nothing; its run's end is shown as a crash."""

    session_id = uuid4()
    t0 = datetime(2026, 12, 8, 7, 45, 0, tzinfo=UTC)
    run = SimpleNamespace(id="run-1", end_reason="provider_crashed", ended_at=t0 + timedelta(seconds=4))

    def envelope(facts: list[dict[str, object]]) -> dict[str, object]:
        session = SimpleNamespace(
            provider="claude",
            runtime_display=SimpleNamespace(lifecycle="open"),
            capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
            session_state=SimpleNamespace(run=run),
            model_dump=lambda mode: {"id": str(session_id)},
        )
        return _workspace_envelope(
            owner_id=7,
            session_id=session_id,
            session=session,
            session_commit_seq="3",
            branch_mode="head",
            anchor="tail",
            cursor=None,
            storage={"commit_seq": "3", "session": {"updated_at": t0.isoformat()}},
            page={"events": [_event("u-1", "user", t0)], "total": 1, "generation_id": "g1", "next_cursor": None},
            receipts=[],
            facts=facts,
        )

    notices = [item["event"] for item in envelope([])["projection"]["items"] if (item.get("event") or {}).get("api_error")]
    assert [notice["id"] for notice in notices] == ["run:run-1:crash"]
    assert notices[0]["content_text"] == "Provider crashed: Claude's process ended unexpectedly."
    assert notices[0]["api_error"]["failure_class"] == "crash"

    # A provider that said why it stopped already shows that instead.
    said = {
        "kind": "step.api_error",
        "at": (t0 + timedelta(seconds=3)).isoformat(),
        "source_position": 2,
        "payload": {"error": "panic: out of memory", "terminal": True},
    }
    ids = [item["event"]["id"] for item in envelope([said])["projection"]["items"] if (item.get("event") or {}).get("api_error")]
    assert ids == ["fact:api_error:2"]


def test_claudes_own_sleep_error_line_is_one_notice_not_a_reply():
    """2026-12-09: Claude wrote its sleep error as an assistant line; it is served once, as a notice."""

    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        origin_kind=None,
        home_label="cinder",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    t0 = datetime(2026, 12, 10, 0, 24, 26, tzinfo=UTC)
    t1 = datetime(2026, 12, 10, 0, 31, 42, tzinfo=UTC)
    words = "API Error: Your computer went to sleep mid-response. The response above may be incomplete."
    events = [
        {
            **_event("a-reply", "assistant", t0),
            "content_text": "Spot-checking the canary.",
            "raw_locator": {"source_position": 0, "event_subordinal": 0},
        },
        {
            **_event("a-sleep", "assistant", t1),
            "content_text": words,
            "raw_locator": {"source_position": 1, "event_subordinal": 0},
        },
    ]
    facts = [
        {
            "kind": "step.api_error",
            "at": t1,
            "source_position": 1,
            "payload": {"error": words, "error_type": "server_error", "terminal": True},
        }
    ]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="5",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "5", "session": {"updated_at": t1.isoformat()}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
    )
    by_id = {item["event"]["id"]: item["event"] for item in envelope["projection"]["items"] if item.get("event")}
    assert set(by_id) == {"a-reply", "a-sleep"}
    notice = by_id["a-sleep"]
    assert notice["role"] == "system"
    assert notice["interaction_kind"] == "provider_notification"
    assert notice["api_error"]["failure_class"] == "machine_slept"
    assert notice["api_error"]["headline"] == "Cut off: cinder went to sleep"
    assert notice["api_error"]["sentence"].startswith("Claude's reply was cut off because cinder went to sleep.")
    assert notice["api_error"]["error"] == words
    # The model's real reply stays a reply.
    assert by_id["a-reply"]["role"] == "assistant"


def test_a_turn_end_lands_on_the_row_it_ends_when_two_sources_share_an_engine_id():
    """Rows from two sources of one session can carry one engine id (an
    Antigravity worker's step 3 and its parent's); clients tell them apart by
    the served id, so the turn end is keyed by it."""
    t0 = datetime(2026, 12, 11, 9, 0, 0, tzinfo=UTC)
    primary = _event("antigravity-step-3-content", "assistant", t0)
    secondary = {
        **_event("antigravity-step-3-content", "assistant", t0 + timedelta(seconds=30)),
        "served_id": "src-0a1b2c3d:antigravity-step-3-content",
    }
    events = [_event("u-1", "user", t0 - timedelta(seconds=5)), primary, secondary]
    end = {"kind": "turn.duration", "at": t0 + timedelta(seconds=31), "payload": {"duration_ms": 36_000}}
    assert set(turn_ends_by_event([end], events)) == {"src-0a1b2c3d:antigravity-step-3-content"}
    early = {"kind": "turn.duration", "at": t0 + timedelta(seconds=1), "payload": {"duration_ms": 6_000}}
    assert set(turn_ends_by_event([early], events)) == {"antigravity-step-3-content"}
