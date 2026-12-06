"""A first import of years of history: resumable, duplicate-free, and polite to live work.

The engine ships a big backlog on its repair lane. If the laptop sleeps or the
engine restarts mid-import it re-sends what it has not heard acknowledged, so
the catalog must accept an exact replay without a second raw object. And while
the import runs, a live session's commit must not queue behind it.
"""

from __future__ import annotations

import asyncio
import threading
import time
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy import func
from sqlalchemy import select
from sqlalchemy.orm import Session

from tests_lite.test_catalogd_storage_v2 import _epoch_params
from tests_lite.test_catalogd_storage_v2 import _raw_params
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import RawObject
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.writer_lanes import HISTORY


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-import-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _history_commit(epoch, session_id, start, end, now, source="old.jsonl"):
    params = _raw_params(
        epoch=epoch,
        session_id=session_id,
        start=start,
        end=end,
        records=(b"x" * (end - start),),
        sealed_at=now,
        opaque_source_id=source,
    )
    params["ingest_lane"] = "repair"
    return params


@pytest.mark.asyncio
async def test_a_restarted_import_resends_acknowledged_envelopes_without_duplicates(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=15.0)
    epoch = uuid4()
    session_id = uuid4()
    try:
        await client.call("storage.source_epoch.open.v2", {**_epoch_params(epoch=epoch, opened_at=now), "opaque_source_id": "old.jsonl"})
        ranges = [(0, 6), (6, 12), (12, 18)]
        first_run = [
            await client.call("storage.raw_object.commit.v2", _history_commit(epoch, session_id, s, e, now)) for s, e in ranges[:2]
        ]
        assert [item["created"] for item in first_run] == [True, True]

        # The laptop slept before the engine recorded the acknowledgements: after
        # waking it sends the whole source again from its last durable cursor.
        second_run = [await client.call("storage.raw_object.commit.v2", _history_commit(epoch, session_id, s, e, now)) for s, e in ranges]
        assert [item.get("exact_replay") is True for item in second_run] == [True, True, False]
        assert second_run[2]["created"] is True
        assert [item["receipt"] for item in second_run[:2]] == [item["receipt"] for item in first_run]
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        assert db.execute(select(func.count()).select_from(RawObject)).scalar_one() == 3
    engine.dispose()


@pytest.mark.asyncio
async def test_a_live_commit_overtakes_queued_backfill_commits(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=15.0)
    old_epoch, live_epoch = uuid4(), uuid4()
    entered, release = threading.Event(), threading.Event()

    def hold_writer():
        entered.set()
        assert release.wait(timeout=10)

    holder = None
    try:
        await client.call(
            "storage.source_epoch.open.v2", {**_epoch_params(epoch=old_epoch, opened_at=now), "opaque_source_id": "old.jsonl"}
        )
        await client.call(
            "storage.source_epoch.open.v2", {**_epoch_params(epoch=live_epoch, opened_at=now), "opaque_source_id": "live.jsonl"}
        )
        holder = asyncio.create_task(daemon._run_store(hold_writer))
        assert await asyncio.to_thread(entered.wait, 5)

        backfill = [
            asyncio.create_task(
                client.call("storage.raw_object.commit.v2", _history_commit(old_epoch, uuid4(), 0, 6, now, source="old.jsonl"))
            )
            for _ in range(3)
        ]
        await asyncio.sleep(0.2)
        assert daemon._writer_stats.snapshot()["history_depth"] == 3
        live_params = _raw_params(
            epoch=live_epoch,
            session_id=uuid4(),
            start=0,
            end=6,
            records=(b"live!!",),
            sealed_at=now,
            opaque_source_id="live.jsonl",
        )
        live = asyncio.create_task(client.call("storage.raw_object.commit.v2", live_params))
        await asyncio.sleep(0.2)
        release.set()
        live_result = await asyncio.wait_for(live, 10)
        backfill_results = await asyncio.wait_for(asyncio.gather(*backfill), 10)
        # The live commit was sent last and still took the earliest catalog sequence.
        live_seq = int(live_result["receipt"]["commit_seq"])
        assert all(live_seq < int(item["receipt"]["commit_seq"]) for item in backfill_results)
    finally:
        release.set()
        if holder is not None:
            await holder
        await client.close()
        await daemon.close()
    assert HISTORY == "history"


@pytest.mark.asyncio
async def test_a_large_import_leaves_live_commits_fast_and_loses_nothing(daemon_paths):
    """600 old sessions shipped flat out while a live session keeps committing."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=30.0)
    live_epoch = uuid4()
    backfill_count, live_count = 600, 20
    try:
        await client.call(
            "storage.source_epoch.open.v2", {**_epoch_params(epoch=live_epoch, opened_at=now), "opaque_source_id": "live.jsonl"}
        )
        live_session = uuid4()
        slots = asyncio.Semaphore(24)
        refused = 0

        async def backfill(index):
            nonlocal refused
            async with slots:
                # Each old transcript file is its own source with its own epoch.
                epoch, source = uuid4(), f"old-{index}.jsonl"
                await client.call("storage.source_epoch.open.v2", {**_epoch_params(epoch=epoch, opened_at=now), "opaque_source_id": source})
                while True:
                    try:
                        return await client.call(
                            "storage.raw_object.commit.v2", _history_commit(epoch, uuid4(), 0, 6 + (index % 5), now, source=source)
                        )
                    except CatalogRemoteError as exc:
                        # The host answers a full backfill lane with a retry hint; the engine waits and resends.
                        assert exc.code == "resource_exhausted" and exc.retryable
                        refused += 1
                        await asyncio.sleep(0.02)

        async def live_commit(index):
            params = _raw_params(
                epoch=live_epoch,
                session_id=live_session,
                start=index * 6,
                end=index * 6 + 6,
                records=(f"live{index:02d}".encode(),),
                sealed_at=now,
                opaque_source_id="live.jsonl",
            )
            started = time.perf_counter()
            await client.call("storage.raw_object.commit.v2", params)
            return time.perf_counter() - started

        import_task = asyncio.gather(*(backfill(i) for i in range(backfill_count)))
        await asyncio.sleep(0.1)
        live_latencies = []
        for index in range(live_count):
            live_latencies.append(await live_commit(index))
            await asyncio.sleep(0.02)
        results = await import_task
        # Every old session landed once, and no live commit was ever refused (it would have raised).
        assert len(results) == backfill_count and all(item["created"] for item in results)
        median = sorted(live_latencies)[len(live_latencies) // 2]
        print(
            f"import sim: {backfill_count} backfill commits ({refused} refusals), live commit median {median * 1000:.0f} ms max {max(live_latencies) * 1000:.0f} ms"
        )
        assert max(live_latencies) < 2.0, f"live commits waited {max(live_latencies):.2f}s behind the import"
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        assert db.execute(select(func.count()).select_from(RawObject)).scalar_one() == backfill_count + live_count
    engine.dispose()
