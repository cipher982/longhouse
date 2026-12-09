"""Every list stream subscriber shares one catalog read per wake burst.

The timeline stream and the machine sessions stream each answered a wake with
their own catalog read: N subscribers cost N ``session.timeline.list.v2``
calls per burst, and each machine stream added a
``session.shadow_state.read.batch.v2`` of its own. On dogfood (about four
subscribers) those two methods ran 162 times a minute each at p50 85-99 ms.

These tests run real streams against a real catalogd and count the catalog
calls at the read gateway, then check the frames against what the old
per-subscriber path produced for the same sessions.
"""

from __future__ import annotations

import asyncio
import json
import os
from collections import Counter
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import live_catalog  # noqa: E402,F401
from zerg.services import catalog_read_gateway  # noqa: E402
from zerg.services import live_catalog_timeline  # noqa: E402
from zerg.services import timeline_read_hub  # noqa: E402
from zerg.services.catalog_read_gateway import shadow_session_states_snapshot  # noqa: E402
from zerg.services.session_pubsub import TOPIC_TIMELINE  # noqa: E402
from zerg.services.session_pubsub import SessionPubsub  # noqa: E402
from zerg.services.timeline_session_listing import TimelineSessionListParams  # noqa: E402


def _params(*, device_id: str | None = None, limit: int = 20) -> TimelineSessionListParams:
    # The browser default and the machine stream's own params
    # (routers/agents_sessions.py) are the same filter set.
    return TimelineSessionListParams(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=device_id,
        days_back=14,
        query=None,
        limit=limit,
        offset=0,
        sort=None,
        mode="lexical",
        context_mode="forensic",
    )


class _Request:
    async def is_disconnected(self) -> bool:
        return False


def _count_catalog_calls(monkeypatch) -> Counter:
    calls: Counter = Counter()
    real = catalog_read_gateway.call_catalogd_sync

    def counted(socket_path, method, **kwargs):
        calls[method] += 1
        return real(socket_path, method, **kwargs)

    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", counted)
    return calls


async def _until(predicate, *, timeout: float = 20.0) -> None:
    deadline = asyncio.get_running_loop().time() + timeout
    while not predicate():
        if asyncio.get_running_loop().time() > deadline:
            raise AssertionError("timed out waiting for stream frames")
        await asyncio.sleep(0.01)


def _session_frames(frames: list[dict]) -> list[dict]:
    return [frame for frame in frames if frame["event"].startswith("session_")]


def _without_server_clock(frame: dict) -> dict:
    data = json.loads(frame["data"])
    data.pop("server_now_ms", None)
    return {**frame, "data": data}


def _old_timeline_frames(params, *, owner_id: int, session_ids: list[str], event_id: str, sent_threads: dict[str, str]) -> list[dict]:
    """What the old per-subscriber targeted read sent, built the old way: removes, then upserts."""

    response = live_catalog_timeline.list_live_catalog_timeline(params=params, owner_id=owner_id, session_ids=session_ids)
    admitted = {str(card.head.id) for card in response.sessions}
    frames = [
        {"event": "session_remove", "id": event_id, "data": {"thread_id": sent_threads[session_id], "session_id": session_id}}
        for session_id in session_ids
        if session_id not in admitted and session_id in sent_threads
    ]
    frames.extend(
        {"event": "session_upsert", "id": event_id, "data": {"session": card.model_dump(mode="json")}} for card in response.sessions
    )
    return frames


def _old_machine_frames(*, owner_id: int, session_ids: list[str], fanout: dict) -> list[dict]:
    """The old machine path: session.shadow_state.read.batch.v2, then one frame per session in id order."""

    snapshot = shadow_session_states_snapshot(sorted(session_ids), owner_id=owner_id)
    frames = []
    for session_id, item in zip(sorted(session_ids), snapshot["sessions"]):
        session, _alias, commit_seq = live_catalog_timeline._project_live_catalog_session_snapshot(
            {**item, "commit_seq": str(snapshot["commit_seq"]), "observed_at": snapshot["observed_at"]},
            include_hidden=False,
        )
        if session is None:
            frames.append({"event": "session_remove", "data": json.dumps({"session_id": session_id, "source": "runtime_host"})})
            continue
        delta = live_catalog_timeline.project_machine_session_delta(session, commit_seq=commit_seq, fanout=fanout, canonical=True)
        frames.append({"event": "session_delta", "data": json.dumps(delta, sort_keys=True, separators=(",", ":"))})
    return frames


def _set_preferences(live_catalog, *, owner_id: int, session_id: str, notification_muted=None, hidden=None) -> None:  # noqa: F811
    live_catalog.rpc(
        "session.preferences.update.v2",
        {
            "session_id": session_id,
            "owner_id": owner_id,
            "notification_muted": notification_muted,
            "user_hidden_from_timeline": hidden,
            "last_read_at": None,
            "observed_at": datetime.now(UTC).isoformat(),
        },
    )


def test_n_subscribers_share_one_catalog_read_per_burst_per_filter_set(live_catalog, monkeypatch):  # noqa: F811
    owner = live_catalog.create_user("hub-owner@example.test")
    first_generation = uuid4()
    first = live_catalog.commit_session(
        owner_id=owner, texts=("first session",), device_id="cinder", generation_id=first_generation
    ).session_id
    second = live_catalog.commit_session(owner_id=owner, texts=("second session",), device_id="wisp").session_id
    first_id, second_id = str(first), str(second)

    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    calls = _count_catalog_calls(monkeypatch)

    timeline_default = [_params(), _params(), _params(limit=50)]  # a page size does not split a targeted read
    timeline_wisp = _params(device_id="wisp")
    machine_default = [_params(limit=40), _params(limit=40)]

    async def run():
        streams = [
            live_catalog_timeline.stream_live_catalog_timeline(_Request(), params=params, skip_initial_replay=False, owner_id=owner)
            for params in [*timeline_default, timeline_wisp]
        ] + [
            live_catalog_timeline.stream_live_catalog_machine_sessions(_Request(), params=params, skip_initial_replay=False, owner_id=owner)
            for params in machine_default
        ]
        received: list[list[dict]] = [[] for _ in streams]

        async def pump(stream, sink):
            async for frame in stream:
                sink.append(frame)

        tasks = [asyncio.create_task(pump(stream, sink)) for stream, sink in zip(streams, received)]
        try:
            # Initial pages: two sessions for every default subscriber, one for wisp.
            expected_initial = [2, 2, 2, 1, 2, 2]
            await _until(lambda: [len(_session_frames(sink)) for sink in received] == expected_initial)
            initial_lengths = [len(sink) for sink in received]
            calls.clear()

            # One session changes and the other leaves every timeline, then
            # one burst of wakes names both.
            live_catalog.commit_session(
                owner_id=owner,
                session_id=first,
                generation_id=first_generation,
                texts=("first session updated",),
                device_id="cinder",
                now=datetime.now(UTC).replace(microsecond=0) + timedelta(seconds=5),
            )
            _set_preferences(live_catalog, owner_id=owner, session_id=second_id, hidden=True)
            fanout = {"kind": "ingest", "server_fanout_at_ms": 1234}
            for session_id in (first_id, second_id):
                bus.publish(TOPIC_TIMELINE, {**fanout, "session_id": session_id})
            seq = bus.peek_latest_seq(TOPIC_TIMELINE)

            # Default subscribers see both sessions change; wisp sees its one.
            await _until(lambda: [len(_session_frames(sink)) for sink in received] == [4, 4, 4, 2, 4, 4])
            # Let a stray extra frame show up before counting.
            await asyncio.sleep(0.2)
            burst_calls = Counter(calls)
            burst_frames = [_session_frames(sink[length:]) for sink, length in zip(received, initial_lengths)]
            return burst_calls, burst_frames, seq, fanout
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    burst_calls, burst_frames, seq, fanout = asyncio.run(run())

    # One targeted read for the default filter set (three timeline and two
    # machine subscribers), one for the wisp filter set. No shadow-state
    # batch reads: machine deltas come from the same cards. A session left
    # every timeline, so each timeline page (default, limit=50, wisp) is read
    # once more, shared, to send the change with the page total.
    assert burst_calls == Counter({"session.timeline.list.v2": 5})

    event_id = f"{bus.stream_epoch}:{seq}"
    both = sorted([first_id, second_id])
    # Storage-v2 sessions are their own thread.
    sent = {first_id: first_id, second_id: second_id}
    old_default = _old_timeline_frames(_params(), owner_id=owner, session_ids=both, event_id=event_id, sent_threads=sent)
    old_wisp = _old_timeline_frames(timeline_wisp, owner_id=owner, session_ids=both, event_id=event_id, sent_threads={second_id: second_id})
    assert sorted(frame["event"] for frame in old_default) == ["session_remove", "session_upsert"]
    assert [frame["event"] for frame in old_wisp] == ["session_remove"]

    def without_total(frame: dict, total: int) -> dict:
        frame = _without_server_clock(frame)
        assert frame["data"].pop("total") == total
        assert frame["data"].pop("has_real_sessions") is True
        return frame

    # The same frames, now carrying the page total: one session left.
    for frames in burst_frames[:3]:
        assert [without_total(frame, 1) for frame in frames] == old_default
    assert [without_total(frame, 0) for frame in burst_frames[3]] == old_wisp

    old_machine = _old_machine_frames(owner_id=owner, session_ids=[first_id, second_id], fanout=fanout)
    for frames in burst_frames[4:]:
        assert frames == old_machine


def test_a_subscriber_that_leaves_does_not_cancel_the_shared_read():
    reads: list[list[str] | None] = []

    def run(ids, single_attempt):
        reads.append(ids)
        return {"ids": ids, "single_attempt": single_attempt}

    async def scenario():
        hub = timeline_read_hub.SharedReads(id_limit=200)
        leaving = asyncio.create_task(hub.read("key", ids=["a"], single_attempt=True, run=run))
        staying = asyncio.create_task(hub.read("key", ids=["b"], single_attempt=False, run=run))
        await asyncio.sleep(0)
        leaving.cancel()
        result = await staying
        return result, leaving.cancelled()

    result, cancelled = asyncio.run(scenario())

    assert cancelled
    # One read for both; the request that wanted retries keeps them.
    assert reads == [["a", "b"]]
    assert result == {"ids": ["a", "b"], "single_attempt": False}


def test_a_read_that_has_started_takes_no_new_ids():
    """A request joins only a read that has not started, so it never gets a result older than its wake."""

    reads: list[list[str] | None] = []

    async def scenario():
        hub = timeline_read_hub.SharedReads(id_limit=200)
        loop = asyncio.get_running_loop()
        reading = asyncio.Event()

        def run(ids, _single_attempt):
            reads.append(ids)
            loop.call_soon_threadsafe(reading.set)
            return ids

        first = asyncio.create_task(hub.read("key", ids=["a"], single_attempt=False, run=run))
        await reading.wait()
        second = await hub.read("key", ids=["a"], single_attempt=False, run=run)
        return await first, second

    first, second = asyncio.run(scenario())

    assert reads == [["a"], ["a"]]
    assert first == second == ["a"]


def test_a_full_union_opens_another_read():
    reads: list[list[str] | None] = []

    async def scenario():
        hub = timeline_read_hub.SharedReads(id_limit=3)
        run = lambda ids, _single: reads.append(ids) or ids  # noqa: E731
        return await asyncio.gather(
            hub.read("key", ids=["a", "b"], single_attempt=False, run=run),
            hub.read("key", ids=["b", "c"], single_attempt=False, run=run),
            hub.read("key", ids=["d", "e"], single_attempt=False, run=run),
            hub.read("other", ids=["a"], single_attempt=False, run=run),
        )

    results = asyncio.run(scenario())

    assert sorted(reads) == [["a"], ["a", "b", "c"], ["d", "e"]]
    assert results == [["a", "b", "c"], ["a", "b", "c"], ["d", "e"], ["a"]]


def test_a_failed_shared_read_fails_every_subscriber_that_joined_it():
    async def scenario():
        hub = timeline_read_hub.SharedReads(id_limit=200)

        def run(_ids, _single):
            raise live_catalog_timeline.CatalogReadError("resource_exhausted", "busy")

        return await asyncio.gather(
            hub.read("key", ids=["a"], single_attempt=True, run=run),
            hub.read("key", ids=["b"], single_attempt=True, run=run),
            return_exceptions=True,
        )

    results = asyncio.run(scenario())

    assert [type(result).__name__ for result in results] == ["CatalogReadError", "CatalogReadError"]


def test_upsert_frames_are_byte_identical_to_json_dumps():
    payload = {"thread_id": str(uuid4()), "head": {"id": "x", "title": 'quote " and é', "n": 1.5, "none": None}}
    card = SimpleNamespace(thread_id=payload["thread_id"], head=SimpleNamespace(id="x"), model_dump=lambda mode: payload)
    shared = live_catalog_timeline._SharedCard(card)
    now_ms = int(datetime.now(UTC).timestamp() * 1000)
    response = SimpleNamespace(total=7, has_real_sessions=True)

    assert live_catalog_timeline._upsert_data(shared, None, now_ms) == json.dumps({"session": payload, "server_now_ms": now_ms})
    assert live_catalog_timeline._upsert_data(shared, response, now_ms) == json.dumps(
        {"session": payload, "server_now_ms": now_ms, "total": 7, "has_real_sessions": True}
    )


@pytest.mark.parametrize("field", ["runtime_version", "commit_seq"])
def test_shared_signature_matches_the_card_signature(field):
    payload = {"thread_id": "t", "head": {"id": "x", "runtime_version": 3, "session_state": {"commit_seq": 9, "state": "idle"}}}
    card = SimpleNamespace(thread_id="t", head=SimpleNamespace(id="x"), model_dump=lambda mode: json.loads(json.dumps(payload)))
    shared = live_catalog_timeline._SharedCard(card)

    assert shared.timeline_signature == live_catalog_timeline._timeline_card_signature(card)
    # The frame still carries the coordinates the signature leaves out.
    assert field in shared.session_json
