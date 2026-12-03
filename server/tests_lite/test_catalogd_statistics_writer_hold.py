"""catalogd's startup statistics refresh holds the single writer only for cached work.

The runtime's SQLite is built with STAT4, and there ANALYZE of an index counts
every entry of it in one VDBE instruction before its sampled walk. Cold, that
count held the writer 37 s for one render_objects index on david010
(2026-12-03); the progress-handler yield that was meant to cut it never ran,
because SQLite calls the handler between instructions. The refresh now reads
each whole index on a read snapshot right before analyzing it, so the count
under the write lock runs from the OS cache. CI's stdlib SQLite has no STAT4
and samples cheaply either way, so these tests pin the shape of the work, not
its timing.
"""

from __future__ import annotations

import asyncio
from datetime import UTC
from datetime import datetime

from zerg.catalogd.models import MediaObject
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.writer_lanes import WriterLanes

_ROWS = 5_000


def _store_with_media(tmp_path, name: str = "catalog.db") -> CatalogStore:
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
                for index in range(_ROWS)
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


def test_per_index_passes_write_what_one_table_pass_writes(tmp_path) -> None:
    whole = _store_with_media(tmp_path, "whole.db")
    pieces = _store_with_media(tmp_path, "pieces.db")
    whole.refresh_table_statistics("media_objects")
    targets = pieces.statistics_targets("media_objects")
    assert len(targets) >= 2 and "media_objects" not in targets
    for target in targets:
        pieces.analyze_statistics_target(target)
    assert _stat_rows(pieces, "media_objects") == _stat_rows(whole, "media_objects") != set()
    whole.engine.dispose()
    pieces.engine.dispose()


def test_the_warm_reads_every_entry_the_stat4_count_reads(tmp_path) -> None:
    """Not the first 1,100 entries: the old warm read only what a sample reads, and the count ran cold."""

    store = _store_with_media(tmp_path)
    for target in store.statistics_targets("media_objects"):
        assert store.warm_statistics_target("media_objects", target) == _ROWS
    # An index-less table is its own target, counted whole.
    assert store.statistics_targets("catalog_meta") == ["catalog_meta"]
    with store.engine.connect() as connection:
        meta_rows = connection.exec_driver_sql("SELECT count(*) FROM catalog_meta").scalar_one()
    assert store.warm_statistics_target("catalog_meta", "catalog_meta") == meta_rows
    store.engine.dispose()


def test_a_partial_index_warm_reads_only_its_entries(tmp_path) -> None:
    store = _store_with_media(tmp_path)
    with store.engine.begin() as connection:
        connection.exec_driver_sql("CREATE INDEX ix_test_missing_media ON media_objects (commit_seq) WHERE state = 'missing'")
    assert store.warm_statistics_target("media_objects", "ix_test_missing_media") == len(range(0, _ROWS, 3))
    store.engine.dispose()


def test_startup_refresh_warms_each_index_right_before_analyzing_it(tmp_path) -> None:
    store = _store_with_media(tmp_path)
    calls: list[tuple[str, str]] = []
    warm, analyze, stamp = store.warm_statistics_target, store.analyze_statistics_target, store.stamp_table_statistics

    def warm_statistics_target(table, target):
        calls.append(("warm", target))
        return warm(table, target)

    def analyze_statistics_target(target):
        calls.append(("analyze", target))
        return analyze(target)

    def stamp_table_statistics(table, now=None):
        calls.append(("stamp", table))
        return stamp(table, now)

    store.warm_statistics_target = warm_statistics_target  # type: ignore[method-assign]
    store.analyze_statistics_target = analyze_statistics_target  # type: ignore[method-assign]
    store.stamp_table_statistics = stamp_table_statistics  # type: ignore[method-assign]
    daemon = CatalogDaemon(database_path=tmp_path / "catalog.db", socket_path=tmp_path / "sock" / "c.sock")
    daemon._store = store
    daemon._executor = WriterLanes(thread_name="test-writer")
    try:
        asyncio.run(daemon._refresh_planner_statistics())
    finally:
        daemon._executor.shutdown()

    targets = store.statistics_targets("media_objects")
    start = calls.index(("warm", targets[0]))
    expected = [step for target in targets for step in (("warm", target), ("analyze", target))] + [("stamp", "media_objects")]
    assert calls[start : start + len(expected)] == expected
    assert {idx for idx, _stat in _stat_rows(store, "media_objects")} == set(targets)
    assert "media_objects" in store.planner_statistics_refreshed()
    store.engine.dispose()
