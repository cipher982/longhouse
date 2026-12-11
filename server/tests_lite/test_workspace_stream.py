"""Tests for the per-session workspace SSE stream."""

from __future__ import annotations

import asyncio
import json
import os
from datetime import datetime
from datetime import timezone
from unittest.mock import patch
from uuid import uuid4

from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())
os.environ.setdefault("JWT_SECRET", "test-jwt-secret-1234")
os.environ.setdefault("INTERNAL_API_SECRET", "test-internal-secret-1234")

import zerg.dependencies.auth as _auth_deps  # noqa: F401 — triggers settings init
import zerg.routers.timeline as timeline_mod
from tests_lite.live_catalog_harness import live_catalog as live_catalog
from tests_lite.live_catalog_harness import live_catalog_client as live_catalog_client
from zerg.database import Base
from zerg.database import initialize_live_database
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.models.agents import AgentEvent
from zerg.models.agents import AgentSession
from zerg.models.agents import SessionLivePreview
from zerg.models.agents import SessionObservation
from zerg.services.session_pause_requests import upsert_pause_request
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_runtime import ingest_runtime_events
from zerg.services.session_workspace_revision import load_session_workspace_revision


async def _noop_coro() -> None:
    """No-op replacement for wait helpers in tests."""


def _make_db(tmp_path, name="workspace_stream.db"):
    db_path = tmp_path / name
    engine = make_engine(f"sqlite:///{db_path}")
    Base.metadata.create_all(bind=engine)
    initialize_live_database(engine)
    return make_sessionmaker(engine)


class _DisconnectAfterNCycles:
    def __init__(self, n: int) -> None:
        self._checks = 0
        self._n = n

    async def is_disconnected(self) -> bool:
        self._checks += 1
        return self._checks > self._n


def _collect_stream_events(events: list[dict]) -> dict[str, list[dict]]:
    """Group SSE events by type."""
    result: dict[str, list[dict]] = {}
    for event in events:
        name = event["event"]
        result.setdefault(name, []).append(json.loads(event["data"]))
    return result


def _current_workspace_fingerprint(sf, session_id) -> str:
    with sf() as db:
        revision = load_session_workspace_revision(db, session_id)
        assert revision is not None
        return revision.fingerprint


async def _run_stream(
    sf,
    session_id,
    *,
    cycles: int = 2,
    skip_initial: bool = False,
    last_event_id: int | None = None,
    known_workspace_fingerprint: str | None = None,
    stream_epoch: str | None = None,
) -> list[dict]:
    request = _DisconnectAfterNCycles(cycles)
    events: list[dict] = []
    async for event in timeline_mod._session_workspace_stream(
        request,
        session_factory=sf,
        session_id=session_id,
        skip_initial=skip_initial,
        last_event_id=last_event_id,
        known_workspace_fingerprint=known_workspace_fingerprint,
        stream_epoch=stream_epoch,
    ):
        events.append(event)
    return events


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_emits_connected_and_changed(tmp_path):
    """Stream should emit connected + workspace_changed on first cycle."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    events = asyncio.run(_run_stream(sf, session_id))
    grouped = _collect_stream_events(events)

    assert "connected" in grouped, "Should emit connected event"
    assert "workspace_changed" in grouped, "Should emit workspace_changed event"

    changed = grouped["workspace_changed"][0]
    assert changed["session_id"] == str(session_id)
    assert "latest_event_id" in changed
    assert "thread_session_count" in changed


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_skips_when_unchanged(tmp_path):
    """Stream should not re-emit workspace_changed when signature is stable."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    events = asyncio.run(_run_stream(sf, session_id, cycles=4))
    grouped = _collect_stream_events(events)

    assert len(grouped.get("workspace_changed", [])) == 1, "Should only emit once when unchanged"


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_live_catalog_workspace_stream_does_not_skip_unverified_initial_snapshot():
    """Fresh live-catalog attaches must reconcile before waiting for a wake."""
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    session_id = uuid4()

    async def _run():
        events: list[dict] = []
        async for event in timeline_mod._live_catalog_workspace_stream(
            _DisconnectAfterNCycles(2),
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            known_workspace_fingerprint="snapshot-before-attach",
        ):
            events.append(event)
        return events

    grouped = _collect_stream_events(asyncio.run(_run()))

    assert len(grouped.get("workspace_changed", [])) == 1
    assert grouped["workspace_changed"][0]["session_id"] == str(session_id)
    assert grouped["workspace_changed"][0]["pubsub_seq"] == 0
    connected = grouped["connected"][0]
    assert connected["runtime_epoch"]
    assert connected["admission"] in {"open", "pending", "draining"}
    assert grouped["host_lifecycle"][0]["type"] == "host.lifecycle"


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_detects_new_event(tmp_path):
    """Stream should emit workspace_changed when new events are ingested."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    class _MutateAfterFirstCycle:
        def __init__(self):
            self._checks = 0

        async def is_disconnected(self) -> bool:
            self._checks += 1
            # After first full cycle (check 2), inject an event
            if self._checks == 2:
                with sf() as db:
                    event = AgentEvent(
                        session_id=str(session_id),
                        role="user",
                        content_text="Hello",
                        timestamp=now,
                    )
                    db.add(event)
                    db.commit()
            return self._checks > 3

    async def _run():
        request = _MutateAfterFirstCycle()
        events: list[dict] = []
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=False,
        ):
            events.append(event)
        return events

    events = asyncio.run(_run())
    grouped = _collect_stream_events(events)

    assert len(grouped.get("workspace_changed", [])) == 2, (
        f"Expected 2 workspace_changed events, got {len(grouped.get('workspace_changed', []))}"
    )


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_detects_live_preview_projection_update(tmp_path):
    """Pure live preview updates should advance the detail stream signature."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="codex",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=0,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    class _MutatePreview:
        def __init__(self):
            self._checks = 0

        async def is_disconnected(self) -> bool:
            self._checks += 1
            if self._checks == 2:
                with sf() as db:
                    db.add(
                        SessionLivePreview(
                            session_id=session_id,
                            thread_id="thread-1",
                            turn_key=f"codex_bridge_live:{session_id}:thread-1:turn-1",
                            seq=1,
                            preview_text="hello live",
                            provisional_cursor=f"codex_bridge_live:{session_id}:thread-1:turn-1:1",
                            provisional_complete=0,
                            event_origin="live_provisional",
                            preview_observed_at=now,
                            preview_updated_at=now,
                            source="codex_bridge_live",
                            last_observation_id=f"runtime:codex_bridge_live:preview:{session_id}:1",
                        )
                    )
                    db.commit()
            return self._checks > 3

    async def _run():
        request = _MutatePreview()
        events: list[dict] = []
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=False,
        ):
            events.append(event)
        return events

    events = asyncio.run(_run())
    grouped = _collect_stream_events(events)

    assert len(grouped.get("workspace_changed", [])) == 2
    preview_changed = grouped["workspace_changed"][1]
    assert preview_changed["latest_event_id"] == -1
    assert preview_changed["transcript_preview"]["text"] == "hello live"
    assert preview_changed["transcript_preview"]["event_origin"] == "live_provisional"


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_detects_pause_request_update(tmp_path):
    """Pending pause requests are viewport state and must wake session detail."""
    sf = _make_db(tmp_path, name="workspace_stream_pause_request.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=0,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    class _MutatePauseRequest:
        def __init__(self):
            self._checks = 0

        async def is_disconnected(self) -> bool:
            self._checks += 1
            if self._checks == 2:
                with sf() as db:
                    upsert_pause_request(
                        db,
                        session_id=session_id,
                        runtime_key="claude:session-1",
                        provider="claude",
                        request_key="claude:session-1:question-1",
                        provider_request_id="question-1",
                        title="Approval",
                        request_payload={"questions": [{"id": "approval", "question": "Proceed?"}]},
                        can_respond=True,
                        occurred_at=now,
                    )
                    db.commit()
            return self._checks > 3

    async def _run():
        request = _MutatePauseRequest()
        events: list[dict] = []
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=False,
        ):
            events.append(event)
        return events

    events = asyncio.run(_run())
    grouped = _collect_stream_events(events)

    assert len(grouped.get("workspace_changed", [])) == 2


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_detects_presence_change(tmp_path):
    """Stream should detect presence mutations."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    class _MutatePresence:
        def __init__(self):
            self._checks = 0

        async def is_disconnected(self) -> bool:
            self._checks += 1
            if self._checks == 2:
                with sf() as db:
                    ingest_runtime_events(
                        db,
                        [
                            RuntimeEventIngest(
                                runtime_key=f"claude:{session_id}",
                                session_id=session_id,
                                provider="claude",
                                source="test_runtime",
                                kind="phase_signal",
                                phase="thinking",
                                occurred_at=now,
                                dedupe_key=f"workspace-stream:{session_id}:thinking",
                            )
                        ],
                    )
                    db.commit()
            return self._checks > 3

    async def _run():
        request = _MutatePresence()
        events: list[dict] = []
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=False,
        ):
            events.append(event)
        return events

    events = asyncio.run(_run())
    grouped = _collect_stream_events(events)

    assert len(grouped.get("workspace_changed", [])) == 2


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_missing_session(tmp_path):
    """Stream should emit error for nonexistent session."""
    sf = _make_db(tmp_path)
    fake_id = uuid4()

    events = asyncio.run(_run_stream(sf, fake_id))
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert "error" in grouped
    assert grouped["error"][0]["error"] == "session_not_found"


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_emits_pubsub_seq_and_id(tmp_path):
    """workspace_changed frame should carry pubsub_seq in data and SSE id."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_seq.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    # Test that consumed_seq drives the SSE id: frame. We can't easily inject
    # wakes in this harness (test mocks _wait_for_session_change to noop), so
    # the initial snapshot emits with pubsub_seq=0. End-to-end seq-after-wake
    # behavior is covered by the SessionPubsub unit tests.
    bus = get_pubsub()
    bus.publish(topic_session(str(session_id)), {"kind": "test", "n": 1})
    events = asyncio.run(_run_stream(sf, session_id, cycles=2))
    grouped = _collect_stream_events(events)
    assert "workspace_changed" in grouped
    changed = grouped["workspace_changed"][0]
    assert changed.get("pubsub_seq") == 0
    changed_events = [e for e in events if e["event"] == "workspace_changed"]
    assert changed_events[0].get("id") is None


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_emits_replay_gap_for_unavailable_cursor(tmp_path):
    """Old process-local pubsub cursors must be explicit, not silently ignored."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_replay_gap.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    events = asyncio.run(_run_stream(sf, session_id, cycles=2, last_event_id=777, stream_epoch=get_pubsub().stream_epoch))
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert "replay_gap" in grouped
    gap = grouped["replay_gap"][0]
    assert gap["session_id"] == str(session_id)
    assert gap["requested_seq"] == 777
    assert gap["earliest_seq"] is None
    assert gap["latest_seq"] == 0
    assert gap["reason"] == "buffer_unavailable"


def test_workspace_stream_wake_includes_fanout_metadata(tmp_path):
    """Real pubsub wake should carry the shared downlink timing fields."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_wake.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    async def _run():
        request = _DisconnectAfterNCycles(4)
        events: list[dict] = []

        async def mutate_and_publish():
            await asyncio.sleep(0.01)
            with sf() as db:
                event = AgentEvent(
                    session_id=str(session_id),
                    role="assistant",
                    content_text="Hello from the shared downlink",
                    timestamp=now,
                )
                db.add(event)
                db.commit()
                db.refresh(event)

                get_pubsub().publish(
                    topic_session(str(session_id)),
                    {
                        "kind": "ingest",
                        "session_id": str(session_id),
                        "latest_event_id": event.id,
                        "server_fanout_at_ms": 1_779_220_000_150,
                        "ship_trace_id": "trace-1",
                    },
                )

        publish_task = asyncio.create_task(mutate_and_publish())
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=True,
            known_workspace_fingerprint=_current_workspace_fingerprint(sf, session_id),
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        await publish_task
        return events

    events = asyncio.run(_run())
    changed_events = [event for event in events if event["event"] == "workspace_changed"]

    assert len(changed_events) == 1
    assert changed_events[0]["id"] == "1"
    changed = json.loads(changed_events[0]["data"])
    assert changed["change_kind"] == "ingest"
    assert changed["latest_event_id"] > 0
    assert changed["pubsub_seq"] == 1
    assert changed["server_fanout_at_ms"] == 1_779_220_000_150
    assert changed["transcript_preview"]["text"] == "Hello from the shared downlink"
    assert changed["transcript_preview"]["event_origin"] == "durable"
    assert changed["transcript_preview"]["is_provisional"] is False


def test_workspace_stream_title_update_wakes_on_anchor_title_change(tmp_path):
    """Title-only writes should wake the focused detail stream."""
    from zerg.services.session_pubsub import publish_session_title_update
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_title_update.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    async def _run():
        events: list[dict] = []

        async def mutate_and_publish():
            await asyncio.sleep(0.01)
            with sf() as db:
                refreshed = db.query(AgentSession).filter(AgentSession.id == session_id).one()
                refreshed.anchor_title = "Realtime Title Update"
                db.commit()
            publish_session_title_update(
                session_id=str(session_id),
                provider="claude",
                source="initial_title",
            )

        publish_task = asyncio.create_task(mutate_and_publish())
        async for event in timeline_mod._session_workspace_stream(
            _DisconnectAfterNCycles(4),
            session_factory=sf,
            session_id=session_id,
            skip_initial=True,
            known_workspace_fingerprint=_current_workspace_fingerprint(sf, session_id),
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        await publish_task
        return events

    events = asyncio.run(_run())
    changed_events = [event for event in events if event["event"] == "workspace_changed"]

    assert len(changed_events) == 1
    assert changed_events[0]["id"] == "1"
    changed = json.loads(changed_events[0]["data"])
    assert changed["change_kind"] == "title_update"
    assert changed["session_id"] == str(session_id)
    assert changed["pubsub_seq"] == 1
    assert changed["transcript_preview"] is None


def test_workspace_stream_does_not_preview_durable_tool_call(tmp_path):
    """Tool-call ledger updates should wake clients without masquerading as answer text."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_tool_call_preview.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=0,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    async def _run():
        request = _DisconnectAfterNCycles(4)
        events: list[dict] = []

        async def mutate_and_publish():
            await asyncio.sleep(0.01)
            with sf() as db:
                event = AgentEvent(
                    session_id=str(session_id),
                    role="assistant",
                    tool_name="Bash",
                    content_text="tool preamble",
                    timestamp=now,
                )
                db.add(event)
                db.commit()
                db.refresh(event)

                get_pubsub().publish(
                    topic_session(str(session_id)),
                    {
                        "kind": "ingest",
                        "session_id": str(session_id),
                        "latest_event_id": event.id,
                    },
                )

        publish_task = asyncio.create_task(mutate_and_publish())
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=True,
            known_workspace_fingerprint=_current_workspace_fingerprint(sf, session_id),
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        await publish_task
        return events

    events = asyncio.run(_run())
    changed_events = [event for event in events if event["event"] == "workspace_changed"]

    assert len(changed_events) == 1
    changed = json.loads(changed_events[0]["data"])
    assert changed["latest_event_id"] > 0
    assert changed["transcript_preview"] is None


def test_workspace_stream_can_emit_live_preview_before_db_signature_changes(tmp_path):
    """Live preview wakes should paint even before the durable observation commit."""
    from zerg.services.session_pubsub import publish_session_transcript_preview_update
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    sf = _make_db(tmp_path, name="workspace_stream_precommit_preview.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="codex",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=0,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    async def _run():
        request = _DisconnectAfterNCycles(8)
        events: list[dict] = []

        async def publish_preview():
            await asyncio.sleep(0.01)
            publish_session_transcript_preview_update(
                session_id=str(session_id),
                provider="codex",
                source="codex_bridge_live",
                transcript_preview={
                    "event_id": 3,
                    "text": "hello before sqlite",
                    "event_origin": "live_provisional",
                    "timestamp": now.isoformat().replace("+00:00", "Z"),
                    "is_provisional": True,
                    "is_complete": False,
                    "content_cursor": f"codex_bridge_live:{session_id}:thread-1:turn-1:3",
                    "is_stale": False,
                    "stale_reason": None,
                },
            )

        publish_task = asyncio.create_task(publish_preview())
        async for event in timeline_mod._session_workspace_stream(
            request,
            session_factory=sf,
            session_id=session_id,
            skip_initial=True,
            known_workspace_fingerprint=_current_workspace_fingerprint(sf, session_id),
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        await publish_task
        return events

    events = asyncio.run(_run())
    changed_events = [event for event in events if event["event"] == "workspace_changed"]

    assert len(changed_events) == 1
    changed = json.loads(changed_events[0]["data"])
    assert changed["pubsub_seq"] == 1
    assert changed["latest_event_id"] == -3
    assert changed["latest_event_emitted_at_ms"] == int(now.timestamp() * 1000)
    assert changed["transcript_preview"]["text"] == "hello before sqlite"
    assert changed["transcript_preview"]["event_origin"] == "live_provisional"

    with sf() as db:
        assert db.query(SessionObservation).filter(SessionObservation.session_id == session_id).count() == 0


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_skip_initial(tmp_path):
    """skip_initial=True without a known fingerprint emits an initial change."""
    sf = _make_db(tmp_path)
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    events = asyncio.run(_run_stream(sf, session_id, cycles=3, skip_initial=True))
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert len(grouped.get("workspace_changed", [])) >= 1


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_known_fingerprint_match_suppresses_initial_emit(tmp_path):
    """A fresh rendered snapshot can attach without an initial invalidation."""
    sf = _make_db(tmp_path, name="workspace_stream_known_match.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id
        revision = load_session_workspace_revision(db, session_id)
        assert revision is not None
        known_fingerprint = revision.fingerprint

    events = asyncio.run(
        _run_stream(
            sf,
            session_id,
            cycles=3,
            skip_initial=True,
            known_workspace_fingerprint=known_fingerprint,
        )
    )
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert grouped.get("workspace_changed", []) == []


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_known_fingerprint_mismatch_ignores_skip_initial(tmp_path):
    """A stale rendered snapshot gets an immediate durable invalidation."""
    sf = _make_db(tmp_path, name="workspace_stream_known_mismatch.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id

    events = asyncio.run(
        _run_stream(
            sf,
            session_id,
            cycles=2,
            skip_initial=True,
            known_workspace_fingerprint="sha256:stale",
        )
    )
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert len(grouped.get("workspace_changed", [])) == 1


@patch.object(timeline_mod, "_wait_for_session_change", lambda _sub: _noop_coro())
def test_workspace_stream_known_fingerprint_catches_snapshot_to_attach_race(tmp_path):
    """Changes committed after REST render but before SSE attach must wake immediately."""
    sf = _make_db(tmp_path, name="workspace_stream_known_race.db")
    now = datetime.now(timezone.utc)

    with sf() as db:
        session = AgentSession(
            provider="claude",
            environment="production",
            project="test",
            started_at=now,
            user_messages=1,
            assistant_messages=1,
        )
        db.add(session)
        db.commit()
        db.refresh(session)
        session_id = session.id
        revision = load_session_workspace_revision(db, session_id)
        assert revision is not None
        stale_fingerprint = revision.fingerprint

        upsert_pause_request(
            db,
            session_id=session_id,
            runtime_key="claude:session-1",
            provider="claude",
            request_key="claude:session-1:question-1",
            provider_request_id="question-1",
            title="Approval",
            request_payload={"questions": [{"id": "approval", "question": "Proceed?"}]},
            can_respond=True,
            occurred_at=now,
        )
        db.commit()

    events = asyncio.run(
        _run_stream(
            sf,
            session_id,
            cycles=2,
            skip_initial=True,
            known_workspace_fingerprint=stale_fingerprint,
        )
    )
    grouped = _collect_stream_events(events)

    assert "connected" in grouped
    assert len(grouped.get("workspace_changed", [])) == 1


def test_codex_live_preview_round_trip_post_to_sse(live_catalog, live_catalog_client):  # noqa: F811
    """End-to-end: POST /agents/runtime/events/batch -> SSE workspace_changed.

    The earlier tests cover the two halves separately (handler->pubsub and
    pubsub->SSE). This one exercises the seam: a real request hitting the route
    publishes a preview that the SSE generator must surface with the same
    cursor and text the bridge posted.

    Both ends are the production ones. The route reaches catalogd to apply the
    runtime observation, so it needs a live catalog behind it, and the stream
    the browser is served is ``_live_catalog_workspace_stream``. Posting first
    and attaching with ``last_event_id=0`` replays the frame off the bus, which
    is what a browser reconnecting mid-turn does.
    """
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    owner_id = live_catalog.create_user("owner@workspace-stream.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id = uuid4()
    now = datetime.now(timezone.utc)

    payload = {
        "events": [
            {
                "runtime_key": f"codex:{session_id}",
                "session_id": str(session_id),
                "provider": "codex",
                "device_id": "cinder",
                "source": "codex_bridge_live",
                "kind": "progress_signal",
                "occurred_at": now.isoformat(),
                "dedupe_key": f"bridge:live:{session_id}:thread-1:turn-1:7",
                "payload": {
                    "progress_kind": "bridge_live_transcript_delta",
                    "managed_transport": "codex_app_server",
                    "thread_id": "thread-1",
                    "turn_id": "turn-1",
                    "seq": 7,
                    "method": "item/agentMessage/delta",
                    "delta": "g",
                    "live_text": "round trip working",
                    "turn_completed": False,
                },
            }
        ]
    }

    response = live_catalog_client.post(
        "/agents/runtime/events/batch",
        json=payload,
        headers={"X-Agents-Token": token},
    )
    assert response.status_code == 200, response.text

    async def _run():
        request = _DisconnectAfterNCycles(8)
        events: list[dict] = []
        async for event in timeline_mod._live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=True,
            last_event_id=0,
            owner_id=owner_id,
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        return events

    events = asyncio.run(_run())

    changed_events = [event for event in events if event["event"] == "workspace_changed"]
    assert len(changed_events) == 1
    changed = json.loads(changed_events[0]["data"])
    preview = changed["transcript_preview"]
    assert preview["text"] == "round trip working"
    assert preview["event_origin"] == "live_provisional"
    assert preview["is_provisional"] is True
    assert preview["content_cursor"] == f"codex_bridge_live:{session_id}:thread-1:turn-1:7"
    assert changed["latest_event_id"] == -7


def test_live_catalog_workspace_event_matches_ios_required_contract():
    """Production live-catalog SSE must decode before durable transcript shipping."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    session_id = uuid4()
    timestamp = datetime.now(timezone.utc).isoformat()
    get_pubsub().publish(
        topic_session(str(session_id)),
        {
            "kind": "transcript_preview",
            "server_fanout_at_ms": 1234,
            "catalog_commit_seq": "41",
            "transcript_preview": {
                "event_id": 7,
                "text": "visible before durability",
                "role": "assistant",
                "tool_name": None,
                "tool_input_json": None,
                "tool_output_text": None,
                "tool_call_id": None,
                "tool_call_state": None,
                "event_origin": "live_provisional",
                "timestamp": timestamp,
                "is_provisional": True,
                "is_complete": False,
                "content_cursor": "console:turn:7",
                "is_stale": False,
                "stale_reason": None,
            },
        },
    )

    async def _run():
        request = _DisconnectAfterNCycles(2)
        events = []
        async for event in timeline_mod._live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=True,
            last_event_id=0,
        ):
            events.append(event)
            if event.get("event") == "workspace_changed":
                break
        return events

    events = asyncio.run(_run())
    changed = json.loads(next(event["data"] for event in events if event["event"] == "workspace_changed"))
    assert changed["change_kind"] == "transcript_preview"
    assert changed["latest_event_id"] == -7
    assert changed["catalog_commit_seq"] == 41
    assert changed["transcript_preview"]["text"] == "visible before durability"
    # Required, non-optional fields in SessionWorkspaceStream.WorkspaceChanged.
    assert isinstance(changed["session_id"], str)
    assert isinstance(changed["transcript_preview"]["event_origin"], str)
    assert isinstance(changed["transcript_preview"]["timestamp"], str)
    assert isinstance(changed["transcript_preview"]["is_provisional"], bool)


def test_live_preview_frame_does_not_wait_for_a_catalog_read():
    """A transcript_preview wake is yielded as soon as it is published.

    The stream used to look up the current catalog commit for every wake that carried none, in a worker thread, before
    yielding. Under host load that read queued behind every other catalog read and delayed each live preview frame.
    """
    import time

    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import publish_session_transcript_preview_update
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    session_id = uuid4()
    lookups: list[float] = []

    def slow_lookup(*_args, **_kwargs):
        lookups.append(time.monotonic())
        time.sleep(1.0)
        raise timeline_mod.CatalogReadError("catalog_unavailable", "slow")

    async def _run():
        started = time.monotonic()
        frames: list[tuple[float, dict]] = []
        stream = timeline_mod._live_catalog_workspace_stream(
            _DisconnectAfterNCycles(50),
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            owner_id=7,
        )
        async for event in stream:
            if event.get("event") == "workspace_changed" and json.loads(event["data"]).get("pubsub_seq") == 0:
                publish_session_transcript_preview_update(
                    session_id=str(session_id),
                    provider="codex",
                    source="codex_bridge_live",
                    transcript_preview={"text": "hello", "role": "assistant", "event_id": 1},
                )
                continue
            if event.get("event") == "workspace_changed":
                frames.append((time.monotonic() - started, json.loads(event["data"])))
                break
        return frames

    assert get_pubsub().peek_latest_seq(topic_session(str(session_id))) == 0
    with patch.object(timeline_mod, "read_live_catalog_session", slow_lookup):
        frames = asyncio.run(_run())

    assert frames, "the preview frame never arrived"
    elapsed, frame = frames[0]
    assert frame["transcript_preview"]["text"] == "hello"
    assert frame["change_kind"] == "transcript_preview"
    assert lookups == [], "a preview frame must not trigger a catalog commit lookup"
    assert elapsed < 0.9


def test_live_ingest_frame_carries_the_wake_trace():
    """The ingest timing on a session wake reaches the browser on its workspace frame (zerg/speed/transcript_latency.py)."""
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    session_id = uuid4()
    trace = {"p": 4.0, "e": 21.0, "u": 9.5, "s": 63.2}

    async def _run():
        stream = timeline_mod._live_catalog_workspace_stream(
            _DisconnectAfterNCycles(50),
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            owner_id=None,
        )
        async for event in stream:
            data = json.loads(event["data"]) if event.get("event") == "workspace_changed" else None
            if data is not None and data.get("pubsub_seq") == 0:
                get_pubsub().publish(
                    topic_session(str(session_id)),
                    {"kind": "ingest", "session_id": str(session_id), "server_fanout_at_ms": 1_000, "trace": trace},
                )
                continue
            if data is not None:
                return data
        return None

    frame = asyncio.run(_run())
    assert frame is not None and frame["change_kind"] == "ingest"
    assert frame["trace"] == trace
    assert frame["server_fanout_at_ms"] == 1_000 and frame["server_now_ms"] >= 1_000
