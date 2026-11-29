from __future__ import annotations

import asyncio
import json
import os
from builtins import anext
from datetime import datetime
from datetime import timezone
from types import SimpleNamespace

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("AUTH_DISABLED", "1")

import zerg.routers.agents_sessions as agents_sessions
import zerg.services.live_catalog_timeline as live_catalog_timeline
import zerg.services.runtime_admission as runtime_admission_module
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.live_catalog_timeline import project_machine_session_delta
from zerg.services.session_state_contract import SessionStateFacts


class _Request:
    async def is_disconnected(self) -> bool:
        return True


def test_machine_session_stream_uses_commit_driven_catalog_projection(monkeypatch):
    captured = {}

    async def fake_stream(request, *, params, skip_initial_replay, owner_id):
        captured["request"] = request
        captured["params"] = params
        captured["skip_initial_replay"] = skip_initial_replay
        captured["owner_id"] = owner_id
        yield {"event": "connected", "data": "{}"}

    monkeypatch.setattr(agents_sessions, "stream_live_catalog_machine_sessions", fake_stream)
    request = _Request()

    response = asyncio.run(
        agents_sessions.stream_agent_sessions(
            request,
            device_id="cinder",
            days_back=7,
            limit=8,
            skip_initial_replay=False,
            _auth=SimpleNamespace(owner_id=1),
            _single=None,
        )
    )

    assert response.headers["x-limit-cap"] == "100"
    event = asyncio.run(anext(response.body_iterator))
    assert event["event"] == "connected"
    assert captured["request"] is request
    assert captured["params"].device_id == "cinder"
    assert captured["params"].limit == 8
    assert captured["skip_initial_replay"] is False
    assert captured["owner_id"] == 1


def test_machine_session_stream_connected_frame_includes_runtime_and_host_lifecycle(monkeypatch):
    lifecycle = {
        "type": "host.lifecycle",
        "state": "serving",
        "runtime_epoch": "runtime-test",
        "attempt_id": None,
        "phase": None,
        "expected_back_by": None,
        "deadline": None,
        "cutoff": None,
    }
    runtime = SimpleNamespace(runtime_epoch="runtime-test", admission="open", host_lifecycle=lambda: lifecycle)
    monkeypatch.setattr(runtime_admission_module, "runtime_admission", lambda: runtime)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_machine_sessions(
            _Request(),
            params=None,
            skip_initial_replay=True,
            owner_id=1,
        )
        connected = await anext(stream)
        host_lifecycle = await anext(stream)
        await stream.aclose()
        return connected, host_lifecycle

    connected, host_lifecycle = asyncio.run(collect())
    connected_data = json.loads(connected["data"])
    assert connected["event"] == "connected"
    assert connected_data["runtime_epoch"] == "runtime-test"
    assert connected_data["admission"] == "open"
    assert host_lifecycle == {"event": "host_lifecycle", "data": json.dumps(lifecycle)}


def test_machine_session_delta_is_small_and_contains_no_browser_card_copies():
    session = SimpleNamespace(
        id="633a0114-de2d-4b3d-b1b9-dfa7f314e300",
        device_id="cinder",
        timeline_title="why is the opencode stuck on naming session",
        title_state="ready",
        title_source="prompt",
        runtime_phase="thinking",
        display_phase="Thinking",
        last_activity_at=datetime(2026, 7, 14, 5, 0, tzinfo=timezone.utc),
        runtime_version=42,
    )

    payload = project_machine_session_delta(session, commit_seq="91")
    encoded = json.dumps(payload, separators=(",", ":")).encode()

    assert len(encoded) <= 512
    assert payload["session_id"] == session.id
    assert payload["source"] == "runtime_host"
    assert "head" not in payload
    assert "detail" not in payload
    assert "root" not in payload


def test_canonical_machine_session_delta_carries_server_presentation_and_action_state():
    state = SessionStateFacts.model_validate(
        {
            "mode": "helm",
            "disposition": {"state": "open"},
            "run": {"id": "run-1", "lifecycle": "running"},
            "activity": {"state": "unknown", "raw_kind": "quiet"},
            "control": {
                "ownership": "owned",
                "connection": "connected",
                "actions": {
                    "send_input": {"state": "available"},
                    "interrupt": {"state": "available"},
                    "terminate": {"state": "available"},
                    "reattach": {"state": "unavailable", "reason": "already_attached"},
                    "resume": {"state": "unavailable", "reason": "unsupported"},
                },
            },
            "transcript": {"convergence": "current"},
            "host": {"state": "online"},
            "presentation": {
                "primary": {"key": "activity_unknown", "label": "Activity unknown", "tone": "unknown"},
                "access": {"key": "live_control", "label": "Live control", "tone": "control"},
            },
            "commit_seq": 91,
        }
    )
    session = SimpleNamespace(
        id="633a0114-de2d-4b3d-b1b9-dfa7f314e300",
        device_id="cinder",
        provider="claude",
        project="zerg",
        git_branch="main",
        timeline_title="Investigate state",
        title_state="ready",
        title_source="ai",
        runtime_phase="quiet",
        display_phase="Idle",
        last_activity_at=datetime(2026, 7, 14, 5, 0, tzinfo=timezone.utc),
        runtime_version=91,
        session_state=state,
    )

    payload = project_machine_session_delta(session, commit_seq=91, canonical=True)
    encoded = json.dumps(payload, separators=(",", ":")).encode()

    assert len(encoded) <= 2_048
    assert payload["authority"] == "runtime_host"
    # A desktop draws rows from every machine on the account; a row from
    # another machine has no local engine row to supply its identity.
    assert payload["device_id"] == "cinder"
    assert payload["provider"] == "claude"
    assert payload["project"] == "zerg"
    assert payload["git_branch"] == "main"
    assert payload["run"] == {"id": "run-1", "lifecycle": "running"}
    assert payload["presentation"]["primary"]["key"] == "activity_unknown"
    # The menu bar draws the served attention axis; it must not rebuild it.
    assert payload["presentation"]["signal"] == {"state": "unknown", "valid_until": None}
    assert payload["presentation"]["access"]["key"] == "live_control"
    assert payload["control"]["actions"]["terminate"]["state"] == "available"
    assert payload["activity"]["state"] == "unknown"
    assert payload["commit_seq"] == "91"
    assert "head" not in payload and "detail" not in payload and "root" not in payload


def test_canonical_machine_stream_initial_replay_preserves_commit_coordinate(monkeypatch):
    state = SessionStateFacts.model_validate(
        {
            "mode": "helm",
            "disposition": {"state": "open"},
            "activity": {"state": "unknown"},
            "control": {
                "ownership": "owned",
                "connection": "unknown",
                "actions": {
                    "send_input": {"state": "unknown", "reason": "control_freshness_unknown"},
                    "interrupt": {"state": "unknown", "reason": "control_freshness_unknown"},
                    "terminate": {"state": "unknown", "reason": "control_freshness_unknown"},
                    "reattach": {"state": "unavailable", "reason": "not_granted"},
                    "resume": {"state": "unavailable", "reason": "not_granted"},
                },
            },
            "transcript": {"convergence": "unknown"},
            "host": {"state": "unknown"},
            "presentation": {
                "primary": {"key": "activity_unknown", "label": "Activity unknown", "tone": "quiet"},
                "access": {"key": "control_unknown", "label": "Control unknown", "tone": "inactive"},
            },
            "commit_seq": 91,
        }
    )
    session = SimpleNamespace(
        id="633a0114-de2d-4b3d-b1b9-dfa7f314e300",
        device_id="cinder",
        timeline_title="Investigate state",
        title_state="ready",
        title_source="ai",
        runtime_phase=None,
        display_phase="Activity unknown",
        last_activity_at=datetime(2026, 7, 14, 5, 0, tzinfo=timezone.utc),
        runtime_version=91,
        session_state=state,
    )
    monkeypatch.setattr(
        live_catalog_timeline,
        "list_live_catalog_timeline",
        lambda **_kwargs: SimpleNamespace(sessions=[SimpleNamespace(head=session)]),
    )

    async def read_initial_events():
        stream = live_catalog_timeline.stream_live_catalog_machine_sessions(
            _Request(),
            params=SimpleNamespace(device_id=None),
            skip_initial_replay=False,
            owner_id=1,
        )
        return await anext(stream), await anext(stream), await anext(stream)

    connected, lifecycle, delta = asyncio.run(read_initial_events())
    assert connected["event"] == "connected"
    assert lifecycle["event"] == "host_lifecycle"
    assert delta["event"] == "session_delta"
    assert json.loads(delta["data"])["commit_seq"] == "91"


def test_machine_stream_survives_transient_catalog_saturation(monkeypatch):
    session_id = "633a0114-de2d-4b3d-b1b9-dfa7f314e300"

    class Request:
        async def is_disconnected(self):
            return False

    class Subscription:
        def __init__(self):
            self.messages = [
                SimpleNamespace(payload={"session_id": session_id}),
                SimpleNamespace(payload={"session_id": session_id}),
            ]

        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        def drain_nowait_messages(self):
            return []

        async def next_message(self, *, timeout):
            timeouts.append(timeout)
            return self.messages.pop(0)

    class Bus:
        stream_epoch = "epoch-1"

        def peek_latest_seq(self, _topic):
            return 0

        def subscribe(self, _topic, *, since_seq):
            assert since_seq == 0
            return Subscription()

    calls = 0
    timeouts: list[float] = []

    def list_snapshot(*, params, owner_id, session_ids=None, single_attempt=False):
        nonlocal calls
        calls += 1
        assert session_ids == [session_id]
        assert single_attempt is True
        if calls == 1:
            raise CatalogReadError("resource_exhausted", "catalog read lane is full")
        head = SimpleNamespace(id=session_id, device_id="cinder", session_state=SimpleNamespace(commit_seq=92))
        return SimpleNamespace(sessions=[SimpleNamespace(thread_id=session_id, head=head)])

    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)
    monkeypatch.setattr(
        live_catalog_timeline,
        "project_machine_session_delta",
        lambda session, **_kwargs: {
            "session_id": session.id,
            "device_id": session.device_id,
            "source": "runtime_host",
        },
    )

    async def read_events():
        stream = live_catalog_timeline.stream_live_catalog_machine_sessions(
            Request(),
            params=SimpleNamespace(device_id="cinder"),
            skip_initial_replay=True,
            owner_id=1,
        )
        try:
            return await anext(stream), await anext(stream), await anext(stream)
        finally:
            await stream.aclose()

    connected, lifecycle, delta = asyncio.run(read_events())

    assert connected["event"] == "connected"
    assert lifecycle["event"] == "host_lifecycle"
    assert delta["event"] == "session_delta"
    assert json.loads(delta["data"])["session_id"] == session_id
    assert calls == 2
    # Quiet until the first wake; after the failed read the session is owed,
    # so the stream waits only the retry tick before reading it again.
    assert timeouts == [30.0, live_catalog_timeline.MACHINE_STREAM_RETRY_SECONDS]


def test_machine_stream_retries_initial_replay_when_catalog_is_unavailable(monkeypatch):
    session_id = "633a0114-de2d-4b3d-b1b9-dfa7f314e300"
    session = SimpleNamespace(
        id=session_id,
        device_id="cinder",
        session_state=SimpleNamespace(commit_seq=93),
    )
    calls = 0
    sleeps = []

    class Request:
        async def is_disconnected(self):
            return False

    def list_snapshot(**_kwargs):
        nonlocal calls
        calls += 1
        if calls == 1:
            raise CatalogReadError("catalog_unavailable", "The live catalog is temporarily unavailable.")
        return SimpleNamespace(sessions=[SimpleNamespace(head=session)])

    async def fake_sleep(seconds):
        sleeps.append(seconds)

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)
    monkeypatch.setattr(live_catalog_timeline.asyncio, "sleep", fake_sleep)
    monkeypatch.setattr(
        live_catalog_timeline,
        "project_machine_session_delta",
        lambda projected, **_kwargs: {
            "session_id": projected.id,
            "device_id": projected.device_id,
            "source": "runtime_host",
        },
    )

    async def read_events():
        stream = live_catalog_timeline.stream_live_catalog_machine_sessions(
            Request(),
            params=SimpleNamespace(device_id="cinder"),
            skip_initial_replay=False,
            owner_id=1,
        )
        try:
            return await anext(stream), await anext(stream), await anext(stream)
        finally:
            await stream.aclose()

    connected, lifecycle, delta = asyncio.run(read_events())

    assert connected["event"] == "connected"
    assert lifecycle["event"] == "host_lifecycle"
    assert delta["event"] == "session_delta"
    assert json.loads(delta["data"])["session_id"] == session_id
    assert calls == 2
    assert sleeps == [1.0]
