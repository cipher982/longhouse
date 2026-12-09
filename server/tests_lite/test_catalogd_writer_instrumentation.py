"""The catalogd writer must be able to say who held it and for how long.

Before this existed, a write that waited a second behind bulk ingest was
indistinguishable from an unreachable host -- which is exactly how one was
misdiagnosed as the other. These tests pin the properties that make that
diagnosis possible, not the exact numbers.
"""

from __future__ import annotations

import time

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.server import CatalogWriterStats
from zerg.catalogd.store import CatalogStore


def test_writer_stats_separate_queue_wait_from_execution() -> None:
    """Total time hides the half that matters.

    A caller blocked for a second behind someone else's write and a caller whose
    own write took a second are different defects with different fixes.
    """

    stats = CatalogWriterStats()
    stats.record("commit_raw_object", queue_wait_ms=0.0, exec_ms=900.0)
    stats.record("create_local_launch", queue_wait_ms=880.0, exec_ms=6.0)

    snapshot = stats.snapshot()
    ingest = snapshot["labels"]["commit_raw_object"]
    launch = snapshot["labels"]["create_local_launch"]

    assert ingest["exec_ms"]["p99"] >= 900.0
    assert ingest["queue_wait_ms"]["p99"] == 0.0
    # The launch is the victim, not the cause: cheap to execute, expensive to wait.
    assert launch["exec_ms"]["p99"] <= 10.0
    assert launch["queue_wait_ms"]["p99"] >= 880.0


def test_writer_stats_name_the_operation_holding_the_writer() -> None:
    stats = CatalogWriterStats()
    stats.record_enqueue()
    stats.mark_active("commit_raw_object", 0.0)

    active = stats.snapshot()
    assert active["active_label"] == "commit_raw_object"
    assert active["depth"] == 1

    stats.record("commit_raw_object", 0.0, 5.0)
    stats.record_dequeue()
    settled = stats.snapshot()
    assert settled["active_label"] is None
    assert settled["depth"] == 0
    # Peak depth survives so a burst is still visible after it drains.
    assert settled["peak_depth"] == 1


def test_writer_stats_window_is_bounded() -> None:
    """A daemon runs for weeks; the histogram must not grow with it."""

    stats = CatalogWriterStats()
    for i in range(5_000):
        stats.record("heartbeat", queue_wait_ms=float(i), exec_ms=1.0)

    snapshot = stats.snapshot()
    assert snapshot["labels"]["heartbeat"]["n"] == 5_000
    # Percentiles come from the recent window, so they track current behaviour
    # rather than averaging away a regression with ancient samples.
    assert snapshot["labels"]["heartbeat"]["queue_wait_ms"]["p50"] > 4_000


def test_catalog_engine_sets_cache_and_mmap(tmp_path) -> None:
    """Cache and mmap are opt-in, and that default is a measurement.

    Enabling them (64 MiB cache, 1 GiB mmap) on a 34.9 GB catalog in a 15.6 GB
    VM drove free memory from 2.7 GB to 187 MB, pushed 300 MB to swap, and took
    write p90 from 67 ms to 1027 ms. On a host whose page cache is already
    smaller than the database, both mostly buy eviction. The knobs remain for a
    host with real headroom; shipping them on by default is the regression.
    """

    engine = create_catalog_engine(str(tmp_path / "catalog.db"))
    try:
        with engine.connect() as connection:
            cache_size = connection.exec_driver_sql("PRAGMA cache_size").scalar()
            mmap_size = connection.exec_driver_sql("PRAGMA mmap_size").scalar()
            temp_store = connection.exec_driver_sql("PRAGMA temp_store").scalar()
            journal_mode = connection.exec_driver_sql("PRAGMA journal_mode").scalar()
            synchronous = connection.exec_driver_sql("PRAGMA synchronous").scalar()
    finally:
        engine.dispose()

    assert cache_size == -2000, "SQLite's default; sizing this is a per-host decision"
    assert mmap_size == 0, "mmap maps the main DB while the WAL still uses the pager"
    # temp_store is bounded by the query rather than the catalog, so it carries
    # none of the memory risk the other two did, and it keeps sorts off a data
    # volume whose fsync is 3.81ms.
    assert temp_store == 2  # MEMORY
    # The durability posture must not change while tuning throughput.
    assert journal_mode.lower() == "wal"
    assert synchronous == 1  # NORMAL


def test_cache_and_mmap_are_opt_in_when_a_host_has_headroom(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("CATALOGD_CACHE_SIZE_KIB", "16384")
    monkeypatch.setenv("CATALOGD_MMAP_SIZE_BYTES", str(64 * 1024 * 1024))

    engine = create_catalog_engine(str(tmp_path / "catalog.db"))
    try:
        with engine.connect() as connection:
            cache_size = connection.exec_driver_sql("PRAGMA cache_size").scalar()
            mmap_size = connection.exec_driver_sql("PRAGMA mmap_size").scalar()
    finally:
        engine.dispose()

    assert cache_size == -16384
    assert mmap_size == 64 * 1024 * 1024


def test_truncate_checkpoint_reclaims_the_wal_file(tmp_path) -> None:
    """PASSIVE reuses WAL space but never shrinks the file.

    That is why the dogfood tenant carried a 692 MB WAL long after the burst
    that created it.
    """

    database = tmp_path / "catalog.db"
    engine = create_catalog_engine(str(database))
    store = CatalogStore(engine)
    try:
        with engine.connect() as connection:
            connection.exec_driver_sql("CREATE TABLE blob_rows (id INTEGER PRIMARY KEY, payload TEXT)")
            connection.commit()
            for _ in range(200):
                connection.exec_driver_sql("INSERT INTO blob_rows (payload) VALUES (?)", ("x" * 4096,))
            connection.commit()

        wal = database.with_name(database.name + "-wal")
        grown = wal.stat().st_size
        assert grown > 0

        passive = store.checkpoint_passive()
        assert passive["busy"] == 0
        assert wal.stat().st_size == grown, "PASSIVE is not expected to shrink the file"

        truncated = store.checkpoint_truncate()
        assert truncated["busy"] == 0
        assert wal.stat().st_size < grown
    finally:
        engine.dispose()


def test_truncate_on_the_writer_turn_waits_for_readers_only_briefly(tmp_path) -> None:
    """A continuous import never leaves the log restartable (1.9 GB WAL, 2026-12-08).

    The reclaim then runs on the writer's own turn with a short busy timeout:
    a reader holding the WAL makes it give the turn back as busy at once
    instead of stalling writes for the 5 s connection default, and once the
    reader is gone it truncates the file and leaves the timeout as it was.
    """

    database = tmp_path / "catalog.db"
    engine = create_catalog_engine(str(database))
    store = CatalogStore(engine)
    try:
        with engine.connect() as connection:
            connection.exec_driver_sql("CREATE TABLE blob_rows (id INTEGER PRIMARY KEY, payload TEXT)")
            connection.commit()
            for _ in range(200):
                connection.exec_driver_sql("INSERT INTO blob_rows (payload) VALUES (?)", ("x" * 4096,))
            connection.commit()
        wal = database.with_name(database.name + "-wal")
        grown = wal.stat().st_size

        reader = engine.connect()
        reader.exec_driver_sql("BEGIN")
        reader.exec_driver_sql("SELECT count(*) FROM blob_rows").scalar()
        with engine.connect() as connection:
            connection.exec_driver_sql("INSERT INTO blob_rows (payload) VALUES ('y')")
            connection.commit()
        started = time.monotonic()
        held = store.checkpoint_truncate(busy_timeout_ms=50)
        assert held["busy"] == 1
        assert time.monotonic() - started < 2.0
        reader.rollback()
        reader.close()

        truncated = store.checkpoint_truncate(busy_timeout_ms=50)
        assert truncated["busy"] == 0
        assert wal.stat().st_size < grown
        with engine.connect() as connection:
            assert connection.exec_driver_sql("PRAGMA busy_timeout").scalar() == 5_000
    finally:
        engine.dispose()


def test_checkpoint_reports_its_own_cost(tmp_path) -> None:
    """The result used to be discarded, making starvation unobservable."""

    engine = create_catalog_engine(str(tmp_path / "catalog.db"))
    store = CatalogStore(engine)
    try:
        with engine.connect() as connection:
            connection.exec_driver_sql("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            connection.commit()
        result = store.checkpoint_passive()
    finally:
        engine.dispose()

    assert set(result) == {"busy", "log_frames", "checkpointed_frames"}
    assert all(isinstance(value, int) for value in result.values())


def test_stats_snapshot_is_cheap_enough_to_log_periodically() -> None:
    stats = CatalogWriterStats()
    for i in range(2_000):
        stats.record(f"label_{i % 25}", queue_wait_ms=1.0, exec_ms=2.0)

    started = time.perf_counter()
    snapshot = stats.snapshot()
    elapsed_ms = (time.perf_counter() - started) * 1000.0

    assert len(snapshot["labels"]) == 25
    assert elapsed_ms < 50.0


def test_after_open_reports_the_longest_write_in_the_five_minutes_after_admission_opens(monkeypatch) -> None:
    """A deploy is felt as the writer held right after reopen, so that window is reported per restart."""

    from zerg.catalogd import writer_stats

    clock = {"now": 1_000.0}
    monkeypatch.setattr(writer_stats.time, "time", lambda: clock["now"])
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    stats = CatalogWriterStats()
    assert stats.snapshot()["after_open"] is None  # a candidate before reopen has no window yet

    stats.record("drain_write", queue_wait_ms=0.0, exec_ms=9_000.0)  # before the open: not counted
    clock["now"] = 1_010.0
    stats.open_admission()
    clock["now"] = 1_020.0
    stats.record("prune_heartbeat_stamps", queue_wait_ms=0.0, exec_ms=6_500.0)
    clock["now"] = 1_021.0
    stats.record("commit_raw_object", queue_wait_ms=0.0, exec_ms=40.0)
    after = stats.snapshot()["after_open"]
    assert after["opened_at"] == 1_010.0 and not after["complete"]
    assert after["max_exec_ms"] == 6_500.0 and after["max_label"] == "prune_heartbeat_stamps"
    assert after["writes"] == 2 and after["holds_over_5s"] == 1 and after["held_ms"] == 6_540.0

    clock["now"] = 1_400.0
    stats.record("prune_heartbeat_stamps", queue_wait_ms=0.0, exec_ms=30_000.0)  # started after the window
    after = stats.snapshot()["after_open"]
    assert after["complete"] and after["max_exec_ms"] == 6_500.0 and after["writes"] == 2


def test_after_open_starts_at_construction_when_admission_starts_open(monkeypatch) -> None:
    monkeypatch.delenv("LONGHOUSE_DEPLOYMENT_PENDING", raising=False)
    stats = CatalogWriterStats()
    opened = stats.snapshot()["after_open"]["opened_at"]
    stats.open_admission()  # already open: the window does not restart
    assert stats.snapshot()["after_open"]["opened_at"] == opened
