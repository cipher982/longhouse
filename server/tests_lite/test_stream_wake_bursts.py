"""A burst of wakes costs a bounded number of catalog reads, and loses nothing.

The machine sessions stream used to read one session per queued wake, serially,
each read retrying for up to 4.25 s; on dogfood that put its push p50 near 1 s
and let the queue overflow. The workspace stream looked up the catalog commit
once per queued wake. Both now take a burst at once.
"""

from __future__ import annotations

import asyncio
import json
import math
import os
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

import pytest
from prometheus_client import REGISTRY

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.timeline as timeline_mod  # noqa: E402
import zerg.services.catalog_read_gateway as read_gateway  # noqa: E402
import zerg.services.live_catalog_timeline as live_catalog_timeline  # noqa: E402
import zerg.services.session_pubsub as session_pubsub  # noqa: E402
from zerg.catalogd.client import CatalogRemoteError  # noqa: E402
from zerg.catalogd.client import CatalogUnavailable  # noqa: E402
from zerg.services.catalog_read_gateway import CatalogReadError  # noqa: E402
from zerg.services.session_pubsub import TOPIC_TIMELINE  # noqa: E402
from zerg.services.session_pubsub import SessionPubsub  # noqa: E402
from zerg.services.session_pubsub import topic_session  # noqa: E402


def _pushes(stream: str) -> float:
    return REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": stream}) or 0.0


class _Request:
    def __init__(self) -> None:
        self.disconnected = False

    async def is_disconnected(self) -> bool:
        return self.disconnected


def _machine_stream(request, *, device_id=None):
    return live_catalog_timeline.stream_live_catalog_machine_sessions(
        request,
        params=SimpleNamespace(device_id=device_id),
        skip_initial_replay=True,
        owner_id=1,
    )


def _fake_projection(calls: list[str]):
    """A delta shaped like the real one: fanout coordinates ride on it, outside the signature."""

    def project(session, *, commit_seq, fanout=None, canonical=False):
        calls.append(session.id)
        delta = {"session_id": session.id, "device_id": session.device_id, "state": session.state, "commit_seq": commit_seq}
        if fanout:
            delta["fanout_kind"] = fanout.get("kind")
            delta["server_fanout_at_ms"] = fanout.get("server_fanout_at_ms")
        return delta

    return project


async def _frames_until(stream, count: int) -> list[dict]:
    frames = []
    while len(frames) < count:
        frames.append(await asyncio.wait_for(anext(stream), timeout=5.0))
    return frames


def test_a_burst_of_wakes_costs_one_batch_read_per_twenty_sessions(monkeypatch):
    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    sessions = sorted(str(uuid4()) for _ in range(25))
    state = {session_id: "idle" for session_id in sessions}
    reads: list[list[str]] = []
    projections: list[str] = []

    def read_sessions(session_ids, *, owner_id):
        reads.append(list(session_ids))
        return [(SimpleNamespace(id=sid, device_id="cinder", state=state[sid]), "7") for sid in session_ids]

    monkeypatch.setattr(live_catalog_timeline, "read_machine_stream_sessions", read_sessions)
    monkeypatch.setattr(
        live_catalog_timeline,
        "read_live_catalog_session",
        lambda *_a, **_k: pytest.fail("the stream must not read one session per wake"),
    )
    monkeypatch.setattr(live_catalog_timeline, "project_machine_session_delta", _fake_projection(projections))
    before = _pushes("machine_sessions")

    async def run():
        request = _Request()
        stream = _machine_stream(request)
        try:
            assert [frame["event"] for frame in await _frames_until(stream, 2)] == ["connected", "host_lifecycle"]
            # 75 wakes over 25 sessions, all queued before the stream reads:
            # three per session, the newest carrying the fanout to report.
            for round_index in range(3):
                for session_id in sessions:
                    bus.publish(
                        TOPIC_TIMELINE,
                        {"kind": "ingest", "session_id": session_id, "server_fanout_at_ms": 1000 + round_index},
                    )
            first = await _frames_until(stream, 25)
            # Unchanged sessions send nothing; one changed session sends one frame.
            for session_id in sessions:
                bus.publish(TOPIC_TIMELINE, {"kind": "runtime", "session_id": session_id})
            state[sessions[3]] = "thinking"
            second = await _frames_until(stream, 1)
            return first, second
        finally:
            request.disconnected = True
            await stream.aclose()

    first, second = asyncio.run(run())

    # The first burst: 75 wakes, ceil(25 / 20) reads. The second burst's
    # first batch holds the changed session (the stream closes after it).
    assert reads == [sessions[:20], sessions[20:], sessions[:20]]
    assert len(reads[:2]) == math.ceil(25 / 20)
    deltas = [json.loads(frame["data"]) for frame in first]
    assert [frame["event"] for frame in first] == ["session_delta"] * 25
    assert sorted(delta["session_id"] for delta in deltas) == sessions
    assert {delta["server_fanout_at_ms"] for delta in deltas} == {1002}  # the newest wake's fanout
    assert second[0]["event"] == "session_delta"
    changed = json.loads(second[0]["data"])
    assert (changed["session_id"], changed["state"], changed["fanout_kind"]) == (sessions[3], "thinking", "runtime")
    # One projection per session read, not one for the signature and another
    # for the frame: 25 for the first burst, then sessions 0-3 of the second
    # until the stream stopped at the changed one.
    assert projections == sessions + sessions[:4]
    # A frame is timed once the stream resumes after it; the last one never was.
    assert _pushes("machine_sessions") == before + 25


def test_catalog_calls_for_a_burst_are_bounded_by_sessions_not_wakes(monkeypatch):
    """Counted at the catalog gateway, so it holds for any stream implementation.

    Before: one ``session.shadow_state.read.v2`` per wake (75 here), each in
    series. After: one ``session.shadow_state.read.batch.v2`` per twenty
    distinct sessions.
    """

    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    sessions = sorted(str(uuid4()) for _ in range(25))
    calls: list[tuple[str, int]] = []

    def not_found(session_id):
        return {"session_id": session_id, "found": False, "heads": [], "legacy_facts": None}

    def single(session_id, *, owner_id, **_kwargs):
        calls.append(("session.shadow_state.read.v2", 1))
        return {"commit_seq": "5", "observed_at": "2026-11-29T00:00:00+00:00", **not_found(session_id)}

    def batch(session_ids, *, owner_id, **_kwargs):
        calls.append(("session.shadow_state.read.batch.v2", len(session_ids)))
        return {"commit_seq": "5", "observed_at": "2026-11-29T00:00:00+00:00", "sessions": [not_found(sid) for sid in session_ids]}

    monkeypatch.setattr(live_catalog_timeline, "shadow_session_state_snapshot", single)
    monkeypatch.setattr(live_catalog_timeline, "shadow_session_states_snapshot", batch)

    class DrainedRequest:
        """Disconnects once a read has happened and nothing is left queued."""

        async def is_disconnected(self) -> bool:
            queues = [sub.queue for sub in bus._topics[TOPIC_TIMELINE].subscribers]
            return bool(calls) and all(queue.empty() for queue in queues)

    async def run():
        stream = _machine_stream(DrainedRequest())
        frames = await _frames_until(stream, 2)
        for _ in range(3):
            for session_id in sessions:
                bus.publish(TOPIC_TIMELINE, {"kind": "ingest", "session_id": session_id})
        frames.extend([frame async for frame in stream])
        return frames

    frames = asyncio.run(run())

    assert [frame["event"] for frame in frames] == ["connected", "host_lifecycle"]
    assert calls == [("session.shadow_state.read.batch.v2", 20), ("session.shadow_state.read.batch.v2", 5)]


def test_a_failed_batch_read_keeps_its_sessions_owed_and_reads_them_on_the_retry_tick(monkeypatch):
    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    monkeypatch.setattr(live_catalog_timeline, "MACHINE_STREAM_RETRY_SECONDS", 0.01)
    sessions = sorted(str(uuid4()) for _ in range(3))
    reads: list[list[str]] = []

    def read_sessions(session_ids, *, owner_id):
        reads.append(list(session_ids))
        if len(reads) == 1:
            raise CatalogReadError("resource_exhausted", "catalog read lane is full")
        return [(SimpleNamespace(id=sid, device_id="cinder", state="idle"), "8") for sid in session_ids]

    monkeypatch.setattr(live_catalog_timeline, "read_machine_stream_sessions", read_sessions)
    monkeypatch.setattr(live_catalog_timeline, "project_machine_session_delta", _fake_projection([]))

    async def run():
        request = _Request()
        stream = _machine_stream(request)
        try:
            await _frames_until(stream, 2)
            for session_id in sessions:
                bus.publish(TOPIC_TIMELINE, {"kind": "ingest", "session_id": session_id})
            # No further wake arrives: only the retry tick can deliver these.
            return await _frames_until(stream, 3)
        finally:
            request.disconnected = True
            await stream.aclose()

    frames = asyncio.run(run())

    assert reads == [sessions, sessions]
    assert sorted(json.loads(frame["data"])["session_id"] for frame in frames) == sessions


def test_a_session_that_leaves_the_device_is_removed_and_one_bad_snapshot_spares_the_rest(monkeypatch):
    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    kept, moved, broken = sorted(str(uuid4()) for _ in range(3))
    device = {kept: "cinder", moved: "cinder", broken: "cinder"}
    reads = 0

    def read_sessions(session_ids, *, owner_id):
        nonlocal reads
        reads += 1
        return [
            None if reads > 1 and sid == broken else (SimpleNamespace(id=sid, device_id=device[sid], state="idle"), "9")
            for sid in session_ids
        ]

    monkeypatch.setattr(live_catalog_timeline, "read_machine_stream_sessions", read_sessions)
    monkeypatch.setattr(live_catalog_timeline, "project_machine_session_delta", _fake_projection([]))

    async def run():
        request = _Request()
        stream = _machine_stream(request, device_id="cinder")
        try:
            await _frames_until(stream, 2)
            for session_id in (kept, moved, broken):
                bus.publish(TOPIC_TIMELINE, {"kind": "ingest", "session_id": session_id})
            first = await _frames_until(stream, 3)
            device[moved] = "wisp"
            for session_id in (kept, moved, broken):
                bus.publish(TOPIC_TIMELINE, {"kind": "ingest", "session_id": session_id})
            second = await _frames_until(stream, 1)
            return first, second
        finally:
            request.disconnected = True
            await stream.aclose()

    first, second = asyncio.run(run())

    assert [frame["event"] for frame in first] == ["session_delta"] * 3
    assert [(frame["event"], json.loads(frame["data"])["session_id"]) for frame in second] == [("session_remove", moved)]


def test_the_machine_stream_still_sends_lifecycle_frames_from_inside_a_burst(monkeypatch):
    bus = SessionPubsub()
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: bus)
    session_id = str(uuid4())
    monkeypatch.setattr(
        live_catalog_timeline,
        "read_machine_stream_sessions",
        lambda session_ids, **_k: [(SimpleNamespace(id=sid, device_id="cinder", state="idle"), "1") for sid in session_ids],
    )
    monkeypatch.setattr(live_catalog_timeline, "project_machine_session_delta", _fake_projection([]))

    async def run():
        request = _Request()
        stream = _machine_stream(request)
        frames = await _frames_until(stream, 2)
        bus.publish(TOPIC_TIMELINE, {"kind": "ingest", "session_id": session_id})
        bus.publish(TOPIC_TIMELINE, {"kind": "runtime_lifecycle", "host_lifecycle": {"state": "draining"}, "drain_complete": True})
        frames.extend([frame async for frame in stream])
        return frames

    frames = asyncio.run(run())

    # The drain ends the stream; the lifecycle frame is not swallowed by the batch.
    assert [frame["event"] for frame in frames] == ["connected", "host_lifecycle", "host_lifecycle"]
    assert json.loads(frames[-1]["data"]) == {"state": "draining"}


# ---------------------------------------------------------------------------
# The read gateway's single attempt
# ---------------------------------------------------------------------------


def _gateway_calls(monkeypatch, error):
    calls: list[dict] = []

    def fake_call(_socket_path, method, *, params=None, timeout_seconds=None, deadline_mono_ns=None):
        calls.append({"method": method, "timeout_seconds": timeout_seconds, "deadline_mono_ns": deadline_mono_ns})
        raise error

    monkeypatch.setattr(read_gateway, "call_catalogd_sync", fake_call)
    monkeypatch.setattr(read_gateway, "catalogd_paths", lambda: ("/nonexistent/live.db", "/nonexistent/catalogd.sock"))
    return calls


def test_a_single_attempt_read_does_not_retry_a_busy_lane(monkeypatch):
    busy = CatalogRemoteError(SimpleNamespace(code="resource_exhausted", message="busy", retryable=True, retry_after_ms=5, details=None))
    calls = _gateway_calls(monkeypatch, busy)
    with pytest.raises(CatalogReadError):
        read_gateway.shadow_session_states_snapshot([str(uuid4())], owner_id=1, single_attempt=True)
    assert len(calls) == 1
    # The default read retries the same error inside its budget.
    calls.clear()
    with pytest.raises(CatalogReadError):
        read_gateway.shadow_session_states_snapshot([str(uuid4())], owner_id=1)
    assert len(calls) > 1


def test_a_single_attempt_read_makes_one_transport_attempt_within_the_attempt_budget(monkeypatch):
    import time

    calls = _gateway_calls(monkeypatch, CatalogUnavailable("down"))
    started = time.monotonic_ns()
    with pytest.raises(CatalogReadError):
        read_gateway.canonical_timeline_snapshot({}, owner_id=1, single_attempt=True)
    (call,) = calls
    _deadline_s, attempt_s = read_gateway._READ_BUDGETS["session.timeline.list.v2"]
    assert (call["deadline_mono_ns"] - started) / 1e9 <= attempt_s + 0.05


# ---------------------------------------------------------------------------
# Workspace stream
# ---------------------------------------------------------------------------


def test_a_burst_of_workspace_wakes_shares_one_commit_lookup():
    bus = SessionPubsub()
    session_id = uuid4()
    lookups: list[str] = []

    def lookup(sid, **_kwargs):
        lookups.append(str(sid))
        return SimpleNamespace(session_state=SimpleNamespace(transcript=SimpleNamespace(transcript_revision=41))), None, "42"

    async def run():
        request = _Request()
        stream = timeline_mod._live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            stream_epoch=bus.stream_epoch,
            owner_id=7,
        )
        try:
            # A fresh attachment (no cursor) sends its initial frame from inside the subscription.
            opening = await _frames_until(stream, 3)
            assert [frame["event"] for frame in opening] == ["connected", "host_lifecycle", "workspace_changed"]
            for kind in ("ingest", "title_update", "ingest", "read_update", "ingest"):
                bus.publish(topic_session(str(session_id)), {"kind": kind, "session_id": str(session_id)})
            return await _frames_until(stream, 5)
        finally:
            request.disconnected = True
            await stream.aclose()

    with patch.object(session_pubsub, "_bus", bus), patch.object(timeline_mod, "read_live_catalog_session", lookup):
        frames = asyncio.run(run())

    payloads = [json.loads(frame["data"]) for frame in frames]
    assert [frame["event"] for frame in frames] == ["workspace_changed"] * 5
    assert [payload["change_kind"] for payload in payloads] == ["ingest", "title_update", "ingest", "read_update", "ingest"]
    # Every wake keeps its own frame and resume cursor, in publish order.
    assert [int(frame["id"]) for frame in frames] == [1, 2, 3, 4, 5]
    assert all(payload["catalog_commit_seq"] == 42 and payload["transcript_revision"] == 41 for payload in payloads)
    assert len(lookups) == 1


def test_a_resume_cursor_whose_replay_cannot_fit_gets_a_replay_gap_and_stays_attached():
    """A replay larger than the subscriber queue used to start the subscription overflowed.

    The stream ended its response, the client resumed from the same cursor, and
    the two repeated without a frame (dogfood 2026-11-29 05:06: 61 responses).
    """

    bus = SessionPubsub(subscriber_queue_size=4)
    session_id = uuid4()
    topic = topic_session(str(session_id))
    for _ in range(10):
        bus.publish(topic, {"kind": "runtime", "session_id": str(session_id)})
    gap = bus.replay_gap(topic, since_seq=2, stream_epoch=bus.stream_epoch)
    assert gap is not None and gap.reason == "replay_exceeds_queue"
    assert bus.replay_gap(topic, since_seq=6, stream_epoch=bus.stream_epoch) is None  # four fit

    async def run():
        request = _Request()
        stream = timeline_mod._live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=True,
            last_event_id=2,
            stream_epoch=bus.stream_epoch,
        )
        try:
            frames = await _frames_until(stream, 4)  # connected, lifecycle, replay_gap, the fresh-attach frame
            live = asyncio.ensure_future(anext(stream))
            await asyncio.sleep(0.05)
            bus.publish(topic, {"kind": "runtime", "session_id": str(session_id)})
            frames.append(await asyncio.wait_for(live, timeout=5.0))
            return frames
        finally:
            request.disconnected = True
            await stream.aclose()

    with patch.object(session_pubsub, "_bus", bus):
        frames = asyncio.run(run())

    assert [frame["event"] for frame in frames] == ["connected", "host_lifecycle", "replay_gap", "workspace_changed", "workspace_changed"]
    assert json.loads(frames[2]["data"])["reason"] == "replay_exceeds_queue"
    assert frames[2]["id"] == "10"  # the client resumes from here, not from the cursor that could not fit
    assert frames[-1]["id"] == "11"
