from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy import select

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import FactHead
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.schema import read_catalog_meta
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionLivePreview
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-runtime-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _event(*, session_id: str, runtime_key: str, dedupe_key: str, occurred_at: datetime) -> dict:
    return {
        "runtime_key": runtime_key,
        "session_id": session_id,
        "thread_id": None,
        "run_id": None,
        "provider": "codex",
        "device_id": "cinder",
        "source": "codex_bridge",
        "kind": "phase_signal",
        "phase": "running",
        "tool_name": "Shell",
        "occurred_at": occurred_at.isoformat(),
        "freshness_ms": 60_000,
        "dedupe_key": dedupe_key,
        "payload": {},
    }


@pytest.mark.asyncio
async def test_runtime_apply_promotes_an_observed_delegation_registry(daemon_paths):
    """A hook's in-flight registry becomes its own head, bound to its run.

    The registry arrives on a phase signal that carries it. It cannot ride the
    activity head: that head is rebuilt closed from every phase signal, so the
    next parent PreToolUse would erase it. This pins the writer's half of that
    contract — including that a signal without a registry does not clear one.
    """
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id, provider="claude", environment="dev", started_at=now, user_state="active"
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="claude",
                is_primary=1,
                branch_kind="root",
                created_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="claude",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with_registry = {
            **_event(session_id=session_id, runtime_key="claude:delegation", dedupe_key="delegation-1", occurred_at=now),
            "provider": "claude",
            "source": "claude_hook",
            "phase": "idle",
            "tool_name": None,
            "run_id": run_id,
            "payload": {"delegation": {"count": 2, "kinds": {"subagent": 1, "shell": 1}}},
        }
        applied = await client.call("session.runtime.apply.v2", {"events": [with_registry]})
        assert applied["delegation_facts"] == {"promoted": 1}

        # A later observation without a registry must not erase the one that had
        # it: the head keeps its own validity window, and the registry clears on
        # the next observation that reports one, not on an unrelated signal.
        without_registry = {
            **_event(session_id=session_id, runtime_key="claude:delegation", dedupe_key="delegation-2", occurred_at=now),
            "provider": "claude",
            "source": "claude_hook",
            "phase": "running",
            "tool_name": "Bash",
            "run_id": run_id,
            "payload": {},
        }
        later = await client.call("session.runtime.apply.v2", {"events": [without_registry]})
        assert later["delegation_facts"] == {"promoted": 0}
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        heads = [
            dict(row)
            for row in connection.execute(select(FactHead.__table__).where(FactHead.__table__.c.family == "delegation")).mappings()
        ]
    engine.dispose()

    assert len(heads) == 1, "a signal without a registry must not add or replace a delegation head"
    value = json.loads(heads[0]["value_json"])
    assert value["count"] == 2
    assert value["kinds"] == {"subagent": 1, "shell": 1}
    assert value["run_id"] == run_id
    assert value["authority_class"] == "provider_runtime"
    # Its own clock: the registry outlives the 600s idle window that carried it.
    observed = datetime.fromisoformat(value["observed_at"])
    valid_until = datetime.fromisoformat(value["valid_until"])
    assert (valid_until - observed).total_seconds() > 600


@pytest.mark.asyncio
async def test_runtime_apply_owns_state_resume_preview_and_commit_sequence(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    preview_session_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="codex",
                environment="dev",
                started_at=now,
                user_state="snoozed",
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    event = _event(
        session_id=session_id,
        runtime_key="codex:catalog-runtime",
        dedupe_key="catalog-runtime-1",
        occurred_at=now,
    )
    try:
        first = await client.call("session.runtime.apply.v2", {"events": [event]})
        replay = await client.call("session.runtime.apply.v2", {"events": [event]})
        assert first == {
            "accepted": 1,
            "duplicates": 0,
            "updated_runtime_keys": ["codex:catalog-runtime"],
            "ignored": 0,
            "activity_facts": {
                "changed_heads": 0,
                "duplicates": 0,
                "stale": 0,
                "conflicts": 0,
            },
            "delegation_facts": {"promoted": 0},
            "console_next_turns": [],
            "commit_seq": "1",
        }
        assert replay["accepted"] == 1
        assert replay["updated_runtime_keys"] == []
        assert replay["commit_seq"] == "2"

        preview_event = {
            **_event(
                session_id=preview_session_id,
                runtime_key="codex:catalog-preview",
                dedupe_key="catalog-preview-1",
                occurred_at=now,
            ),
            "source": "codex_bridge_live",
            "kind": "progress_signal",
            "phase": None,
            "tool_name": None,
            "payload": {
                "progress_kind": "bridge_live_transcript_delta",
                "live_text": "streaming output",
                "thread_id": "thread-1",
                "turn_id": "turn-1",
                "seq": 4,
            },
        }
        preview = await client.call("session.runtime.apply.v2", {"events": [preview_event]})
        assert preview["updated_runtime_keys"] == ["codex:catalog-preview"]
        assert preview["commit_seq"] == "3"
        unknown = await client.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    {
                        **_event(
                            session_id=session_id,
                            runtime_key="codex:catalog-future",
                            dedupe_key="catalog-future-1",
                            occurred_at=now,
                        ),
                        "kind": "future_telemetry_probe",
                    }
                ]
            },
        )
        assert unknown["accepted"] == 1
        assert unknown["ignored"] == 1
        assert unknown["updated_runtime_keys"] == []
        assert unknown["commit_seq"] == "4"
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        state = (
            connection.execute(LiveRuntimeState.__table__.select().where(LiveRuntimeState.runtime_key == "codex:catalog-runtime"))
            .mappings()
            .one()
        )
        assert state["phase"] == "running"
        assert state["active_tool"] == "Shell"
        catalog = (
            connection.execute(LiveSessionCatalog.__table__.select().where(LiveSessionCatalog.session_id == session_id)).mappings().one()
        )
        assert catalog["user_state"] == "active"
        assert connection.execute(LiveArchiveOutbox.__table__.select()).first() is None
        live_preview = (
            connection.execute(LiveSessionLivePreview.__table__.select().where(LiveSessionLivePreview.session_id == preview_session_id))
            .mappings()
            .one()
        )
        assert live_preview["preview_text"] == "streaming output"
        assert read_catalog_meta(engine).commit_seq == 4
    engine.dispose()


@pytest.mark.asyncio
async def test_runtime_apply_rejects_invalid_batch_without_catalog_commit(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("session.runtime.apply.v2", {"events": []})
        assert exc_info.value.code == "invalid_request"
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("session.runtime.apply.v2", {"events": [{"runtime_key": "missing-fields"}]})
        assert exc_info.value.code == "invalid_request"
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    assert read_catalog_meta(engine).commit_seq == 0
    with engine.connect() as connection:
        assert connection.execute(LiveRuntimeState.__table__.select()).first() is None
        assert connection.execute(LiveArchiveOutbox.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_pi_print_stream_stays_live_overlay_and_replays_without_rows(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="pi",
                environment="dev",
                started_at=now,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    event = {
        "runtime_key": f"pi:{session_id}",
        "session_id": session_id,
        "thread_id": None,
        "run_id": None,
        "provider": "pi",
        "device_id": "cinder",
        "source": "pi_print",
        "kind": "progress_signal",
        "phase": None,
        "tool_name": None,
        "occurred_at": now.isoformat(),
        "dedupe_key": f"pi-stream:{session_id}:2",
        "payload": {
            "progress_kind": "pi_print_stream",
            "thread_id": "pi-thread-1",
            "turn_id": "pi-turn-1",
            "item_id": "assistant-1",
            "seq": 2,
            "live_text": "newer Pi text",
            "event": {"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "newer"}},
        },
    }
    older = {
        **event,
        "dedupe_key": f"pi-stream:{session_id}:1",
        "payload": {**event["payload"], "seq": 1, "live_text": "older Pi text"},
    }
    try:
        result = await client.call("session.runtime.apply.v2", {"events": [event, older]})
        replay = await client.call("session.runtime.apply.v2", {"events": [event]})
        assert result["updated_runtime_keys"] == [f"pi:{session_id}"]
        # The overlay is already stored: a resend is not an update and wakes no one.
        assert replay["updated_runtime_keys"] == []
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        preview = (
            connection.execute(LiveSessionLivePreview.__table__.select().where(LiveSessionLivePreview.session_id == session_id))
            .mappings()
            .one()
        )
        assert preview["preview_text"] == "newer Pi text"
        assert (
            connection.execute(LiveRuntimeState.__table__.select().where(LiveRuntimeState.runtime_key == f"pi:{session_id}")).first()
            is None
        )
        assert connection.execute(LiveArchiveOutbox.__table__.select()).first() is None
        assert (
            len(
                connection.execute(
                    LiveSessionLivePreview.__table__.select().where(LiveSessionLivePreview.session_id == session_id)
                ).fetchall()
            )
            == 1
        )
    engine.dispose()


@pytest.mark.asyncio
async def test_runtime_apply_full_frame_preserves_ordered_terminal_outcome(daemon_paths):
    """A frame larger than the retired 128-event loop keeps the terminal event last."""
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    runtime_key = "codex:full-frame"
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        events = [
            _event(
                session_id=session_id,
                runtime_key=runtime_key,
                dedupe_key=f"phase-{index}",
                occurred_at=now + timedelta(seconds=index),
            )
            for index in range(128)
        ]
        events.append(
            {
                **_event(
                    session_id=session_id,
                    runtime_key=runtime_key,
                    dedupe_key="terminal-129",
                    occurred_at=now + timedelta(seconds=128),
                ),
                "kind": "terminal_signal",
                "phase": None,
                "tool_name": None,
                "payload": {"terminal_state": "run_completed", "terminal_source": "full-frame-test"},
            }
        )
        applied = await client.call("session.runtime.apply.v2", {"events": events})
        assert applied["accepted"] == 129
        assert applied["updated_runtime_keys"] == [runtime_key]
        assert applied["commit_seq"] == "1"

        read_engine = create_catalog_engine(database_path)
        with read_engine.connect() as connection:
            state = (
                connection.execute(LiveRuntimeState.__table__.select().where(LiveRuntimeState.runtime_key == runtime_key)).mappings().one()
            )
        assert state["phase"] == "finished"
        assert state["terminal_state"] == "run_completed"
        assert state["runtime_version"] == 129
        assert read_catalog_meta(read_engine).commit_seq == 1
        read_engine.dispose()
    finally:
        await client.close()
        await daemon.close()
        engine.dispose()


@pytest.mark.asyncio
async def test_a_stop_hook_idle_that_lands_after_the_helm_closing_preview_still_ends_the_turn(daemon_paths):
    """Prove run 20261203T193830 (claude/helm:repeat_message), as timestamped there.

    Claude's Stop hook recorded `idle` at 19:39:16.013. The Helm relay's closing
    preview (`turn_completed`) was observed at 16.180 and shipped on the runtime
    batch lane; the hook's idle rides the presence lane, a separate POST. When the
    preview is applied first, the idle is older than the newest *progress* on
    the runtime row. A preview says nothing about the phase, so it must not fence
    one out: the served activity has to read the turn as over. It read
    `thinking`, so the next `auto` send was routed as a steer into a turn that
    had already ended, and the UI showed "thinking" until the next hook.
    """

    from zerg.services.session_runtime import phase_freshness_ms

    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    prompt_at = datetime(2026, 12, 3, 19, 39, 15, 646000, tzinfo=UTC)
    # Facts are served against the wall clock; keep the recorded spacing.
    shift = datetime.now(UTC) - prompt_at - timedelta(seconds=1)
    prompt_at += shift
    idle_at = datetime(2026, 12, 3, 19, 39, 16, 13746, tzinfo=UTC) + shift
    closing_preview_at = datetime(2026, 12, 3, 19, 39, 16, 180449, tzinfo=UTC) + shift
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    runtime_key = f"claude:{session_id}"
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id, provider="claude", environment="dev", started_at=prompt_at, user_state="active"
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="claude",
                is_primary=1,
                branch_kind="root",
                created_at=prompt_at,
                updated_at=prompt_at,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="claude",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=prompt_at - timedelta(seconds=10),
            )
        )
    engine.dispose()

    def hook(phase: str, occurred_at: datetime, hook_event: str) -> dict:
        # What `/api/agents/presence` builds from the hook's presence file.
        return {
            "runtime_key": runtime_key,
            "session_id": session_id,
            "thread_id": None,
            "run_id": run_id,
            "provider": "claude",
            "device_id": "cinder",
            "source": "claude_hook",
            "kind": "phase_signal",
            "phase": phase,
            "tool_name": None,
            "occurred_at": occurred_at.isoformat(),
            "freshness_ms": phase_freshness_ms(phase),
            "dedupe_key": f"presence:{session_id}:{phase}:{hook_event}:-:{occurred_at.isoformat()}",
            "payload": {"hook_event_name": hook_event},
        }

    closing_preview = {
        # What the Machine Agent ships from the Helm status slot (`status_slot::runtime_events`).
        "runtime_key": runtime_key,
        "session_id": session_id,
        "thread_id": None,
        "run_id": run_id,
        "provider": "claude",
        "device_id": "cinder",
        "source": "claude_helm_channel",
        "kind": "progress_signal",
        "phase": None,
        "tool_name": None,
        "occurred_at": closing_preview_at.isoformat(),
        "freshness_ms": None,
        "dedupe_key": f"claude-progress:{session_id}:{run_id}:{run_id}:1:1:3",
        "payload": {
            "progress_kind": "claude_helm_stream",
            "turn_id": f"{run_id}:1:1",
            "seq": 3,
            "run_id": run_id,
            "live_text": "TTREPOKf67a0e noted",
            "turn_completed": True,
            "managed_transport": "claude_helm_channel",
            "execution_lifetime": "interactive",
        },
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:

        async def served_activity() -> str | None:
            # The router's question (`session.input.activity.read.v2`), minus its owner gate.
            read_engine = create_catalog_engine(database_path)
            try:
                return CatalogStore(read_engine).read_session_activity(session_id=session_id)["activity_state"]
            finally:
                read_engine.dispose()

        await client.call("session.runtime.apply.v2", {"events": [hook("thinking", prompt_at, "UserPromptSubmit")]})
        assert await served_activity() == "thinking"

        await client.call("session.runtime.apply.v2", {"events": [closing_preview]})
        applied = await client.call("session.runtime.apply.v2", {"events": [hook("idle", idle_at, "Stop")]})

        assert await served_activity() == "quiescent"
        assert applied["updated_runtime_keys"] == [runtime_key]
        assert applied["activity_facts"]["changed_heads"] == 1
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("terminal_state", "terminal_reason"),
    [("session_ended", "user_closed"), ("process_gone", "provider_exit")],
)
@pytest.mark.parametrize("preview_lands_first", [True, False])
async def test_a_helm_exit_older_than_the_closing_preview_still_ends_the_run(
    daemon_paths, terminal_state, terminal_reason, preview_lands_first
):
    """A Claude Helm process exit observed before the relay's closing preview.

    The launcher's exit event (`managed_terminal::ManagedTerminalEvent`) and the
    Helm status slot's closing preview reach the Runtime Host on separate
    deliveries, so the preview can be applied first even though the exit is
    older. Either order must end the run at the exit, and the preview must not
    reopen it.

    This holds only because every run end and every preview carries the run id:
    the reducer's terminal fence still counts `last_progress_at`, but it fences
    only a run end that lacks a run id or names another run. With the run id
    removed from these events, the preview-first exit is dropped. If a producer
    ever ships either one without a run id, apply the 4c8638b57 fix to the
    terminal fence too: count `last_progress_at` in `latest_terminal_related_at`
    only when `phase_source == "progress"`.
    """

    from zerg.services.session_runtime import phase_freshness_ms

    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    prompt_at = datetime.now(UTC) - timedelta(seconds=2)
    idle_at = prompt_at + timedelta(milliseconds=368)
    exit_at = idle_at + timedelta(milliseconds=90)
    closing_preview_at = idle_at + timedelta(milliseconds=167)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    runtime_key = f"claude:{session_id}"
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id, provider="claude", environment="dev", started_at=prompt_at, user_state="active"
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="claude",
                is_primary=1,
                branch_kind="root",
                created_at=prompt_at,
                updated_at=prompt_at,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="claude",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=prompt_at - timedelta(seconds=10),
            )
        )
    engine.dispose()

    def hook(phase: str, occurred_at: datetime, hook_event: str) -> dict:
        return {
            "runtime_key": runtime_key,
            "session_id": session_id,
            "thread_id": None,
            "run_id": run_id,
            "provider": "claude",
            "device_id": "cinder",
            "source": "claude_hook",
            "kind": "phase_signal",
            "phase": phase,
            "tool_name": None,
            "occurred_at": occurred_at.isoformat(),
            "freshness_ms": phase_freshness_ms(phase),
            "dedupe_key": f"presence:{session_id}:{phase}:{hook_event}:-:{occurred_at.isoformat()}",
            "payload": {"hook_event_name": hook_event},
        }

    closing_preview = {
        "runtime_key": runtime_key,
        "session_id": session_id,
        "thread_id": None,
        "run_id": run_id,
        "provider": "claude",
        "device_id": "cinder",
        "source": "claude_helm_channel",
        "kind": "progress_signal",
        "phase": None,
        "tool_name": None,
        "occurred_at": closing_preview_at.isoformat(),
        "freshness_ms": None,
        "dedupe_key": f"claude-progress:{session_id}:{run_id}:{run_id}:1:1:3",
        "payload": {
            "progress_kind": "claude_helm_stream",
            "turn_id": f"{run_id}:1:1",
            "seq": 3,
            "run_id": run_id,
            "live_text": "done",
            "turn_completed": True,
            "managed_transport": "claude_helm_channel",
            "execution_lifetime": "interactive",
        },
    }
    helm_exit = {
        # What `managed_terminal::ManagedTerminalEvent::to_json` enqueues on exit.
        "runtime_key": runtime_key,
        "session_id": session_id,
        "run_id": run_id,
        "provider": "claude",
        "device_id": "cinder",
        "source": "claude_channel_wrapper",
        "kind": "terminal_signal",
        "phase": None,
        "tool_name": None,
        "occurred_at": exit_at.isoformat(),
        "dedupe_key": f"claude-helm-terminal:{session_id}:{run_id}",
        "payload": {
            "managed_transport": "claude_helm_channel",
            "provider_session_id": session_id,
            "terminal_state": terminal_state,
            "terminal_reason": terminal_reason,
            "terminal_source": "claude_channel_wrapper",
            "exit_code": 0 if terminal_state == "session_ended" else 1,
        },
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call("session.runtime.apply.v2", {"events": [hook("thinking", prompt_at, "UserPromptSubmit")]})
        await client.call("session.runtime.apply.v2", {"events": [hook("idle", idle_at, "Stop")]})
        first, second = (closing_preview, helm_exit) if preview_lands_first else (helm_exit, closing_preview)
        await client.call("session.runtime.apply.v2", {"events": [first]})
        await client.call("session.runtime.apply.v2", {"events": [second]})

        read_engine = create_catalog_engine(database_path)
        try:
            with read_engine.connect() as connection:
                state = (
                    connection.execute(LiveRuntimeState.__table__.select().where(LiveRuntimeState.runtime_key == runtime_key))
                    .mappings()
                    .one()
                )
                run = connection.execute(LiveSessionRun.__table__.select().where(LiveSessionRun.id == run_id)).mappings().one()
            activity = CatalogStore(read_engine).read_session_activity(session_id=session_id)["activity_state"]
        finally:
            read_engine.dispose()

        assert state["terminal_state"] == terminal_state
        assert state["phase"] == "finished"
        assert datetime.fromisoformat(str(state["terminal_at"])).replace(tzinfo=UTC) == exit_at
        assert run["ended_at"] is not None
        assert datetime.fromisoformat(str(run["ended_at"])).replace(tzinfo=UTC) == exit_at
        assert activity not in {"thinking", "running", "quiescent"}
    finally:
        await client.close()
        await daemon.close()
