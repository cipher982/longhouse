"""No user search text can reach FTS5 as syntax or turn into a 503."""

from __future__ import annotations

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import hashlib
import random
from pathlib import Path
from uuid import uuid4

import pytest
from fastapi import HTTPException

from tests_lite.live_catalog_harness import RustSearchDaemon as SearchDaemon
from zerg.catalogd.client import CatalogClient
from zerg.routers import agents_search
from zerg.searchd.constants import object_set_hash


def _fuzz_queries(count: int) -> list[str]:
    rng = random.Random(20261212)
    tokens = [
        "NOT",
        "NULL",
        "AND",
        "OR",
        "NEAR",
        "foo",
        "bar",
        "col:val",
        '"unclosed',
        "(paren",
        ")",
        "*",
        "^",
        "-dash",
        "+plus",
        "a/b.py",
        "café",
        "   ",
    ]
    out = ["NOT NULL", 'foo "bar', "AND OR NOT", "(((test", "NEAR/3 x", "*", "^foo"]
    while len(out) < count:
        k = rng.randint(1, 5)
        out.append(" ".join(rng.choice(tokens) for _ in range(k)))
    return out[:count]


@pytest.mark.asyncio
async def test_search_route_never_returns_503_for_user_query_syntax(tmp_path, monkeypatch):
    socket_parent = Path("/tmp") / f"lhs-fuzz-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"fuzz-obj").hexdigest()
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    monkeypatch.setattr(agents_search, "get_searchd_client", lambda: client)
    try:
        await client.call(
            "search.index.object.v2",
            {
                "session_id": session_id,
                "generation_id": generation_id,
                "object_id": object_id,
                "desired_revision": 1,
                "provider": "codex",
                "machine_id": "cinder",
                "project": "longhouse",
                "environment": "local",
                "cwd": "/work/longhouse",
                "git_repo": "cipher982/longhouse",
                "opaque_source_id": "fuzz.jsonl",
                "source_epoch": str(uuid4()),
                "records": [
                    {
                        "event_id": "ev-1",
                        "record_ordinal": 0,
                        "order_time_us": 1_700_000_000_000_000,
                        "source_position": 0,
                        "event_subordinal": 0,
                        "role": "user",
                        "interaction_kind": None,
                        "content_text": "ALTER TABLE users ADD column email NOT NULL OR fail",
                        "tool_name": None,
                        "tool_input_text": None,
                        "tool_output_text": None,
                        "tool_call_id": None,
                        "thread_id": None,
                        "branch_kind": "primary",
                    }
                ],
            },
        )
        await client.call(
            "search.index.publish.v2",
            {
                "session_id": session_id,
                "generation_id": generation_id,
                "owner_id": "42",
                "desired_revision": 1,
                "object_count": 1,
                "object_set_hash": object_set_hash([object_id]),
                "event_count": 1,
                "project": "longhouse",
                "provider": "codex",
                "environment": "local",
                "device_id": "cinder",
                "cwd": "/work/longhouse",
                "git_repo": "cipher982/longhouse",
                "started_at": "2026-06-15T16:00:00+00:00",
            },
        )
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
        for child in socket_parent.iterdir():
            child.unlink(missing_ok=True)
        socket_parent.rmdir()
