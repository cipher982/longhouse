"""catalogd's startup statistics refresh gives the single writer back to live writes.

A table-at-a-time ANALYZE held the writer 3.4, 12.6 and 21.4 s on david010 after
a deploy (2026-11-29), and every heartbeat, runtime event and envelope commit
waited behind it. The refresh now runs one index at a time, and SQLite's
progress handler interrupts it the moment live work is queued.
"""

from __future__ import annotations

import asyncio
import threading
from datetime import UTC
from datetime import datetime

from zerg.catalogd.models import MediaObject
from zerg.catalogd.read_deadline import YieldToQueuedWrites
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import PRIMARY
from zerg.catalogd.writer_lanes import WriterLanes


def _store_with_media(tmp_path, name: str = "catalog.db", rows: int = 5_000) -> CatalogStore:
    engine = create_catalog_engine(tmp_path / name)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            MediaObject.__table__.insert(),
            [
                {
                    "media_hash": f"{index:064x}",
                    "state": "present" if index % 3 else "missing",
                    "commit_seq": index,
                    "observed_at": now,
                    "created_at": now,
                    "updated_at": now,
                }
                for index in range(rows)
            ],
        )
    return CatalogStore(engine)


def _stat_rows(store: CatalogStore, table: str) -> set[tuple[str, str]]:
    with store.engine.connect() as connection:
        has_stat = connection.exec_driver_sql("SELECT 1 FROM sqlite_schema WHERE name = 'sqlite_stat1'").first()
        if has_stat is None:
            return set()
        return {
            (str(idx), str(stat)) for idx, stat in connection.exec_driver_sql("SELECT idx, stat FROM sqlite_stat1 WHERE tbl = ?", (table,))
        }


class _FlipAfter:
    """Reports queued live work on exactly the ``fire_on``-th check, as if a write arrived mid-ANALYZE."""

    def __init__(self, fire_on: int) -> None:
        self.calls = 0
        self.fire_on = fire_on

    def __call__(self) -> bool:
        self.calls += 1
        return self.calls == self.fire_on


def test_per_index_passes_write_what_one_table_pass_writes(tmp_path) -> None:
    whole = _store_with_media(tmp_path, "whole.db")
    pieces = _store_with_media(tmp_path, "pieces.db")
    whole.refresh_table_statistics("media_objects")
    targets = pieces.statistics_targets("media_objects")
    assert len(targets) >= 2 and "media_objects" not in targets
    for target in targets:
        assert pieces.analyze_statistics_target(target) == {"analyzed": 1, "yielded": 0}
    assert _stat_rows(pieces, "media_objects") == _stat_rows(whole, "media_objects") != set()
    whole.engine.dispose()
    pieces.engine.dispose()


def test_analyze_yields_to_a_queued_live_write_and_writes_nothing(tmp_path) -> None:
    store = _store_with_media(tmp_path)
    target = store.statistics_targets("media_objects")[0]
    queued = _FlipAfter(fire_on=1)
    assert store.analyze_statistics_target(target, yield_to=YieldToQueuedWrites(queued)) == {"analyzed": 0, "yielded": 1}
    assert queued.calls >= 1
    assert _stat_rows(store, "media_objects") == set()
    # The writer connection is usable at once, and the redo with nothing queued lands.
    assert store.analyze_statistics_target(target, yield_to=YieldToQueuedWrites(lambda: False)) == {"analyzed": 1, "yielded": 0}
    assert {idx for idx, _stat in _stat_rows(store, "media_objects")} == {target}
    store.engine.dispose()


def test_writer_lanes_report_live_work_but_not_derived_work() -> None:
    lanes = WriterLanes(thread_name="test-lanes")
    try:
        release = threading.Event()
        lanes.submit(DERIVED, release.wait)  # occupy the thread
        assert lanes.live_work_waiting() is False
        derived = lanes.submit(DERIVED, lambda: None)
        assert lanes.live_work_waiting() is False
        primary = lanes.submit(PRIMARY, lambda: None)
        assert lanes.live_work_waiting() is True
        release.set()
        primary.result(timeout=5)
        derived.result(timeout=5)
        assert lanes.live_work_waiting() is False
    finally:
        lanes.shutdown()


def test_startup_refresh_redoes_an_interrupted_target_and_counts_the_yield(tmp_path) -> None:
    store = _store_with_media(tmp_path)
    target = store.statistics_targets("media_objects")[0]
    daemon = CatalogDaemon(database_path=tmp_path / "catalog.db", socket_path=tmp_path / "sock" / "c.sock")
    daemon._store = store
    daemon._executor = WriterLanes(thread_name="test-writer")
    # Check 1 is the pre-submit poll, check 2 the first progress-handler call
    # inside the ANALYZE: a live write "arrives" there. Every later check is clear.
    queued = _FlipAfter(fire_on=2)
    daemon._executor.live_work_waiting = queued  # type: ignore[method-assign]
    try:
        assert asyncio.run(daemon._analyze_yielding_to_live_writes(target)) == 1
    finally:
        daemon._executor.shutdown()
    assert {idx for idx, _stat in _stat_rows(store, "media_objects")} == {target}
    store.engine.dispose()
