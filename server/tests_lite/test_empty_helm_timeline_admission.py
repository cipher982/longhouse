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
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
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
            "source_name": "cinder",
            "source_runner_id": None,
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
