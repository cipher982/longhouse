"""Tests for hiding reviewed sessions with a hidden origin on a catalogd live host."""

from __future__ import annotations

import json
import os
import sqlite3
from pathlib import Path
from uuid import uuid4

from typer.testing import CliRunner

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")


def _create_catalogd_sessions_db(db_path: Path, rows: list[dict]) -> None:
    conn = sqlite3.connect(db_path)
    try:
        conn.execute(
            """
            CREATE TABLE sessions (
                session_id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                project TEXT,
                started_at TEXT NOT NULL,
                user_messages INTEGER NOT NULL DEFAULT 0,
                first_user_message_preview TEXT,
                origin_kind TEXT,
                hidden_from_default_timeline INTEGER NOT NULL DEFAULT 0,
                is_subagent INTEGER NOT NULL DEFAULT 0
            )
            """
        )
        for row in rows:
            conn.execute(
                """
                INSERT INTO sessions (
                    session_id,
                    provider,
                    project,
                    started_at,
                    user_messages,
                    first_user_message_preview,
                    origin_kind,
                    hidden_from_default_timeline,
                    is_subagent
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    row["session_id"],
                    row["provider"],
                    row.get("project"),
                    row.get("started_at", "2026-11-15T12:00:00Z"),
                    row.get("user_messages", 1),
                    row.get("first_user_message_preview"),
                    row.get("origin_kind"),
                    row.get("hidden_from_default_timeline", 0),
                    row.get("is_subagent", 0),
                ),
            )
        conn.commit()
    finally:
        conn.close()


def test_cli_classify_automation_catalogd_without_legacy_engine(tmp_path: Path, monkeypatch):
    import zerg.database as database_mod
    import zerg.services.agents.automation_backfill as backfill_mod
    import zerg.services.catalogd_supervisor as supervisor_mod
    from zerg.cli.main import app

    db_path = tmp_path / "longhouse-live.db"
    agy_id = str(uuid4())
    missing_id = str(uuid4())
    _create_catalogd_sessions_db(
        db_path,
        [
            {
                "session_id": agy_id,
                "provider": "antigravity",
                "project": "zerg",
                "started_at": "2026-11-15T14:30:00Z",
                "user_messages": 1,
                "first_user_message_preview": "/plan Hatch execution contract:\nThis is a single bounded, non-interactive run.",
            }
        ],
    )

    monkeypatch.setattr(database_mod, "default_engine", None)
    monkeypatch.setattr(supervisor_mod, "catalogd_paths", lambda: (db_path, tmp_path / "catalogd.sock"))

    runner = CliRunner()
    dry_run = runner.invoke(
        app,
        ["db", "classify-automation", "--session-id", agy_id, "--session-id", missing_id, "--json"],
    )
    assert dry_run.exit_code == 0, dry_run.output
    dry_payload = json.loads(dry_run.output)
    assert dry_payload["database_url"] == "catalogd"
    assert dry_payload["missing_session_ids"] == [missing_id]
    assert dry_payload["applied_session_ids"] == []
    assert "heuristic_candidates" not in dry_payload

    reclassify_calls: list[tuple[list[str], str]] = []

    def _fake_reclassify(session_ids: list[str], origin_kind: str, *, timeout_seconds: float = 30.0):
        reclassify_calls.append((list(session_ids), origin_kind))
        return {
            "applied_catalogd_session_ids": [sid for sid in session_ids if sid == agy_id],
            "failed_catalogd_session_ids": [],
            "searchd_failed_session_ids": [],
        }

    monkeypatch.setattr(backfill_mod, "reclassify_catalogd_origins", _fake_reclassify)

    apply_run = runner.invoke(
        app,
        ["db", "classify-automation", "--apply", "--session-id", agy_id, "--json"],
    )
    assert apply_run.exit_code == 0, apply_run.output
    assert reclassify_calls == [([agy_id], "hatch_automation")]
    apply_payload = json.loads(apply_run.output)
    assert apply_payload["applied_session_ids"] == [agy_id]
    assert apply_payload["missing_session_ids"] == []
    assert apply_payload["catalogd_applied"] == [agy_id]
    assert apply_payload["catalogd_failed"] == []
    assert apply_payload["searchd_failed"] == []

    # When both legacy engine and catalogd db are missing, command still exits cleanly with code 2.
    monkeypatch.setattr(supervisor_mod, "catalogd_paths", lambda: (tmp_path / "nonexistent.db", tmp_path / "catalogd.sock"))
    no_store_run = runner.invoke(app, ["db", "classify-automation", "--json"])
    assert no_store_run.exit_code == 2
