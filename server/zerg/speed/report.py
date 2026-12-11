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
from zerg.speed.query import min_samples_for
from zerg.speed.query import slo_result
from zerg.speed.query import speed_verdict
from zerg.speed.slos import OTHER_ROUTE_GROUP
from zerg.speed.slos import load_slos
from zerg.speed.slos import load_speed_config
from zerg.speed.transcript_latency import transcript_path

logger = logging.getLogger(__name__)

ROUTE_LIMIT = 25  # per route group
EXEMPLAR_LIMIT = 20
WRITER_LABEL_LIMIT = 8
CATALOG_RPC_LIMIT = 12
_VITALS_MS = ("LCP", "INP", "TTFB")
# The catalog read behind a timeline/rail push (live_catalog_timeline).
TIMELINE_READ_RPC = "session.timeline.list.v2"
INGEST_ROUTE = {"route": "/api/agents/storage/v2/envelopes", "method": "POST"}
# A timer that wakes this late means the loop was blocked; the first bucket bound at or above 100 ms.
LOOP_STALL_SECONDS = 0.112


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
        "p50_ms": merged.reported_ms(0.50),
        "p95_ms": merged.reported_ms(0.95),
        "p99_ms": merged.reported_ms(0.99),
    }


def _hop(
    hop: str, title: str, source: str, merged: MergedHistogram, *, diagnostic: bool = False, note: str | None = None
) -> dict[str, Any]:
    return {
        "hop": hop,
        "title": title,
        "source": source,
        "n": merged.count,
        "p50_ms": merged.reported_ms(0.50),
        "p95_ms": merged.reported_ms(0.95),
        "p99_ms": merged.reported_ms(0.99),
        "diagnostic": diagnostic,
        "note": note,
    }


def machine_ship_hop(*, owner_id: int) -> dict[str, Any]:
    """Worst machine's engine-reported ship latency (1 h rolling, from heartbeats).

    The engine computes these percentiles from its own samples and does not
    report how many, so ``n`` stays empty and the note names the machine count.
    """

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
        "note": None,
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
        machines = len(p95s)
        hop.update(
            {
                "p50_ms": float(max(p50s)) if p50s else None,
                "p95_ms": float(max(p95s)),
                "note": f"worst of {machines} machine{'s' if machines != 1 else ''}, last hour",
            }
        )
    return hop


def _per_minute(count: float, minutes: int) -> float:
    return round(count / minutes, 3) if minutes > 0 else 0.0


def _route_groups(rows: list, minutes: int) -> list[dict[str, Any]]:
    """Routes split by the config's route groups (then "other"), each group's busiest first."""

    config = load_speed_config()
    by_status = group_by(rows, "http_request_seconds", ("route", "method", "status_class"))
    routes: dict[tuple[str, str], dict[str, Any]] = {}
    for (route, method, status_class), merged in by_status.items():
        entry = routes.setdefault((route, method), {"merged": MergedHistogram(), "errors": 0})
        entry["merged"].add(merged.buckets, merged.count, merged.sum)
        if status_class == "5xx":
            entry["errors"] += merged.count
    tables: dict[str, list[dict[str, Any]]] = {}
    for (route, method), entry in routes.items():
        merged = entry["merged"]
        if merged.count <= 0:
            continue
        tables.setdefault(config.route_group_of(route), []).append(
            {
                "route": route,
                "method": method,
                "n": merged.count,
                "rate_per_min": _per_minute(merged.count, minutes),
                "error_pct": round(100.0 * entry["errors"] / merged.count, 2),
                "p50_ms": merged.reported_ms(0.50),
                "p95_ms": merged.reported_ms(0.95),
                "p99_ms": merged.reported_ms(0.99),
                "total_s": round(merged.sum, 1),
            }
        )
    described = [(group.id, group.title, group.description) for group in config.route_groups]
    described.append(
        (OTHER_ROUTE_GROUP, "Machine and background", "Everything else: engines and MCP, external pollers, probes, beacons, exports.")
    )
    groups = []
    for group_id, title, description in described:
        table = sorted(tables.get(group_id, []), key=lambda row: row["n"], reverse=True)
        n = sum(row["n"] for row in table)
        groups.append(
            {
                "id": group_id,
                "title": title,
                "description": description,
                "n": n,
                "rate_per_min": _per_minute(n, minutes),
                "total_s": round(sum(row["total_s"] for row in table), 1),
                "routes": table[:ROUTE_LIMIT],
            }
        )
    return groups


def _catalog_rpcs(rows: list, minutes: int) -> dict[str, Any]:
    """Every catalogd RPC the server made, ranked by the time callers spent waiting on it."""

    by_method = group_by(rows, "catalog_rpc_seconds", ("method",))
    total_s = sum(merged.sum for merged in by_method.values())
    methods = [
        {
            "method": method,
            "n": merged.count,
            "rate_per_min": _per_minute(merged.count, minutes),
            "p50_ms": merged.reported_ms(0.50),
            "p95_ms": merged.reported_ms(0.95),
            "p99_ms": merged.reported_ms(0.99),
            "total_s": round(merged.sum, 1),
            "share_pct": round(100.0 * merged.sum / total_s, 1) if total_s > 0 else 0.0,
            "read_path": method == TIMELINE_READ_RPC,
        }
        for (method,), merged in by_method.items()
        if merged.count > 0
    ]
    methods.sort(key=lambda row: row["total_s"], reverse=True)
    return {
        "n": sum(row["n"] for row in methods),
        "total_s": round(total_s, 1),
        "seconds_per_min": round(total_s / minutes, 2) if minutes > 0 else 0.0,
        "methods": methods[:CATALOG_RPC_LIMIT],
    }


def _event_loop(rows: list) -> dict[str, Any]:
    merged = merge(rows, "event_loop_lag_seconds")
    return {**_percentiles(merged), "stalls": merged.count_above(LOOP_STALL_SECONDS), "stall_ms": round(LOOP_STALL_SECONDS * 1000.0)}


def _web_vitals(rows: list) -> list[dict[str, Any]]:
    vitals = []
    for name in _VITALS_MS:
        merged = merge(rows, "web_vitals_seconds", {"name": name})
        vitals.append(
            {
                "name": name,
                "unit": "ms",
                "n": merged.count,
                "p50": merged.reported_ms(0.5),
                "p75": merged.reported_ms(0.75),
                "p95": merged.reported_ms(0.95),
            }
        )
    cls = merge(rows, "web_vitals_cls")

    def score(q: float) -> float | None:
        if cls.count < min_samples_for(q):
            return None
        value = cls.quantile_seconds(q)  # unitless; the helper does not care
        return None if value is None else round(value, 4)

    vitals.append({"name": "CLS", "unit": "score", "n": cls.count, "p50": score(0.5), "p75": score(0.75), "p95": score(0.95)})
    return vitals


def _catalog_writer(rows: list, stats: dict[str, Any] | None, minutes: int) -> dict[str, Any]:
    writer = (stats or {}).get("writer") if isinstance(stats, dict) else None
    labels = [
        {
            "label": label,
            "n": merged.count,
            "total_s": round(merged.sum, 2),
            "share_of_window_pct": round(100.0 * merged.sum / (minutes * 60.0), 2) if minutes > 0 else 0.0,
            "p50_ms": merged.reported_ms(0.50),
            "p99_ms": merged.reported_ms(0.99),
        }
        for (label,), merged in group_by(rows, "catalog_writer_label_exec_seconds", ("label",)).items()
        if merged.count > 0
    ]
    labels.sort(key=lambda row: row["total_s"], reverse=True)
    result: dict[str, Any] = {
        "available": isinstance(writer, dict),
        "queue_wait": _percentiles(merge(rows, "catalog_writer_queue_wait_seconds")),
        "exec": _percentiles(merge(rows, "catalog_writer_exec_seconds")),
        "labels": labels[:WRITER_LABEL_LIMIT],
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
    ledger: dict[str, Any] = {"available": store is not None, "minutes": 0, "window_minutes": 0}
    if store is not None:
        from zerg.speed.ledger import current_start_id

        ledger.update(store.extent())
        ledger["start_id"] = current_start_id()
        ledger["window_minutes"] = store.covered_minutes(since_minute=since)
    minutes = ledger["window_minutes"]
    exemplars = store.read_exemplars(since_minute=since, limit=EXEMPLAR_LIMIT) if store is not None else []
    write_path = [
        machine_ship_hop(owner_id=owner_id),
        _hop(
            "ingest_age",
            "Event age at ingest",
            "event_age_at_ingest_seconds (clock-skewed)",
            merge(rows, "event_age_at_ingest_seconds"),
            diagnostic=True,
        ),
        _hop(
            "ingest_request",
            "Ingest request",
            "http_request_seconds{route=/api/agents/storage/v2/envelopes}",
            merge(rows, "http_request_seconds", INGEST_ROUTE),
            note="transcript upload, receive to response",
        ),
        _hop(
            "catalog_queue", "Catalog writer queue", "catalog_writer_queue_wait_seconds", merge(rows, "catalog_writer_queue_wait_seconds")
        ),
        _hop("catalog_exec", "Catalog writer exec", "catalog_writer_exec_seconds", merge(rows, "catalog_writer_exec_seconds")),
    ]
    read_path = [
        _hop(
            "timeline_read",
            "Timeline catalog read",
            f"catalog_rpc_seconds{{method={TIMELINE_READ_RPC}}}",
            merge(rows, "catalog_rpc_seconds", {"method": TIMELINE_READ_RPC}),
            note="page reads and the read inside each push",
        ),
        _hop("push", "Publish to push", "stream_push_seconds{stream=timeline}", merge(rows, "stream_push_seconds", {"stream": "timeline"})),
        _hop(
            "server_paint",
            "Server write to paint",
            "timeline_paint_seconds{hop=server}",
            merge(rows, "timeline_paint_seconds", {"hop": "server"}),
            note="network and browser, clock skew corrected",
        ),
        _hop(
            "arrival_paint",
            "Arrival to paint",
            "timeline_paint_seconds{hop=arrival}",
            merge(rows, "timeline_paint_seconds", {"hop": "arrival"}),
            note="browser clock only",
        ),
    ]
    sse_p95 = (canary.get("metrics") or {}).get("sse_p95_ms")
    return {
        "window": window,
        "window_seconds": window_seconds,
        "generated_at_ms": int(now * 1000),
        "ledger": ledger,
        "slos": [slo_result(slo, rows) for slo in load_slos()],
        "write_path": write_path,
        "read_path": read_path,
        "transcript_path": transcript_path(rows),
        "route_groups": _route_groups(rows, minutes),
        "catalog_rpcs": _catalog_rpcs(rows, minutes),
        "event_loop": _event_loop(rows),
        "exemplars": exemplars,
        "web_vitals": _web_vitals(rows),
        "catalog_writer": _catalog_writer(rows, catalogd_stats, minutes),
        "canary": {
            "ok": bool(canary.get("ok")),
            "required_hops_alive": all(h.get("alive") for h in (canary.get("hops") or {}).values() if h.get("required")),
            "sse_p95_ms": sse_p95,
            "sse_sample_count": int((canary.get("metrics") or {}).get("sse_sample_count") or 0),
        },
    }
