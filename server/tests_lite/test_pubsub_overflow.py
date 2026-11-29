"""Pubsub overflow is never silent, and each stream answers it.

A subscriber queue that fills drops a wake. The bus counts it
(``pubsub_overflow_total``) and raises the subscription's overflow flag; the
timeline and machine-sessions streams answer with a full page read, and the
workspace stream ends its response so the client resumes from Last-Event-ID.
"""

from __future__ import annotations

import asyncio
import json
import os
import time
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

import pytest
from prometheus_client import REGISTRY

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.timeline as timeline_mod  # noqa: E402
import zerg.services.live_catalog_timeline as live_catalog_timeline  # noqa: E402
import zerg.services.session_pubsub as session_pubsub  # noqa: E402
from zerg.services.session_pubsub import TOPIC_TIMELINE  # noqa: E402
from zerg.services.session_pubsub import SessionPubsub  # noqa: E402
from zerg.services.session_pubsub import topic_session  # noqa: E402
from zerg.services.timeline_session_listing import TimelineSessionListParams  # noqa: E402


def _overflows(topic: str) -> float:
    return REGISTRY.get_sample_value("pubsub_overflow_total", {"topic": topic}) or 0.0


def _pushes(stream: str) -> float:
    return REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": stream}) or 0.0


@pytest.mark.asyncio
async def test_a_full_queue_raises_the_flag_once_and_counts_the_drop():
    bus = SessionPubsub(subscriber_queue_size=2)
    before = _overflows("session")
    with bus.subscribe(topic_session("abc")) as sub:
        assert sub.take_overflow() is False
        for event_id in range(3):
            bus.publish(topic_session("abc"), {"event_id": event_id})
        assert sub.drops == 1
        assert sub.take_overflow() is True
        assert sub.take_overflow() is False  # taking clears it
        # Drop-oldest: the newest two remain.
        assert [(await sub.next_message(timeout=0.1)).payload["event_id"] for _ in range(2)] == [1, 2]
    assert _overflows("session") == before + 1


def test_a_replay_that_does_not_fit_is_an_overflow_too():
    bus = SessionPubsub(subscriber_queue_size=2)
    for event_id in range(4):
        bus.publish(TOPIC_TIMELINE, {"event_id": event_id})
    before = _overflows("timeline")
    with bus.subscribe(TOPIC_TIMELINE, since_seq=0) as sub:
        assert sub.take_overflow() is True
    assert _overflows("timeline") == before + 1


def test_every_message_carries_its_publish_time():
    bus = SessionPubsub()
    started_ms = int(time.time() * 1000)
    bus.publish(TOPIC_TIMELINE, {"session_id": "s"})
    (message,) = bus._topics[TOPIC_TIMELINE].buffer
    assert 0 < time.monotonic() - message.published_at < 5
    assert message.published_at_ms >= started_ms


def _params() -> TimelineSessionListParams:
    return TimelineSessionListParams(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=None,
        days_back=14,
        query=None,
        limit=20,
        offset=0,
        sort=None,
        mode="lexical",
        context_mode="forensic",
    )


def _card(session_id: str, state: str):
    head = SimpleNamespace(id=session_id, session_state=SimpleNamespace(commit_seq=1), device_id="cinder")
    return SimpleNamespace(
        thread_id=session_id,
        head=head,
        model_dump=lambda mode: {"thread_id": session_id, "head": {"id": session_id, "session_state": {"state": state}}},
    )


class _Request:
    def __init__(self, checks: int) -> None:
        self.checks = checks

    async def is_disconnected(self) -> bool:
        self.checks -= 1
        return self.checks < 0


def test_timeline_stream_answers_an_overflow_with_a_full_page_read(monkeypatch):
    bus = SessionPubsub(subscriber_queue_size=2)
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    quiet, lost = str(uuid4()), str(uuid4())
    reads: list[list[str] | None] = []

    def list_snapshot(*, params, owner_id, session_ids=None):
        reads.append(session_ids)
        if len(reads) == 1:
            # While the first page is read, a burst of wakes overflows the
            # queue. The wake for `lost` is among the dropped ones.
            bus.publish(TOPIC_TIMELINE, {"session_id": lost})
            for _ in range(3):
                bus.publish(TOPIC_TIMELINE, {"session_id": quiet})
            return SimpleNamespace(sessions=[_card(quiet, "idle"), _card(lost, "idle")], total=2, has_real_sessions=True)
        return SimpleNamespace(sessions=[_card(quiet, "idle"), _card(lost, "thinking")], total=2, has_real_sessions=True)

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)
    before = _pushes("timeline")

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(_Request(2), params=_params(), skip_initial_replay=True, owner_id=1)
        return [event async for event in stream]

    events = asyncio.run(collect())

    # Without the flag the stream would re-read only `quiet` and never learn
    # that `lost` changed.
    assert reads == [None, None]
    upserts = [json.loads(event["data"]) for event in events if event["event"] == "session_upsert"]
    assert [frame["session"]["thread_id"] for frame in upserts] == [lost]
    assert isinstance(upserts[0]["server_now_ms"], int)
    connected = json.loads(next(event for event in events if event["event"] == "connected")["data"])
    assert isinstance(connected["server_now_ms"], int)
    assert _pushes("timeline") == before + 1


def test_machine_sessions_stream_answers_an_overflow_with_a_page_comparison(monkeypatch):
    bus = SessionPubsub(subscriber_queue_size=2)
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    kept, changed, gone = str(uuid4()), str(uuid4()), str(uuid4())
    reads = []

    def list_snapshot(*, params, owner_id, session_ids=None, single_attempt=False):
        reads.append(session_ids)
        if len(reads) == 1:
            return SimpleNamespace(sessions=[_card(kept, "idle"), _card(changed, "idle"), _card(gone, "idle")])
        return SimpleNamespace(sessions=[_card(kept, "idle"), _card(changed, "thinking")])

    def project(session, **_kwargs):
        # Only `changed` projects differently on the second page.
        return {"session_id": session.id, "source": "runtime_host", "changed": len(reads) > 1 and session.id == changed}

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)
    monkeypatch.setattr(live_catalog_timeline, "project_machine_session_delta", project)
    monkeypatch.setattr(
        live_catalog_timeline,
        "read_machine_stream_sessions",
        lambda *_args, **_kwargs: pytest.fail("an overflowed stream must not trust the queue"),
    )

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_machine_sessions(
            _Request(1), params=_params(), skip_initial_replay=False, owner_id=1
        )
        frames = []
        async for frame in stream:
            frames.append(frame)
            if len(frames) == 5:  # connected, lifecycle, three initial deltas
                for _ in range(4):
                    bus.publish(TOPIC_TIMELINE, {"session_id": kept})
        return frames

    frames = asyncio.run(collect())

    assert reads == [None, None]
    after = [(frame["event"], json.loads(frame["data"])["session_id"]) for frame in frames[5:]]
    assert after == [("session_delta", changed), ("session_remove", gone)]


def test_workspace_stream_ends_the_response_on_overflow_so_the_client_resumes():
    bus = SessionPubsub(subscriber_queue_size=2)
    session_id = uuid4()
    for event_id in range(5):
        bus.publish(topic_session(str(session_id)), {"kind": "ingest", "session_id": str(session_id), "event_id": event_id})

    async def collect():
        frames = []
        async for frame in timeline_mod._live_catalog_workspace_stream(
            _Request(50),
            session_id=session_id,
            skip_initial=True,
            last_event_id=0,  # replay everything: more than the queue holds
            stream_epoch=bus.stream_epoch,
        ):
            frames.append(frame)
        return frames

    with patch.object(session_pubsub, "_bus", bus), patch.object(timeline_mod, "WORKSPACE_STREAM_CHANGE_WAIT_SECONDS", 0.01):
        frames = asyncio.run(collect())

    # The stream returned long before the request disconnected, and sent no
    # workspace frame built on a partial replay.
    assert [frame["event"] for frame in frames] == ["connected", "host_lifecycle"]


def test_workspace_frames_time_publish_to_write():
    bus = SessionPubsub()
    session_id = uuid4()
    before = _pushes("workspace")

    async def collect():
        frames = []
        stream = timeline_mod._live_catalog_workspace_stream(
            _Request(3),
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            stream_epoch=bus.stream_epoch,
        )
        async for frame in stream:
            frames.append(frame)
            if frame["event"] == "workspace_changed" and len(frames) == 3:
                # Subscribed now (the initial frame was sent): one real wake.
                bus.publish(topic_session(str(session_id)), {"kind": "runtime", "session_id": str(session_id)})
        return frames

    with patch.object(session_pubsub, "_bus", bus), patch.object(timeline_mod, "WORKSPACE_STREAM_CHANGE_WAIT_SECONDS", 0.01):
        frames = asyncio.run(collect())

    # The initial frame answers no wake, so only the woken one is timed.
    assert [frame["event"] for frame in frames].count("workspace_changed") == 2
    assert _pushes("workspace") == before + 1
