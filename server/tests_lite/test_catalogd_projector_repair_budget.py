"""The startup projector repair scan must stay cheap as the catalog grows.

On 2026-12-06 the deferred scan took 305 s over 41,409 sessions on david010
(2.1 s in October) because the per-generation newest-commit lookup walked every
render object row. It ran on the thread the WAL checkpoint also used, so no
checkpoint ran for five minutes. This builds a scaled synthetic catalog and
fails if the scan stops using the index or its time leaves the budget.
"""

from __future__ import annotations

import time
from datetime import UTC
from datetime import datetime
from pathlib import Path

from sqlalchemy import text

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store import _projector_repair_predicates

SESSIONS = 3000
OBJECTS_PER_GENERATION = 100
STALE_EVERY = 50
SCAN_BUDGET_SECONDS = 5.0


def _seed(engine) -> None:
    now = datetime.now(UTC).isoformat()
    with engine.begin() as connection:
        connection.exec_driver_sql(
            "INSERT INTO sessions (session_id, tenant_id, provider, machine_id, started_at, last_activity_at, commit_seq, created_at,"
            " updated_at, current_render_generation, render_state)"
            " WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)"
            " SELECT 's' || i, 't', 'codex', 'm', ?, ?, 10, ?, ?, 'g' || i, 'ready' FROM n",
            (SESSIONS, now, now, now, now),
        )
        connection.exec_driver_sql(
            "INSERT INTO render_generations (generation_id, session_id, parser_revision, ordering_revision, state, source_chain_hash,"
            " commit_seq, created_at, updated_at)"
            " WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)"
            " SELECT 'g' || i, 's' || i, 'p', 'o', 'current', 'h', 10, ?, ? FROM n",
            (SESSIONS, now, now),
        )
        # A stale session has an object rewritten past its search target.
        connection.exec_driver_sql(
            "INSERT INTO render_objects (object_id, generation_id, session_id, source_envelope_id, object_hash, payload_hash,"
            " object_path, uncompressed_size, compressed_size, event_count, commit_seq, created_at)"
            " WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?),"
            " k(j) AS (SELECT 1 UNION ALL SELECT j + 1 FROM k WHERE j < ?)"
            " SELECT 'o' || i || '_' || j, 'g' || i, 's' || i, 'e' || j, 'x', 'y', 'p', 1, 1, 1,"
            " CASE WHEN i % ? = 0 AND j = 1 THEN 99 ELSE 10 END, ? FROM n, k",
            (SESSIONS, OBJECTS_PER_GENERATION, STALE_EVERY, now),
        )
        connection.exec_driver_sql(
            "INSERT INTO projector_state (projector, session_id, desired_revision, completed_revision, status, failure_count,"
            " commit_seq, created_at, updated_at)"
            " SELECT 'search-v2', session_id, 10, 10, 'idle', 0, 10, ?, ? FROM sessions",
            (now, now),
        )


def test_startup_repair_scan_stays_inside_budget(tmp_path: Path) -> None:
    engine = create_catalog_engine(tmp_path / "live.db")
    try:
        initialize_catalog_schema(engine)
        _seed(engine)
        store = CatalogStore(engine)

        started = time.perf_counter()
        plan = store.scan_projector_repairs()
        elapsed = time.perf_counter() - started

        assert plan.eligible_sessions == SESSIONS
        assert len(plan.stale_render) == SESSIONS // STALE_EVERY
        assert elapsed < SCAN_BUDGET_SECONDS, f"projector repair scan took {elapsed:.1f}s over {SESSIONS} sessions"
    finally:
        engine.dispose()


def test_newest_render_object_commit_is_an_index_seek(tmp_path: Path) -> None:
    engine = create_catalog_engine(tmp_path / "live.db")
    try:
        initialize_catalog_schema(engine)
        p = _projector_repair_predicates()
        from sqlalchemy import select

        statement = select(p.states.c.session_id).select_from(p.states.join(p.sessions, p.sessions.c.session_id == p.states.c.session_id))
        statement = statement.where(*p.stale_render_scan)
        compiled = str(statement.compile(engine, compile_kwargs={"literal_binds": True}))
        with engine.connect() as connection:
            plan = " ".join(str(row[3]) for row in connection.execute(text("EXPLAIN QUERY PLAN " + compiled)))
        assert "ix_render_objects_generation_commit_seq" in plan, plan
    finally:
        engine.dispose()
