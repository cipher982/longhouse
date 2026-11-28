"""Build the GET /api/speed report and the selfcheck speed verdict."""

from __future__ import annotations

import logging
import time
from datetime import timedelta
from typing import Any

from zerg.speed.ledger import get_speed_store
from zerg.speed.query import SELFCHECK_WINDOW
from zerg.speed.query import WINDOWS_SECONDS
from zerg.speed.query import MergedHistogram
from zerg.speed.query import group_by
from zerg.speed.query import merge
from zerg.speed.query import slo_result
from zerg.speed.query import speed_verdict
from zerg.speed.slos import load_slos

logger = logging.getLogger(__name__)

ROUTE_LIMIT = 50
EXEMPLAR_LIMIT = 20
WRITER_LABEL_LIMIT = 5
_VITALS_MS = ("LCP", "INP", "TTFB")


def _since_minute(window: str, now: float) -> int:
    return int(now // 60) * 60 - WINDOWS_SECONDS[window]


def _rows(window: str, now: float) -> list:
    store = get_speed_store()
    if store is None:
        return []
    return store.read_merged(since_minute=_since_minute(window, now))


def speed_selfcheck(*, now: float | None = None) -> dict[str, Any]:
    """The selfcheck verdict over the last hour. Sync: call from a worker thread."""

    now = time.time() if now is None else now
    store = get_speed_store()
    if store is None:
        return {"ok": True, "available": False, "window": SELFCHECK_WINDOW, "failures": [], "slos": []}
    try:
        verdict = speed_verdict(load_slos(), _rows(SELFCHECK_WINDOW, now))
    except Exception:
        logger.exception("speed selfcheck failed")
        return {"ok": False, "available": False, "window": SELFCHECK_WINDOW, "failures": [{"id": "speed_ledger_unreadable"}], "slos": []}
    return {**verdict, "available": True}


def _percentiles(merged: MergedHistogram) -> dict[str, Any]:
    return {
        "n": merged.count,
        "p50_ms": merged.quantile_ms(0.50),
        "p95_ms": merged.quantile_ms(0.95),
        "p99_ms": merged.quantile_ms(0.99),
    }


def _hop(hop: str, title: str, source: str, merged: MergedHistogram, *, diagnostic: bool = False) -> dict[str, Any]:
    return {
        "hop": hop,
        "title": title,
        "source": source,
        "n": merged.count,
        "p50_ms": merged.quantile_ms(0.50),
        "p95_ms": merged.quantile_ms(0.95),
        "diagnostic": diagnostic,
    }


def machine_ship_hop(*, owner_id: int) -> dict[str, Any]:
    """Worst machine's engine-reported ship latency (1 h rolling, from heartbeats)."""

    from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows
    from zerg.services.catalog_read_gateway import CatalogReadError
    from zerg.services.catalog_read_gateway import machine_heartbeats
    from zerg.utils.time import utc_now

    hop = {
        "hop": "machine_ship",
        "title": "Machine ship",
        "source": "engine heartbeat, 1 h rolling, worst machine",
        "n": None,
        "p50_ms": None,
        "p95_ms": None,
        "diagnostic": False,
    }
    try:
        payload = machine_heartbeats(
            owner_id=owner_id,
            device_id=None,
            recent_after=(utc_now() - timedelta(hours=1)).isoformat(),
            limit=100,
        )
    except CatalogReadError:
        return hop
    summaries, _total = machine_transport_health_from_catalog_rows(
        payload.get("heartbeats", []), status=None, stale_after_seconds=3600, limit=100
    )
    p50s = [s.ship_latency_p50_ms_1h for s in summaries if s.ship_latency_p50_ms_1h is not None]
    p95s = [s.ship_latency_p95_ms_1h for s in summaries if s.ship_latency_p95_ms_1h is not None]
    if p95s:
        hop.update({"n": len(p95s), "p50_ms": float(max(p50s)) if p50s else None, "p95_ms": float(max(p95s))})
    return hop


def _routes(rows: list, window_seconds: int) -> list[dict[str, Any]]:
    by_status = group_by(rows, "http_request_seconds", ("route", "method", "status_class"))
    routes: dict[tuple[str, str], dict[str, Any]] = {}
    for (route, method, status_class), merged in by_status.items():
        entry = routes.setdefault((route, method), {"merged": MergedHistogram(), "errors": 0})
        entry["merged"].add(merged.buckets, merged.count, merged.sum)
        if status_class == "5xx":
            entry["errors"] += merged.count
    table = []
    for (route, method), entry in routes.items():
        merged = entry["merged"]
        if merged.count <= 0:
            continue
        table.append(
            {
                "route": route,
                "method": method,
                "n": merged.count,
                "rate_per_min": round(merged.count / (window_seconds / 60.0), 3),
                "error_pct": round(100.0 * entry["errors"] / merged.count, 2),
                "p50_ms": merged.quantile_ms(0.50),
                "p95_ms": merged.quantile_ms(0.95),
                "p99_ms": merged.quantile_ms(0.99),
            }
        )
    table.sort(key=lambda row: row["n"], reverse=True)
    return table[:ROUTE_LIMIT]


def _web_vitals(rows: list) -> list[dict[str, Any]]:
    vitals = []
    for name in _VITALS_MS:
        merged = merge(rows, "web_vitals_seconds", {"name": name})
        vitals.append(
            {
                "name": name,
                "unit": "ms",
                "n": merged.count,
                "p50": merged.quantile_ms(0.5),
                "p75": merged.quantile_ms(0.75),
                "p95": merged.quantile_ms(0.95),
            }
        )
    cls = merge(rows, "web_vitals_cls")

    def score(q: float) -> float | None:
        value = cls.quantile_seconds(q)  # unitless; the helper does not care
        return None if value is None else round(value, 4)

    vitals.append({"name": "CLS", "unit": "score", "n": cls.count, "p50": score(0.5), "p75": score(0.75), "p95": score(0.95)})
    return vitals


def _catalog_writer(rows: list, stats: dict[str, Any] | None) -> dict[str, Any]:
    writer = (stats or {}).get("writer") if isinstance(stats, dict) else None
    result: dict[str, Any] = {
        "available": isinstance(writer, dict),
        "queue_wait": _percentiles(merge(rows, "catalog_writer_queue_wait_seconds")),
        "exec": _percentiles(merge(rows, "catalog_writer_exec_seconds")),
        "slowest_labels": [],
    }
    if not isinstance(writer, dict):
        return result
    for field in (
        "depth",
        "max_depth",
        "peak_depth",
        "active_label",
        "active_age_ms",
        "rejected_busy",
        "expired_before_execution",
        "accepting",
    ):
        result[field] = writer.get(field)
    labels = writer.get("labels") or {}
    slowest = sorted(labels.items(), key=lambda item: item[1]["exec_ms"]["p99"], reverse=True)[:WRITER_LABEL_LIMIT]
    result["slowest_labels"] = [
        {
            "label": label,
            "n": int(entry.get("n") or 0),
            "exec_p99_ms": float(entry["exec_ms"]["p99"]),
            "queue_wait_p99_ms": float(entry["queue_wait_ms"]["p99"]),
        }
        for label, entry in slowest
    ]
    return result


def build_speed_report(
    window: str,
    *,
    owner_id: int,
    catalogd_stats: dict[str, Any] | None,
    canary: dict[str, Any],
    now: float | None = None,
) -> dict[str, Any]:
    """Everything /speed shows. Sync (SQLite and catalog reads): call from a worker thread."""

    now = time.time() if now is None else now
    window_seconds = WINDOWS_SECONDS[window]
    store = get_speed_store()
    rows = _rows(window, now)
    since = _since_minute(window, now)
    ledger: dict[str, Any] = {"available": store is not None, "minutes": 0}
    if store is not None:
        from zerg.speed.ledger import current_start_id

        ledger.update(store.extent())
        ledger["start_id"] = current_start_id()
    exemplars = store.read_exemplars(since_minute=since, limit=EXEMPLAR_LIMIT) if store is not None else []
    waterfall = [
        machine_ship_hop(owner_id=owner_id),
        _hop(
            "ingest_age",
            "Event age at ingest",
            "event_age_at_ingest_seconds (clock-skewed)",
            merge(rows, "event_age_at_ingest_seconds"),
            diagnostic=True,
        ),
        _hop(
            "catalog_queue", "Catalog writer queue", "catalog_writer_queue_wait_seconds", merge(rows, "catalog_writer_queue_wait_seconds")
        ),
        _hop("catalog_exec", "Catalog writer exec", "catalog_writer_exec_seconds", merge(rows, "catalog_writer_exec_seconds")),
        _hop("push", "Publish to push", "stream_push_seconds{stream=timeline}", merge(rows, "stream_push_seconds", {"stream": "timeline"})),
        _hop("paint", "Push to paint", "timeline_paint_seconds{hop=server}", merge(rows, "timeline_paint_seconds", {"hop": "server"})),
    ]
    sse_p95 = (canary.get("metrics") or {}).get("sse_p95_ms")
    return {
        "window": window,
        "window_seconds": window_seconds,
        "generated_at_ms": int(now * 1000),
        "ledger": ledger,
        "slos": [slo_result(slo, rows) for slo in load_slos()],
        "waterfall": waterfall,
        "routes": _routes(rows, window_seconds),
        "exemplars": exemplars,
        "web_vitals": _web_vitals(rows),
        "catalog_writer": _catalog_writer(rows, catalogd_stats),
        "canary": {
            "ok": bool(canary.get("ok")),
            "required_hops_alive": all(h.get("alive") for h in (canary.get("hops") or {}).values() if h.get("required")),
            "sse_p95_ms": sse_p95,
            "sse_sample_count": int((canary.get("metrics") or {}).get("sse_sample_count") or 0),
        },
    }
