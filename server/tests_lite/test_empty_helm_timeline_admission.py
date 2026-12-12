"""An empty human Helm the served state calls open is on the timeline list.

The rail reads the timeline list; the detail page reads the shadow session
state. A `longhouse claude` launch registers through catalogd, is confirmed,
and its Claude hook reports "thinking" bound to the run before the provider
has written any transcript. Until the Machine Agent's next heartbeat carries
the run's lease, the launch attempt is the only owner binding the session has:
the detail read accepted it and the list did not, so the rail never showed a
session the detail page called open. Both reads must agree.
"""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveUser
from zerg.services.live_catalog_timeline import _project_live_catalog_session_snapshot
from zerg.services.live_catalog_timeline import project_catalog_timeline_snapshot

OWNER_ID = 7


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-empty-helm-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _human_helm_launch(session_id: str, owner_id: int = OWNER_ID) -> dict:
    """What POST /api/sessions/managed-local/this-device sends catalogd for a
    `longhouse claude` launch (session_chat._write_hot_managed_local_launch_readiness)."""
    now = datetime.now(UTC)
    return {
        "owner_id": owner_id,
        "git_repo": None,
        "git_branch": None,
        "started_at": now.isoformat(),
        "expires_at": (now + timedelta(minutes=5)).isoformat(),
        "plan": {
            "session_id": session_id,
            "provider": "claude",
            "provider_session_id": str(uuid4()),
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "display_name": "longhouse",
            "managed_session_name": "longhouse",
            "permission_mode": "provider_local",
            "launch_actor": "human_shell",
            "launch_surface": "terminal",
            "environment": "development",
            "origin_kind": None,
            "hidden_from_default_timeline": 0,
            "managed_transport": "claude_channel_bridge",
            "attach_command": "",
            "provider_config": None,
        },
    }


def _timeline_params() -> dict:
    """The rail's read (/api/timeline/sessions?limit=50) as catalogd receives it."""
    return {
        "project": None,
        "provider": None,
        "environment": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "include_hidden": False,
        "device_id": None,
        "days_back": 14,
        "limit": 50,
        "offset": 0,
        "owner_id": OWNER_ID,
        "include_state_heads": True,
    }


@pytest.mark.asyncio
async def test_empty_human_helm_thinking_is_listed_when_served_open(daemon_paths):
    database_path, socket_path = daemon_paths
    session_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=OWNER_ID, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)
    try:
        created = await client.call("session.launch.local.create.v2", {"launch": _human_helm_launch(session_id)})
        # Another owner's empty launch on the same catalog stays off this owner's list.
        await client.call("session.launch.local.create.v2", {"launch": _human_helm_launch(str(uuid4()), owner_id=OWNER_ID + 1)})
        run_id = created["run_id"]
        await client.call(
            "session.launch.local.finish.v2",
            {
                "outcome": {
                    "session_id": session_id,
                    "run_id": run_id,
                    "owner_id": OWNER_ID,
                    "device_id": "cinder",
                    "state": "adopted",
                    "error_code": None,
                    "error_message": None,
                    "observed_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        occurred_at = datetime.now(UTC)
        await client.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    {
                        "runtime_key": f"claude:{session_id}",
                        "session_id": session_id,
                        "thread_id": None,
                        "run_id": run_id,
                        "provider": "claude",
                        "device_id": "cinder",
                        "source": "claude_hook",
                        "kind": "phase_signal",
                        "phase": "thinking",
                        "tool_name": None,
                        "occurred_at": occurred_at.isoformat(),
                        "freshness_ms": None,
                        "dedupe_key": f"claude-phase:{session_id}:{run_id}:thinking",
                        "payload": {"run_id": run_id},
                    }
                ]
            },
        )

        detail_snapshot = await client.call("session.shadow_state.read.v2", {"session_id": session_id, "owner_id": OWNER_ID})
        detail, _, _ = _project_live_catalog_session_snapshot(detail_snapshot, include_hidden=False)
        assert detail is not None, {k: v for k, v in detail_snapshot.items() if k != "heads"}
        assert detail.session_state.working_set == "open", detail.session_state.model_dump()

        listed = project_catalog_timeline_snapshot(await client.call("session.timeline.list.v2", _timeline_params()))
        assert [card.head.id for card in listed.sessions] == [session_id]
        assert listed.sessions[0].head.session_state.working_set == "open"

        # The stream's targeted re-read applies the same admission.
        woken = project_catalog_timeline_snapshot(
            await client.call("session.timeline.list.v2", {**_timeline_params(), "session_ids": [session_id]})
        )
        assert [card.head.id for card in woken.sessions] == [session_id]
    finally:
        await client.close()
        await daemon.close()


def _omp_helm_launch(session_id: str, provider_session_id: str) -> dict:
    launch = _human_helm_launch(session_id)
    launch["plan"].update(provider="omp", provider_session_id=provider_session_id, managed_transport="omp_helm")
    return launch


async def _launch_and_end(client: CatalogClient, session_id: str, provider_session_id: str, *, exit_code: int) -> str:
    """`longhouse omp` launches, adopts, and its provider exits before writing anything."""

    created = await client.call("session.launch.local.create.v2", {"launch": _omp_helm_launch(session_id, provider_session_id)})
    run_id = created["run_id"]
    await client.call(
        "session.launch.local.finish.v2",
        {
            "outcome": {
                "session_id": session_id,
                "run_id": run_id,
                "owner_id": OWNER_ID,
                "device_id": "cinder",
                "state": "adopted",
                "error_code": None,
                "error_message": None,
                "observed_at": datetime.now(UTC).isoformat(),
            }
        },
    )
    # What engine/src/omp_helm_launcher.rs enqueues when its provider exits
    # (managed_terminal::helm_terminal_classification).
    terminal_state, terminal_reason = (
        ("session_ended", "user_closed") if exit_code == 0 else ("process_gone", "provider_signal" if exit_code >= 128 else "provider_exit")
    )
    await client.call(
        "session.runtime.apply.v2",
        {
            "events": [
                {
                    "runtime_key": f"omp:{session_id}",
                    "session_id": session_id,
                    "thread_id": None,
                    "run_id": run_id,
                    "provider": "omp",
                    "device_id": "cinder",
                    "source": "omp_helm_launcher",
                    "kind": "terminal_signal",
                    "phase": "finished",
                    "tool_name": None,
                    "occurred_at": datetime.now(UTC).isoformat(),
                    "freshness_ms": None,
                    "dedupe_key": f"omp-helm-terminal:{session_id}:{run_id}",
                    "payload": {
                        "managed_transport": "omp_helm",
                        "provider_session_id": provider_session_id,
                        "terminal_state": terminal_state,
                        "terminal_reason": terminal_reason,
                        "terminal_source": "omp_helm_launcher",
                        "exit_code": exit_code,
                    },
                }
            ]
        },
    )
    return run_id


@pytest.mark.asyncio
async def test_a_helm_provider_that_crashes_before_its_first_reply_is_one_session(daemon_paths, monkeypatch):
    """OMP killed 4 s into its first turn wrote no transcript: the launch shell is
    the session, it shows the crash, and the transcript that arrives later lands
    on that same session rather than a second one."""

    from tests_lite._storage_v2_helpers import _raw_params
    from tests_lite._storage_v2_helpers import _render_manifest
    from zerg.services import storage_v2_workspace
    from zerg.utils.server_timing import ServerTimingRecorder

    database_path, socket_path = daemon_paths
    crashed_id, crashed_native = str(uuid4()), str(uuid4())
    closed_id, interrupted_id = str(uuid4()), str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=OWNER_ID, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)
    try:
        await _launch_and_end(client, crashed_id, crashed_native, exit_code=137)
        # A person who quits, or presses Ctrl-C, before the first reply leaves nothing to show.
        await _launch_and_end(client, closed_id, str(uuid4()), exit_code=0)
        await _launch_and_end(client, interrupted_id, str(uuid4()), exit_code=130)

        snapshot = await client.call("session.shadow_state.read.v2", {"session_id": crashed_id, "owner_id": OWNER_ID})
        detail, _, _ = _project_live_catalog_session_snapshot(snapshot, include_hidden=False)
        assert detail is not None
        assert detail.session_state.run.end_reason == "provider_crashed"
        assert detail.session_state.presentation.primary.label == "Provider crashed"

        listed = project_catalog_timeline_snapshot(await client.call("session.timeline.list.v2", _timeline_params()))
        assert [card.head.id for card in listed.sessions] == [crashed_id]

        # The detail page opens it (no transcript yet) and shows the crash row.
        async def no_storage(method, params, **_kwargs):
            assert method == "storage.session.read.v2"
            return {"found": False}

        monkeypatch.setattr(storage_v2_workspace, "read_live_catalog_session", lambda session_id, owner_id: (detail, None, "1"))
        resolved = await storage_v2_workspace._resolve_storage_v2_session(
            SimpleNamespace(call=no_storage), UUID(crashed_id), owner_id=OWNER_ID, timing=ServerTimingRecorder()
        )
        assert resolved is not None and str(resolved[0]) == crashed_id and resolved[3] is None

        # The transcript OMP flushed before it died arrives afterwards.
        now = datetime.now(UTC).replace(microsecond=0)
        epoch = uuid4()
        raw = _raw_params(
            epoch=epoch,
            session_id=UUID(crashed_id),
            start=0,
            end=6,
            records=(b"hello\n",),
            sealed_at=now,
            provider="omp",
            provider_session_id=crashed_native,
        )
        raw.update(
            owner_id=str(OWNER_ID),
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), source_epoch=epoch, provider="omp"),
        )
        await client.call("storage.raw_object.commit.v2", raw)

        listed = project_catalog_timeline_snapshot(await client.call("session.timeline.list.v2", _timeline_params()))
        assert [card.head.id for card in listed.sessions] == [crashed_id]
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        assert db.query(LiveSessionCatalog).filter_by(provider="omp").count() == 3
        aliases = db.query(LiveSessionThreadAlias).filter_by(provider="omp", alias_value=crashed_native).all()
        assert len(aliases) == 1
    engine.dispose()


async def _console_session(client: CatalogClient, session_id: str, *, send_first_message: bool) -> None:
    """What the web New session flow sends catalogd: the shell, then the first message."""

    now = datetime.now(UTC)
    await client.call(
        "session.console.create.v2",
        {
            "session": {
                "session_id": session_id,
                "thread_id": str(uuid4()),
                "owner_id": OWNER_ID,
                "provider": "omp",
                "device_id": "cinder",
                "cwd": "/workspace/zeta",
                "project": "zeta",
                "started_at": now.isoformat(),
            }
        },
    )
    if send_first_message:
        await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": OWNER_ID,
                    "message": "Help me pick this task back up",
                    "client_request_id": f"web-{session_id}",
                    "report_id": None,
                    "attachments": [],
                    "attachments_digest": None,
                    "created_at": now.isoformat(),
                }
            },
        )


@pytest.mark.asyncio
async def test_a_console_session_is_listed_from_its_first_message(daemon_paths):
    """Longhouse creates a Console session and holds its first message, so the
    rail shows it at once. On 2026-12-08 an OMP Console turn wrote no transcript
    for its whole first turn (minutes of tool calls), and the session was off the
    rail until the turn ended, because admission waited for transcript counts.
    A shell nobody has sent anything to is still not a session."""

    database_path, socket_path = daemon_paths
    sent_id, unsent_id = str(uuid4()), str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=OWNER_ID, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)
    try:
        await _console_session(client, sent_id, send_first_message=True)
        await _console_session(client, unsent_id, send_first_message=False)

        listed = project_catalog_timeline_snapshot(await client.call("session.timeline.list.v2", _timeline_params()))
        assert [card.head.id for card in listed.sessions] == [sent_id]
        assert listed.sessions[0].head.session_state.working_set == "open"

        woken = project_catalog_timeline_snapshot(
            await client.call("session.timeline.list.v2", {**_timeline_params(), "session_ids": [sent_id]})
        )
        assert [card.head.id for card in woken.sessions] == [sent_id]
    finally:
        await client.close()
        await daemon.close()
