"""Focused contract coverage for catalogd writer telemetry."""

from __future__ import annotations

from zerg.catalogd.server import CatalogWriterStats


def test_writer_stats_exports_bounded_series_and_cumulative_cost() -> None:
    stats = CatalogWriterStats()
    stats.record("ingest", queue_wait_ms=3.0, exec_ms=8.0)
    stats.record("ingest", queue_wait_ms=5.0, exec_ms=12.0)

    label = stats.snapshot()["labels"]["ingest"]

    assert label["n"] == 2
    assert label["total_exec_ms"] == 20.0
    assert label["queue_wait_ms"]["p95"] == 5.0
    assert label["exec_ms"]["p99"] == 12.0


def test_writer_stats_does_not_grow_histograms_with_daemon_lifetime() -> None:
    stats = CatalogWriterStats()
    for _ in range(1_000):
        stats.record("heartbeat", queue_wait_ms=1.0, exec_ms=2.0)

    label = stats.snapshot()["labels"]["heartbeat"]

    assert label["n"] == 1_000
    assert label["total_exec_ms"] == 2_000.0
    assert label["exec_ms"]["p50"] == 2.0


def test_writer_stats_histograms_bucket_every_write_on_the_shared_bounds() -> None:
    from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS

    stats = CatalogWriterStats()
    stats.record("ingest", queue_wait_ms=2.0, exec_ms=0.5)
    stats.record("heartbeat", queue_wait_ms=90_000.0, exec_ms=1.0)

    histograms = stats.histograms()
    queue_wait = histograms["queue_wait"]
    assert queue_wait["bounds"] == list(LATENCY_BUCKETS_SECONDS)
    # One bucket per bound plus the overflow above 60 s.
    assert len(queue_wait["counts"]) == len(LATENCY_BUCKETS_SECONDS) + 1
    assert queue_wait["counts"][LATENCY_BUCKETS_SECONDS.index(0.0022)] == 1
    assert queue_wait["counts"][-1] == 1
    assert queue_wait["sum"] == 90.002
    assert histograms["exec"]["counts"][0] == 2  # both under 1 ms


def test_writer_stats_keep_an_exec_histogram_per_label_for_windowed_ranking() -> None:
    from prometheus_client import CollectorRegistry

    from zerg.speed import catalogd_stats
    from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS

    stats = CatalogWriterStats()
    stats.record("apply_machine_heartbeat", queue_wait_ms=1.0, exec_ms=500.0)
    stats.record("apply_machine_heartbeat", queue_wait_ms=1.0, exec_ms=2.0)
    stats.record("commit_raw_object", queue_wait_ms=1.0, exec_ms=0.5)

    by_label = stats.histograms()["exec_by_label"]
    assert set(by_label) == {"apply_machine_heartbeat", "commit_raw_object"}
    heartbeat = by_label["apply_machine_heartbeat"]
    assert len(heartbeat["counts"]) == len(LATENCY_BUCKETS_SECONDS) + 1
    assert sum(heartbeat["counts"]) == 2 and heartbeat["sum"] == 0.502

    # The server's collector turns them into one labelled histogram family.
    previous = catalogd_stats.catalogd_stats()
    try:
        catalogd_stats.update_catalogd_stats({"writer": stats.snapshot(), "histograms": stats.histograms()})
        registry = CollectorRegistry()
        catalogd_stats.register_catalogd_collector(registry)
        assert registry.get_sample_value("catalog_writer_label_exec_seconds_count", {"label": "apply_machine_heartbeat"}) == 2
        assert registry.get_sample_value("catalog_writer_label_exec_seconds_sum", {"label": "commit_raw_object"}) == 0.0005
    finally:
        catalogd_stats._snapshot, catalogd_stats._snapshot_at = previous
