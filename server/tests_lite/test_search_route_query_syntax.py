"""No user search text can reach FTS5 as syntax or turn into a 503.

The search route maps every searchd error to 503 "The derived search index is
unavailable", so a query like "NOT NULL" used to look like an outage.
"""

from __future__ import annotations

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from pathlib import Path
from uuid import uuid4

import pytest
from fastapi import HTTPException

from tests_lite.test_searchd import _fuzz_queries
from tests_lite.test_searchd import _seal_search_render_objects  # noqa: F401 - autouse fixture
from tests_lite.test_searchd import _index_text
from zerg.catalogd.client import CatalogClient
from zerg.routers import agents_search
from zerg.searchd.server import SearchDaemon
from zerg.searchd.store import SearchStore
from zerg.searchd.store import open_search_database


@pytest.mark.asyncio
async def test_search_route_never_returns_503_for_user_query_syntax(tmp_path, monkeypatch):
    socket_parent = Path("/tmp") / f"lhs-fuzz-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    connection = open_search_database(tmp_path / "search.db")
    session_id = str(uuid4())
    _index_text(SearchStore(connection), session_id=session_id, text="ALTER TABLE users ADD column email NOT NULL OR fail")
    connection.close()
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    monkeypatch.setattr(agents_search, "get_searchd_client", lambda: client)
    try:
        for query in _fuzz_queries(300):
            try:
                await agents_search.search_storage_v2_rows(
                    owner_id=42,
                    query=query,
                    project=None,
                    provider=None,
                    environment=None,
                    days_back=None,
                    limit=10,
                    include_snippets=False,
                )
            except HTTPException as exc:  # pragma: no cover - the failure message names the query
                pytest.fail(f"query {query!r} returned {exc.status_code}: {exc.detail}")
        rows = await agents_search.search_storage_v2_rows(
            owner_id=42,
            query="NOT NULL",
            project=None,
            provider=None,
            environment=None,
            days_back=None,
            limit=10,
            include_snippets=False,
        )
        assert [row["session_id"] for row in rows] == [session_id]
        with pytest.raises(HTTPException) as too_long:
            await agents_search.search_storage_v2_rows(
                owner_id=42,
                query="NOT " * 400,
                project=None,
                provider=None,
                environment=None,
                days_back=None,
                limit=10,
                include_snippets=False,
            )
        assert too_long.value.status_code == 422
    finally:
        await client.close()
        await daemon.close()
        socket_parent.rmdir()
