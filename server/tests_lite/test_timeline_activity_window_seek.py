"""The timeline page's activity window lists the same sessions whether catalogd
seeks it through the activity indexes or scans every session.

catalogd adds an index-usable copy of the window predicate
(``COALESCE(last_activity_at, started_at) >= since OR open now``) for windows of
a month or less, so the page query stops scanning every session ever recorded
(david010, 2026-12-14: 150-170 ms down to 16 ms for the default 14 days). The
copy must not change which sessions are listed: a session with no activity yet
is in the window by its start, and a session open right now is listed however
old its last activity is.
"""

from __future__ import annotations

import sqlite3
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest

from tests_lite.live_catalog_harness import RustCatalogDaemon
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema

OWNER_ID = 7


def _ts(dt: datetime) -> str:
    return dt.strftime("%Y-%m-%d %H:%M:%S.%f")


def _catalog(conn: sqlite3.Connection, session_id: str, *, started: datetime, last_activity: datetime | None, console_open: bool) -> None:
    conn.execute(
        "INSERT INTO live_session_catalog (session_id, provider, environment, origin_kind, started_at, last_activity_at, "
        "user_messages, assistant_messages, tool_calls, user_hidden_from_timeline, created_at, updated_at) "
        "VALUES (?, 'claude', 'production', ?, ?, ?, 1, 1, 0, 0, ?, ?)",
        (
            session_id,
            "console" if console_open else None,
            _ts(started),
            _ts(last_activity) if last_activity else None,
            _ts(started),
            _ts(started),
        ),
    )


def _seed(conn: sqlite3.Connection, name: str, *, started: datetime, last_activity: datetime, console_open: bool = False) -> None:
    """A session on the storage leg (``sessions``, where activity is always set)."""
    session_id = f"s-{name}"
    _catalog(conn, session_id, started=started, last_activity=last_activity, console_open=console_open)
    conn.execute(
        "INSERT INTO sessions (session_id, tenant_id, owner_id, provider, environment, machine_id, started_at, last_activity_at, "
        "user_messages, user_hidden_from_timeline, commit_seq, created_at, updated_at) "
        "VALUES (?, 't', ?, 'claude', 'production', 'cinder', ?, ?, 1, 0, 1, ?, ?)",
        (session_id, OWNER_ID, _ts(started), _ts(last_activity), _ts(started), _ts(started)),
    )


def _seed_card(conn: sqlite3.Connection, name: str, *, started: datetime) -> None:
    """A session on the legacy card leg with no activity recorded yet."""
    session_id = f"s-{name}"
    _catalog(conn, session_id, started=started, last_activity=None, console_open=False)
    conn.execute(
        "INSERT INTO live_sessions (session_id, provider, owner_id, state, last_seen_at, updated_at) VALUES (?, 'claude', ?, 'unknown', ?, ?)",
        (session_id, str(OWNER_ID), _ts(started), _ts(started)),
    )
    conn.execute(
        "INSERT INTO live_timeline_cards (session_id, provider, environment, started_at, last_activity_at, user_messages, "
        "parser_revision, updated_at) VALUES (?, 'claude', 'production', ?, NULL, 1, 'test', ?)",
        (session_id, _ts(started), _ts(started)),
    )


def _params(days_back: int) -> dict:
    return {
        "project": None,
        "provider": None,
        "environment": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "include_hidden": False,
        "device_id": None,
        "days_back": days_back,
        "limit": 50,
        "offset": 0,
        "owner_id": OWNER_ID,
        "include_state_heads": True,
    }


@pytest.mark.asyncio
async def test_activity_window_seek_lists_the_same_sessions_as_the_scan():
    root = Path("/tmp") / f"lhcd-window-seek-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    database_path, socket_path = root / "live.db", root / "catalogd.sock"
    now = datetime.now(UTC).replace(tzinfo=None)
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    engine.dispose()
    with sqlite3.connect(database_path) as conn:
        _seed(conn, "recent", started=now - timedelta(days=3), last_activity=now - timedelta(hours=2))
        _seed_card(conn, "started_recently_no_activity", started=now - timedelta(days=2))
        _seed_card(conn, "started_long_ago_no_activity", started=now - timedelta(days=40))
        _seed(conn, "old", started=now - timedelta(days=60), last_activity=now - timedelta(days=50))
        _seed(conn, "old_but_open", started=now - timedelta(days=60), last_activity=now - timedelta(days=50), console_open=True)
        _seed(conn, "older_than_a_year", started=now - timedelta(days=500), last_activity=now - timedelta(days=400))

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=10.0)
    try:

        async def listed(days_back: int) -> tuple[set[str], int]:
            result = await client.call("session.timeline.list.v2", _params(days_back))
            ids = {row["facts"]["catalog"]["session_id"] for row in result["rows"]}
            return ids, int(result["total"])

        # 14 days (the timeline default) and 30 days take the seek; 365 days scans.
        window = {"s-recent", "s-started_recently_no_activity", "s-old_but_open"}
        assert await listed(14) == (window, 3)
        assert await listed(30) == (window, 3)
        assert await listed(365) == (window | {"s-started_long_ago_no_activity", "s-old"}, 5)
    finally:
        await daemon.close()
        for path in root.iterdir():
            path.unlink(missing_ok=True)
        root.rmdir()
