"""The owner's hide, recorded on the live catalog, reaches the row the timeline filters on."""

from __future__ import annotations

import sqlite3
from datetime import UTC
from datetime import datetime
from pathlib import Path

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.schema import mirror_user_hides_from_catalog

NOW = datetime(2026, 12, 4, 21, 0, tzinfo=UTC)
AT = "2026-07-12 18:33:01.000000"
HIDDEN_AT = "2026-07-16 22:57:25.000000"


def _seed(conn: sqlite3.Connection, name: str, *, catalog_hidden: int, storage_hidden: int) -> None:
    conn.execute(
        "INSERT INTO live_session_catalog (session_id, provider, environment, started_at, last_activity_at, "
        "user_messages, assistant_messages, tool_calls, user_hidden_from_timeline, user_hidden_at, created_at, updated_at) "
        "VALUES (?, 'claude', 'production', ?, ?, 1, 1, 0, ?, ?, ?, ?)",
        (f"s-{name}", AT, AT, catalog_hidden, HIDDEN_AT if catalog_hidden else None, AT, AT),
    )
    conn.execute(
        "INSERT INTO sessions (session_id, tenant_id, provider, machine_id, started_at, last_activity_at, "
        "user_hidden_from_timeline, commit_seq, created_at, updated_at) "
        "VALUES (?, 't', 'claude', 'cinder', ?, ?, ?, 1, ?, ?)",
        (f"s-{name}", AT, AT, storage_hidden, AT, AT),
    )


def test_a_hide_only_the_catalog_recorded_reaches_sessions(tmp_path: Path) -> None:
    # 2026-12-04: 11 sessions the owner hid in July were back on the timeline,
    # because the hide was on live_session_catalog and the timeline reads sessions.
    database = tmp_path / "live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    with sqlite3.connect(database) as conn:
        _seed(conn, "hidden_in_july", catalog_hidden=1, storage_hidden=0)
        _seed(conn, "shown", catalog_hidden=0, storage_hidden=0)
        _seed(conn, "both_hidden", catalog_hidden=1, storage_hidden=1)

    assert mirror_user_hides_from_catalog(engine, now=NOW) == 1
    assert mirror_user_hides_from_catalog(engine, now=NOW) == 0

    with sqlite3.connect(database) as conn:
        rows = dict(
            (sid, (hidden, at))
            for sid, hidden, at in conn.execute("SELECT session_id, user_hidden_from_timeline, user_hidden_at FROM sessions")
        )
    assert rows["s-hidden_in_july"][0] == 1 and rows["s-hidden_in_july"][1].startswith("2026-07-16")
    assert rows["s-shown"][0] == 0
    assert rows["s-both_hidden"][0] == 1


def test_an_unhide_on_the_catalog_reaches_sessions_too(tmp_path: Path) -> None:
    database = tmp_path / "live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    with sqlite3.connect(database) as conn:
        _seed(conn, "unhidden", catalog_hidden=0, storage_hidden=1)
    assert mirror_user_hides_from_catalog(engine, now=NOW) == 1
    with sqlite3.connect(database) as conn:
        assert conn.execute("SELECT user_hidden_from_timeline, user_hidden_at FROM sessions").fetchone() == (0, None)
