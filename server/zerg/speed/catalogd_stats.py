"""catalogd writer stats in the server's Prometheus registry.

catalogd is its own process, so its single-writer queue wait and execution
time never reach the server registry on their own. The ``writer.stats.v2`` RPC
returns cumulative bucket counts (same log-spaced bounds as every other
latency histogram) plus the live depth and admission counters. This module
keeps the last answer and exposes it through a custom collector, so
``/metrics`` (Grafana) and the speed ledger read catalogd like any other
histogram. The answer is refreshed by the ledger once a minute and by every
``/metrics`` scrape; a collect never does I/O.
"""

from __future__ import annotations

import logging
import threading
import time
from typing import Any

logger = logging.getLogger(__name__)

WRITER_STATS_METHOD = "writer.stats.v2"
_STATS_TIMEOUT_SECONDS = 0.5

_lock = threading.Lock()
_snapshot: dict[str, Any] | None = None
_snapshot_at: float | None = None


def update_catalogd_stats(result: dict[str, Any]) -> None:
    global _snapshot, _snapshot_at
    if not isinstance(result, dict) or not isinstance(result.get("writer"), dict):
        return
    with _lock:
        _snapshot = result
        _snapshot_at = time.time()


def catalogd_stats() -> tuple[dict[str, Any] | None, float | None]:
    with _lock:
        return _snapshot, _snapshot_at


def catalogd_boot_id() -> str | None:
    snapshot, _at = catalogd_stats()
    if snapshot is None:
        return None
    return str(snapshot.get("runtime_boot_id") or snapshot.get("pid") or "") or None


async def refresh_catalogd_stats() -> dict[str, Any] | None:
    """Ask catalogd for its writer stats (async callers). Never raises."""

    from zerg.services.catalogd_supervisor import get_catalogd_client

    client = get_catalogd_client()
    if client is None:
        return None
    try:
        result = await client.call(WRITER_STATS_METHOD, {}, timeout_seconds=_STATS_TIMEOUT_SECONDS)
    except Exception:
        logger.debug("catalogd writer stats unavailable", exc_info=True)
        return None
    update_catalogd_stats(result)
    return result


def refresh_catalogd_stats_sync() -> dict[str, Any] | None:
    """Same, for sync callers in a worker thread (the /metrics route). Never raises."""

    from zerg.catalogd.client import call_catalogd_sync
    from zerg.services.catalogd_supervisor import catalogd_paths

    try:
        _database_path, socket_path = catalogd_paths()
        result = call_catalogd_sync(socket_path, WRITER_STATS_METHOD, timeout_seconds=_STATS_TIMEOUT_SECONDS)
    except Exception:
        logger.debug("catalogd writer stats unavailable", exc_info=True)
        return None
    update_catalogd_stats(result)
    return result


def _cumulative_buckets(bounds: list, counts: list) -> list[tuple[str, int]] | None:
    """Per-bucket counts (last one the overflow) as Prometheus cumulative buckets."""
    if len(counts) != len(bounds) + 1:
        return None
    cumulative = 0
    buckets = []
    for bound, count in zip([*bounds, float("inf")], counts, strict=True):
        cumulative += int(count)
        buckets.append(("+Inf" if bound == float("inf") else repr(float(bound)), cumulative))
    return buckets


class CatalogdWriterCollector:
    """Yields the cached catalogd writer histograms and gauges."""

    def collect(self):
        from prometheus_client.core import CounterMetricFamily
        from prometheus_client.core import GaugeMetricFamily
        from prometheus_client.core import HistogramMetricFamily

        snapshot, _at = catalogd_stats()
        if snapshot is None:
            return
        histograms = snapshot.get("histograms") or {}
        for key, name, documentation in (
            ("queue_wait", "catalog_writer_queue_wait_seconds", "catalogd single-writer queue wait before execution"),
            ("exec", "catalog_writer_exec_seconds", "catalogd single-writer execution time"),
        ):
            histogram = histograms.get(key)
            if not isinstance(histogram, dict):
                continue
            buckets = _cumulative_buckets(histogram.get("bounds") or [], histogram.get("counts") or [])
            if buckets is None:
                continue
            yield HistogramMetricFamily(name, documentation, buckets=buckets, sum_value=float(histogram.get("sum") or 0.0))
        by_label = histograms.get("exec_by_label")
        exec_bounds = (histograms.get("exec") or {}).get("bounds") or []
        if isinstance(by_label, dict) and exec_bounds:
            family = HistogramMetricFamily(
                "catalog_writer_label_exec_seconds", "catalogd single-writer execution time by write label", labels=["label"]
            )
            for label, histogram in sorted(by_label.items()):
                buckets = _cumulative_buckets(exec_bounds, (histogram or {}).get("counts") or [])
                if buckets is not None:
                    family.add_metric([str(label)], buckets, float(histogram.get("sum") or 0.0))
            yield family
        writer = snapshot.get("writer") or {}
        for field, documentation in (
            ("depth", "catalogd writer queue depth"),
            ("peak_depth", "catalogd writer peak queue depth since start"),
            ("active_age_ms", "Age of the write currently holding the catalogd writer (ms)"),
        ):
            gauge = GaugeMetricFamily(f"longhouse_catalog_writer_{field}", documentation)
            gauge.add_metric([], float(writer.get(field) or 0))
            yield gauge
        accepting = GaugeMetricFamily("longhouse_catalog_writer_accepting", "Whether catalogd admits writes (1/0)")
        accepting.add_metric([], 1.0 if writer.get("accepting") else 0.0)
        yield accepting
        for field, documentation in (
            ("rejected_busy", "Writes catalogd refused because its queue was full"),
            ("expired_before_execution", "Writes that expired while waiting in the catalogd queue"),
        ):
            counter = CounterMetricFamily(f"longhouse_catalog_writer_{field}", documentation)
            counter.add_metric([], float(writer.get(field) or 0))
            yield counter


_collector = CatalogdWriterCollector()
_registered = False


def register_catalogd_collector(registry: Any = None) -> None:
    global _registered
    if _registered and registry is None:
        return
    if registry is None:
        from prometheus_client import REGISTRY

        registry = REGISTRY
        _registered = True
    registry.register(_collector)
