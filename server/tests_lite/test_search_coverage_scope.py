"""An empty search must say what it searched."""

from __future__ import annotations

import asyncio
import sqlite3
from pathlib import Path
from uuid import uuid4

from tests_lite.live_catalog_harness import RustSearchDaemon
from zerg.catalogd.client import CatalogClient


def _index_session(
    connection: sqlite3.Connection,
    *,
    owner_id: str,
    provider: str,
    started_at: str,
) -> None:
    connection.execute(
        """
        INSERT INTO sessions (
            session_id, generation_id, owner_id, desired_revision, indexed_through,
            object_count, object_set_hash, event_count, user_messages, assistant_messages,
            tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
            started_at, published_at
        ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0, 'proj', ?, 'local', NULL, NULL, ?, ?)
        """,
        (str(uuid4()), str(uuid4()), owner_id, provider, started_at, started_at),
    )


def _query_coverage(db_path: Path, seed_fn, *, owner_id: str) -> dict:
    async def _run() -> dict:
        sock_dir = Path("/tmp") / f"lhcov-{uuid4().hex[:10]}"
        sock_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        sock = sock_dir / "searchd.sock"
        daemon = RustSearchDaemon(database_path=db_path, socket_path=sock)
        await daemon.start()
        try:
            conn = sqlite3.connect(str(db_path))
            try:
                seed_fn(conn)
                conn.commit()
            finally:
                conn.close()
            client = CatalogClient(sock)
            try:
                return await client.call("search.coverage.v2", {"owner_id": owner_id})
            finally:
                await client.close()
        finally:
            await daemon.close()
            for child in sock_dir.iterdir():
                child.unlink(missing_ok=True)
            sock_dir.rmdir()

    return asyncio.run(_run())


def test_coverage_reports_indexed_scope(tmp_path):
    def seed(conn):
        _index_session(conn, owner_id="owner-1", provider="claude", started_at="2026-01-05T00:00:00+00:00")
        _index_session(conn, owner_id="owner-1", provider="codex", started_at="2026-03-09T00:00:00+00:00")
        _index_session(conn, owner_id="owner-1", provider="opencode", started_at="2026-02-01T00:00:00+00:00")

    coverage = _query_coverage(tmp_path / "search.db", seed, owner_id="owner-1")
    assert coverage["indexed_sessions"] == 3
    assert coverage["providers"] == ["claude", "codex", "opencode"]
    assert coverage["oldest_session_at"] == "2026-01-05T00:00:00+00:00"
    assert coverage["newest_session_at"] == "2026-03-09T00:00:00+00:00"


def test_coverage_is_scoped_to_one_owner(tmp_path):
    def seed(conn):
        _index_session(conn, owner_id="owner-1", provider="claude", started_at="2026-01-05T00:00:00+00:00")
        _index_session(conn, owner_id="owner-2", provider="cursor", started_at="2026-01-06T00:00:00+00:00")

    coverage = _query_coverage(tmp_path / "search.db", seed, owner_id="owner-1")
    assert coverage["indexed_sessions"] == 1
    assert coverage["providers"] == ["claude"]


def test_store_payload_survives_the_response_model(tmp_path):
    from zerg.services.session_views import MachineSearchCoverage

    def seed(conn):
        _index_session(conn, owner_id="owner-1", provider="claude", started_at="2026-01-05T00:00:00+00:00")

    raw = dict(_query_coverage(tmp_path / "search.db", seed, owner_id="owner-1"))
    raw["timing"] = {"admit_ms": 0.0, "sql_ms": 32.5}
    projected = {
        "indexed_sessions": raw.get("indexed_sessions", 0),
        "expected_sessions": raw.get("indexed_sessions", 0),
        "complete": True,
        "lagging_sessions": 0,
        "providers": raw.get("providers", []),
        "oldest_session_at": raw.get("oldest_session_at"),
        "newest_session_at": raw.get("newest_session_at"),
    }
    model = MachineSearchCoverage.model_validate(projected)
    assert model.indexed_sessions == 1
    assert model.providers == ["claude"]


def test_coverage_on_an_empty_corpus_is_honest_not_absent(tmp_path):
    coverage = _query_coverage(tmp_path / "search.db", lambda _conn: None, owner_id="owner-nobody")
    assert coverage["indexed_sessions"] == 0
    assert coverage["providers"] == []
    assert coverage["oldest_session_at"] is None
    assert coverage["newest_session_at"] is None
