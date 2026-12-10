"""Merge ``speed.db`` minute rows back into histograms and percentiles."""

from __future__ import annotations

import math
from collections.abc import Iterable
from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field

from zerg.speed.slos import ROUTE_METRIC
from zerg.speed.slos import RouteGroup
from zerg.speed.slos import SpeedSlo

WINDOWS_SECONDS = {"1h": 3600, "24h": 24 * 3600, "7d": 7 * 24 * 3600}
SELFCHECK_WINDOW = "1h"
SELFCHECK_MIN_SAMPLES = 20

Row = tuple[str, dict[str, str], dict[str, int], int, float]


@dataclass
class MergedHistogram:
    buckets: dict[str, int] = field(default_factory=dict)  # upper bound text -> count
    count: int = 0
    sum: float = 0.0

    def add(self, buckets: Mapping[str, int], count: int, total: float) -> None:
        for le, n in buckets.items():
            self.buckets[le] = self.buckets.get(le, 0) + n
        self.count += count
        self.sum += total

    def quantile_seconds(self, q: float) -> float | None:
        """Interpolated quantile. Geometric within a bucket, since the bounds are log-spaced."""

        if self.count <= 0:
            return None
        ordered = sorted(self.buckets.items(), key=lambda item: float(item[0]))
        rank = q * self.count
        cumulative = 0
        lower = 0.0
        for le, n in ordered:
            upper = float(le)
            if n > 0 and cumulative + n >= rank:
                if math.isinf(upper):
                    return lower  # above the top bound: report the bound
                fraction = (rank - cumulative) / n
                if lower <= 0.0:
                    return upper * fraction
                return lower * (upper / lower) ** fraction
            cumulative += n
            if not math.isinf(upper):
                lower = upper
        return lower

    def quantile_ms(self, q: float) -> float | None:
        seconds = self.quantile_seconds(q)
        return None if seconds is None else round(seconds * 1000.0, 1)

    def reported_ms(self, q: float) -> float | None:
        """``quantile_ms`` once there are enough samples for it to mean something, else None.

        A percentile is reported when on average at least one sample lies at or
        above it: n >= 1 / (1 - q), so p50 needs 2, p95 20 and p99 100. Below
        that the interpolated value is one bucket's guess (an LCP "p95" from
        three page loads), and /speed shows the sample count instead.
        """
        if self.count < min_samples_for(q):
            return None
        return self.quantile_ms(q)

    def count_above(self, bound: float) -> int:
        """Samples above ``bound``, which must be one of the bucket bounds: every bucket whose upper bound exceeds it."""
        return sum(n for le, n in self.buckets.items() if float(le) > bound)


def min_samples_for(q: float) -> int:
    return math.ceil(round(1.0 / (1.0 - q), 6))


def labels_match(labels: Mapping[str, str], wanted: Mapping[str, str]) -> bool:
    return all(labels.get(key) == value for key, value in wanted.items())


def merge(
    rows: Iterable[Row], metric: str, wanted: Mapping[str, str] | None = None, *, route_group: RouteGroup | None = None
) -> MergedHistogram:
    merged = MergedHistogram()
    for row_metric, labels, buckets, count, total in rows:
        if row_metric != metric or not labels_match(labels, wanted or {}):
            continue
        if route_group is not None and not route_group.matches(labels.get("route", "")):
            continue
        merged.add(buckets, count, total)
    return merged


def group_by(rows: Iterable[Row], metric: str, keys: tuple[str, ...]) -> dict[tuple[str, ...], MergedHistogram]:
    groups: dict[tuple[str, ...], MergedHistogram] = {}
    for row_metric, labels, buckets, count, total in rows:
        if row_metric != metric:
            continue
        key = tuple(labels.get(name, "") for name in keys)
        groups.setdefault(key, MergedHistogram()).add(buckets, count, total)
    return groups


def slo_result(slo: SpeedSlo, rows: Iterable[Row]) -> dict:
    merged = merge(rows, slo.metric, slo.labels, route_group=slo.route_group)
    value = merged.reported_ms(slo.percentile / 100.0)
    if merged.count < slo.min_samples or value is None:
        status = "no_data"
    elif value <= slo.target_ms:
        status = "pass"
    else:
        status = "fail"
    return {
        "id": slo.id,
        "title": slo.title,
        "description": slo.description,
        "metric": slo.metric,
        "labels": dict(slo.labels),
        "route_group": slo.route_group.id if slo.route_group is not None else None,
        "percentile": slo.percentile,
        "target_ms": slo.target_ms,
        "min_samples": slo.min_samples,
        "diagnostic": slo.diagnostic,
        "n": merged.count,
        "p50_ms": merged.reported_ms(0.50),
        "p95_ms": merged.reported_ms(0.95),
        "p99_ms": merged.reported_ms(0.99),
        "value_ms": value,
        "status": status,
    }


_WRITE_METHODS = frozenset({"POST", "PUT", "PATCH"})


def unmatched_write_2xx_count(rows: Iterable[Row]) -> int:
    """Count 2xx write requests labelled route='unmatched' in the window.

    Static files only answer GET/HEAD, so a 2xx POST/PUT/PATCH should always
    carry a matched FastAPI route template. A sustained count means middleware
    hid scope['route'] from RequestMetricsMiddleware (e.g. by copying scope).
    """
    return sum(
        count
        for row_metric, labels, _buckets, count, _total in rows
        if row_metric == ROUTE_METRIC
        and labels.get("route") == "unmatched"
        and labels.get("status_class") == "2xx"
        and labels.get("method") in _WRITE_METHODS
    )


def speed_verdict(slos: Iterable[SpeedSlo], rows: list[Row]) -> dict:
    """Selfcheck verdict: a non-diagnostic SLO whose 1 h value is over target with n >= 20 fails."""

    results = [slo_result(slo, rows) for slo in slos if not slo.diagnostic]
    failures = [
        {"id": result["id"], "value_ms": result["value_ms"], "target_ms": result["target_ms"], "n": result["n"]}
        for result in results
        if result["status"] == "fail" and result["n"] >= SELFCHECK_MIN_SAMPLES
    ]
    unmatched_writes = unmatched_write_2xx_count(rows)
    if unmatched_writes >= SELFCHECK_MIN_SAMPLES:
        failures.append({"id": "http_route_labeling", "n": unmatched_writes})
    return {
        "ok": not failures,
        "window": SELFCHECK_WINDOW,
        "unmatched_write_2xx": unmatched_writes,
        "failures": failures,
        "slos": [
            {
                "id": result["id"],
                "status": result["status"],
                "value_ms": result["value_ms"],
                "target_ms": result["target_ms"],
                "n": result["n"],
            }
            for result in results
        ],
    }
