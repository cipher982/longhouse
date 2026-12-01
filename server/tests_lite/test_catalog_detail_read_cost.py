"""Session detail reads carry what their reader uses, found by index seeks.

A session open costs a shadow-state read and a storage read in catalogd. On a
long dogfood session (5,227 `step.usage` facts, 2,000 turn facts served) the
first spent 21 ms ranking every fact with a window function and the second
shipped 1.2 MB of per-position turn facts to a header refresh that has no
page to place them on.
"""

from __future__ import annotations

import random
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest
from sqlalchemy import case
from sqlalchemy import event
from sqlalchemy import func
from sqlalchemy import insert
from sqlalchemy import select

from tests_lite.test_agents_storage_v2 import _InlineRenderPool
from tests_lite.test_agents_storage_v2 import _payload
from tests_lite.test_agents_storage_v2 import _storage_v2_stack
from zerg.catalogd import store as catalog_store
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.config import get_settings
from zerg.services.session_provider_facts import last_turn
from zerg.services.session_provider_facts import provider_facts_from_rows

_KINDS = (
    "session.recap",
    "session.title",
    "step.usage",
    "session.cost",
    "session.permission_mode",
    "turn.duration",
    "turn.end",
    "delegation.scheduled",
    "session.checklist",
    "tool.intent",
    "capture.witness",
)


def _window_reference(connection, session_ids):
    """The ranked-window read this replaced, kept as the oracle for its rows."""
    table = SessionProviderFact.__table__
    kinds = (*catalog_store._SESSION_READ_LATEST_FACT_KINDS, "turn.duration", "turn.end", "delegation.scheduled", "session.checklist")
    ranked = (
        select(
            table,
            func.row_number()
            .over(
                partition_by=(table.c.session_id, table.c.kind),
                order_by=(table.c.at.desc(), table.c.source_position.desc(), table.c.id.desc()),
            )
            .label("fact_rank"),
        )
        .where(table.c.session_id.in_(session_ids), table.c.kind.in_(kinds))
        .subquery()
    )
    rows = connection.execute(
        select(ranked).where(
            ranked.c.fact_rank <= case((ranked.c.kind == "delegation.scheduled", 32), (ranked.c.kind == "session.checklist", 64), else_=1)
        )
    ).mappings()
    return {(str(row["session_id"]), row["kind"], row["source_position"]) for row in rows}


def test_latest_provider_facts_are_the_ranked_rows_without_ranking_history(tmp_path):
    engine = create_catalog_engine(tmp_path / "facts.db")
    initialize_catalog_schema(engine)
    rng = random.Random(7)
    sessions = [str(uuid4()) for _ in range(3)]
    t0 = datetime(2026, 11, 1, tzinfo=UTC)
    rows = []
    for session_index, session_id in enumerate(sessions):
        epoch = str(uuid4())
        for position in range(3_000 if session_index == 0 else 150):
            kind = rng.choice(_KINDS)
            # Shared timestamps exercise the source_position and id tie-breaks.
            rows.append(
                {
                    "session_id": session_id,
                    "kind": kind,
                    "at": t0 + timedelta(seconds=rng.randrange(400)),
                    "source_epoch": epoch,
                    "source_position": position,
                    "payload_json": "{}",
                    "commit_seq": 1,
                    "created_at": t0,
                }
            )
    with engine.begin() as connection:
        connection.execute(insert(SessionProviderFact.__table__), rows)
        # catalogd warms planner statistics at startup; the plan below is the one it gets.
        connection.exec_driver_sql("ANALYZE")

    statements: list[str] = []
    event.listen(engine, "before_cursor_execute", lambda *args: statements.append(args[2]))
    with engine.connect() as connection:
        served = catalog_store._latest_provider_facts_by_session(connection, session_ids=sessions)
        seeks = list(statements)
        assert {
            (session_id, fact["kind"], fact["source_position"]) for session_id, facts in served.items() for fact in facts
        } == _window_reference(connection, sessions)
        plans = [
            str(row)
            for statement in set(seeks)
            for row in connection.exec_driver_sql(
                f"EXPLAIN QUERY PLAN {statement}", ("x", "step.usage", 1, 0)[: statement.count("?")]
            ).all()
        ]
    assert len(seeks) == len(sessions) * len(catalog_store._LATEST_PROVIDER_FACT_LIMITS)
    assert all("ix_session_provider_facts_session_kind_at" in plan for plan in plans if "SEARCH" in plan or "SCAN" in plan), plans
    engine.dispose()


@pytest.mark.asyncio
async def test_header_scope_drops_page_facts_and_keeps_what_the_header_reads(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-header-scope-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        epoch = uuid4()
        t0 = datetime(2026, 11, 1, 10, 0, 0, tzinfo=UTC)
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch)
        payload["session_id"] = str(session_id)
        response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        facts = [
            {"kind": "session.title", "at": t0.isoformat(), "source_position": 1, "payload": {"title": "Named"}},
            {
                "kind": "delegation.scheduled",
                "at": t0.isoformat(),
                "source_position": 2,
                "payload": {"cron_id": "c1", "cron": "*/5 * * * *", "prompt": "check"},
            },
        ]
        for turn in range(300):
            at = (t0 + timedelta(minutes=1 + turn)).isoformat()
            position = 10 + 3 * turn
            facts.append({"kind": "tool.intent", "at": at, "source_position": position, "payload": {"intent": f"step {turn}"}})
            facts.append({"kind": "turn.duration", "at": at, "source_position": position + 1, "payload": {"duration_ms": 1_000 + turn}})
            facts.append(
                {
                    "kind": "turn.end",
                    "at": at,
                    "source_position": position + 2,
                    "payload": {"duration_ms": 1_000 + turn, "outcome": "completed"},
                }
            )
        await stack.catalog.call(
            "session.provider_facts.insert.v2",
            {"session_id": str(session_id), "source_epoch": str(epoch), "provider_facts": facts},
        )

        page = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id)})
        header = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id), "scope": "header"})
        bare = await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id), "scope": "session"})

        def kinds(read):
            counted: dict[str, int] = {}
            for fact in read["provider_facts"]:
                counted[fact["kind"]] = counted.get(fact["kind"], 0) + 1
            return counted

        assert kinds(page) == {"session.title": 1, "delegation.scheduled": 1, "tool.intent": 300, "turn.duration": 300, "turn.end": 300}
        assert kinds(header) == {"session.title": 1, "delegation.scheduled": 1, "turn.duration": 1, "turn.end": 1}
        assert header["media_refs"] == [] and header["input_receipts"] == page["input_receipts"]
        assert header["session"] == page["session"] and header["commit_seq"] == page["commit_seq"]
        # The header's last turn is the page's: the newest end and duration ride both.
        page_facts = provider_facts_from_rows(page["provider_facts"])
        header_facts = provider_facts_from_rows(header["provider_facts"])
        assert last_turn(header_facts, {}) == last_turn(page_facts, {})
        assert set(bare) == {"found", "deleted", "deletion_revision", "session", "commit_seq", "observed_at"}
        assert bare["session"] == page["session"]
        with pytest.raises(CatalogRemoteError) as refused:
            await stack.catalog.call("storage.session.read.v2", {"session_id": str(session_id), "scope": "everything"})
        assert refused.value.code == "invalid_request"
