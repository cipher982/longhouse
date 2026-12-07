"""Console turns whose runs died without reporting are ended at catalogd startup."""

from __future__ import annotations

import sqlite3
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.schema import retire_abandoned_console_turns

NOW = datetime(2026, 12, 4, 18, 0, tzinfo=UTC)


def _at(delta: timedelta) -> str:
    return (NOW - delta).strftime("%Y-%m-%d %H:%M:%S.%f")


def _seed(
    conn: sqlite3.Connection,
    name: str,
    *,
    state: str,
    age: timedelta,
    done_at: str | None = None,
    reported: timedelta | None = None,
) -> None:
    at = _at(age)
    if reported is not None:
        # The runtime's own reports: the turn row is not written while a turn runs.
        conn.execute(
            "INSERT INTO live_runtime_state (runtime_key, session_id, run_id, provider, phase, phase_source, "
            "last_runtime_signal_at, last_asserted_at, timeline_anchor_at, updated_at) "
            "VALUES (?, ?, ?, 'codex', 'thinking', 'semantic', ?, ?, ?, ?)",
            (f"codex:s-{name}", f"s-{name}", f"run-{name}", _at(reported), _at(reported), _at(reported), _at(reported)),
        )
    conn.execute(
        "INSERT INTO live_session_catalog (session_id, provider, environment, started_at, last_activity_at, "
        "user_messages, assistant_messages, tool_calls, origin_kind, done_at, created_at, updated_at) "
        "VALUES (?, 'codex', 'production', ?, ?, 1, 0, 0, 'console', ?, ?, ?)",
        (f"s-{name}", at, at, done_at, at, at),
    )
    conn.execute(
        "INSERT INTO live_session_input_receipts (id, owner_id, session_id, provider, intent, text, status, created_at, updated_at) "
        "VALUES (?, 42, ?, 'codex', 'message', 'hi', 'delivering', ?, ?)",
        (f"r-{name}", f"s-{name}", at, at),
    )
    conn.execute(
        "INSERT INTO live_session_runs (id, thread_id, provider, started_at) VALUES (?, ?, 'codex', ?)",
        (f"run-{name}", f"t-{name}", at),
    )
    conn.execute(
        "INSERT INTO live_session_connections (run_id, control_plane, acquisition_kind, state, can_send_input, acquired_at) "
        "VALUES (?, 'console', 'spawned', 'attached', 1, ?)",
        (f"run-{name}", at),
    )
    conn.execute(
        "INSERT INTO live_console_turns (id, session_id, thread_id, receipt_id, run_id, state, provider, device_id, cwd, created_at, updated_at) "
        "VALUES (?, ?, ?, ?, ?, ?, 'codex', 'cinder', '/work', ?, ?)",
        (f"turn-{name}", f"s-{name}", f"t-{name}", f"r-{name}", f"run-{name}", state, at, at),
    )


def _row(conn: sqlite3.Connection, sql: str, key: str) -> tuple:
    return conn.execute(sql, (key,)).fetchone()


def test_turns_dead_for_a_day_end_and_their_sessions_leave_open(tmp_path: Path) -> None:
    database = tmp_path / "live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    marked_done = _at(timedelta(days=2))
    with sqlite3.connect(database) as conn:
        _seed(conn, "dead", state="active", age=timedelta(days=140))
        _seed(conn, "dead_queued", state="queued", age=timedelta(days=100))
        _seed(conn, "already_done", state="active", age=timedelta(days=3), done_at=marked_done)
        _seed(conn, "running", state="active", age=timedelta(hours=2))
        # Started two days ago and still reporting: a long run, not a dead one.
        _seed(conn, "long_run", state="active", age=timedelta(days=2), reported=timedelta(minutes=1))
        _seed(conn, "dead_reported", state="active", age=timedelta(days=3), reported=timedelta(days=2))

    assert retire_abandoned_console_turns(engine, now=NOW) == 4
    assert retire_abandoned_console_turns(engine, now=NOW) == 0

    with sqlite3.connect(database) as conn:
        for name in ("dead", "dead_queued", "already_done", "dead_reported"):
            state, terminal_at = _row(conn, "SELECT state, terminal_at FROM live_console_turns WHERE id = ?", f"turn-{name}")
            assert state == "failed" and terminal_at is not None, name
            assert _row(conn, "SELECT status FROM live_session_input_receipts WHERE id = ?", f"r-{name}") == ("failed",)
            ended_at, exit_status = _row(conn, "SELECT ended_at, exit_status FROM live_session_runs WHERE id = ?", f"run-{name}")
            assert ended_at is not None and exit_status == "console_turn_abandoned", name
            assert _row(conn, "SELECT state, can_send_input FROM live_session_connections WHERE run_id = ?", f"run-{name}") == ("ended", 0)
            # No Console result is written, so nothing becomes unread.
            assert _row(conn, "SELECT last_console_result_at FROM live_session_catalog WHERE session_id = ?", f"s-{name}") == (None,)
        # Done as of its last activity; an existing Done time is kept.
        assert _row(conn, "SELECT done_at FROM live_session_catalog WHERE session_id = ?", "s-dead") == (_at(timedelta(days=140)),)
        assert _row(conn, "SELECT done_at FROM live_session_catalog WHERE session_id = ?", "s-already_done") == (marked_done,)
        # A turn advanced two hours ago is still running: untouched.
        assert _row(conn, "SELECT state, terminal_at FROM live_console_turns WHERE id = ?", "turn-running") == ("active", None)
        assert _row(conn, "SELECT done_at FROM live_session_catalog WHERE session_id = ?", "s-running") == (None,)
        assert _row(conn, "SELECT ended_at FROM live_session_runs WHERE id = ?", "run-running") == (None,)
        assert _row(conn, "SELECT state, terminal_at FROM live_console_turns WHERE id = ?", "turn-long_run") == ("active", None)
        assert _row(conn, "SELECT ended_at FROM live_session_runs WHERE id = ?", "run-long_run") == (None,)
    engine.dispose()
