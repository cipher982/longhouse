"""Tests for PATCH /agents/sessions/{id}/preferences (done, read_through, hidden, notification_muted)."""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import LiveCatalog  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: E402,F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402,F401


def _seed_console_session(live: LiveCatalog, *, result_at: datetime | None = None) -> tuple[str, int]:
    owner_id = live.create_user("owner@session-actions.test")
    session_id = uuid4()
    live.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": str(session_id),
                "thread_id": str(uuid4()),
                "owner_id": owner_id,
                "provider": "claude",
                "device_id": "session-actions",
                "cwd": "/workspace/longhouse",
                "project": "longhouse",
                "started_at": (datetime.now(UTC) - timedelta(hours=1)).isoformat(),
            }
        },
    )
    if result_at is not None:
        from zerg.catalogd.schema import create_catalog_engine
        from zerg.models.live_store import LiveSessionCatalog
        from zerg.services.catalogd_supervisor import catalogd_paths

        engine = create_catalog_engine(catalogd_paths()[0])
        with engine.begin() as conn:
            conn.execute(
                LiveSessionCatalog.__table__.update()
                .where(LiveSessionCatalog.__table__.c.session_id == str(session_id))
                .values(last_console_result_at=result_at, last_console_result_outcome="completed")
            )
        engine.dispose()
    return str(session_id), owner_id


def _device_token(live: LiveCatalog) -> str:
    owner_id = live.create_user("owner@session-actions.test")
    return live.create_device_token(owner_id=owner_id, device_id="session-actions")


def _catalog(live: LiveCatalog, session_id: str) -> dict:
    facts = live.rpc("session.read.v2", {"session_id": session_id})
    return facts["facts"]["catalog"]


def test_preferences_done_reopen_and_through_race(live_catalog, live_catalog_client):  # noqa: F811
    t1 = (datetime.now(UTC) - timedelta(minutes=5)).replace(microsecond=0)
    t2 = (datetime.now(UTC) - timedelta(minutes=1)).replace(microsecond=0)
    session_id, _ = _seed_console_session(live_catalog, result_at=t2)
    headers = {"X-Agents-Token": _device_token(live_catalog)}

    # Client saw t1, while t2 already landed: done_at=t1 must NOT bury t2.
    stale_done = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={"done": True, "done_through": t1.isoformat()},
        headers=headers,
    )
    assert stale_done.status_code == 200, stale_done.text
    cat = _catalog(live_catalog, session_id)
    assert cat["done_at"].startswith(t1.strftime("%Y-%m-%dT%H:%M:%S"))
    assert cat["last_read_at"].startswith(t1.strftime("%Y-%m-%dT%H:%M:%S"))

    # Marking Done through t2 covers the result and acknowledges unread.
    done_t2 = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={"done": True, "done_through": t2.isoformat()},
        headers=headers,
    )
    assert done_t2.status_code == 200, done_t2.text
    assert done_t2.json()["done_at"] is not None
    assert done_t2.json()["last_read_at"] is not None

    # Undo (done=false) clears done_at back to None.
    reopen = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={"done": False},
        headers=headers,
    )
    assert reopen.status_code == 200, reopen.text
    assert reopen.json()["done_at"] is None
    assert _catalog(live_catalog, session_id)["done_at"] is None


def test_preferences_validation_and_unknown_session(live_catalog, live_catalog_client):  # noqa: F811
    t1 = (datetime.now(UTC) - timedelta(minutes=5)).replace(microsecond=0)
    t_future = (datetime.now(UTC) - timedelta(minutes=1)).replace(microsecond=0)
    session_id, _ = _seed_console_session(live_catalog, result_at=t1)
    headers = {"X-Agents-Token": _device_token(live_catalog)}

    empty = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={},
        headers=headers,
    )
    assert empty.status_code == 400

    bad_through = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={"done": False, "done_through": t1.isoformat()},
        headers=headers,
    )
    assert bad_through.status_code == 400

    # read_through newer than last_console_result_at is rejected.
    rejected_read = live_catalog_client.patch(
        f"/agents/sessions/{session_id}/preferences",
        json={"read_through": t_future.isoformat()},
        headers=headers,
    )
    assert rejected_read.status_code == 400

    unknown = live_catalog_client.patch(
        f"/agents/sessions/{uuid4()}/preferences",
        json={"hidden": True},
        headers=headers,
    )
    assert unknown.status_code == 404
