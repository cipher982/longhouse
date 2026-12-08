"""One owner-scoped read of every machine's history import.

A new user who connects a machine with years of sessions waits through a long
backfill: the Machine Agent lists its history, ships it newest first, and the
host indexes what arrives. Each part already reports itself (the engine's
heartbeat `history_import` block, the search projector's lag); this joins them
into the one answer the web asks: how far along, how fast, when done, and why
it is not moving right now.

The shipping rate is derived here from successive heartbeats, because a rate
is a property of two reports and the engine reports counters. The samples live
in process memory and refill within two heartbeats after a restart; nothing
durable depends on them.
"""

from __future__ import annotations

import asyncio
import threading
from collections import deque
from datetime import datetime
from datetime import timezone
from typing import Any

from zerg.schemas.history_import import HistoryImportSnapshot
from zerg.schemas.history_import import effective_history_import_state
from zerg.schemas.machines import ImportIndexing
from zerg.schemas.machines import ImportState
from zerg.schemas.machines import ImportStatusResponse
from zerg.schemas.machines import MachineImportStatus
from zerg.services.agent_heartbeat_health import MachineTransportHealthSummary
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows
from zerg.services.catalog_read_gateway import enrolled_machines
from zerg.services.catalog_read_gateway import machine_heartbeats
from zerg.services.machines_directory import build_machines_directory
from zerg.services.machines_directory import is_runtime_host_machine

# Heartbeats this far back are used for the rate; older ones describe a
# different network and a different battery state.
RATE_WINDOW_SECONDS = 15 * 60
_MAX_SAMPLES = 60


class _RateTracker:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._samples: dict[tuple[int, str], deque[tuple[float, int]]] = {}

    def observe(self, owner_id: int, device_id: str, *, reported_at: float, shipped_bytes: int) -> float | None:
        """Record one heartbeat's cumulative shipped bytes and return bytes per second, or None."""
        key = (owner_id, device_id)
        with self._lock:
            samples = self._samples.setdefault(key, deque(maxlen=_MAX_SAMPLES))
            if samples and shipped_bytes < samples[-1][1]:
                samples.clear()  # counters went backwards: a replay or a reset, not a rate
            if not samples or reported_at > samples[-1][0]:
                samples.append((reported_at, shipped_bytes))
            while len(samples) > 1 and reported_at - samples[0][0] > RATE_WINDOW_SECONDS:
                samples.popleft()
            if len(samples) < 2:
                return None
            span = samples[-1][0] - samples[0][0]
            return (samples[-1][1] - samples[0][1]) / span if span > 0 else None

    def clear(self) -> None:
        with self._lock:
            self._samples.clear()


rate_tracker = _RateTracker()


def machine_import_status(
    item: MachineTransportHealthSummary,
    *,
    machine_name: str,
    owner_id: int,
    budget_reached: bool = False,
) -> MachineImportStatus:
    history: HistoryImportSnapshot = item.history_import
    inventory, progress = history.inventory, history.progress
    if progress is not None and progress.providers:
        # Match numerator and denominator per provider: tracked epochs can
        # exceed current files on disk (rotated/deleted files, or many SQLite
        # sessions inside one DB file), so comparing complete epochs against
        # raw inventory.source_count produced impossible "20,463 of 10,443" counts.
        sessions_found = sum(max(p.inventory_source_count, p.tracked_source_count) for p in progress.providers)
        shipped_sessions = sum(
            min(p.complete_source_count, max(p.inventory_source_count, p.tracked_source_count)) for p in progress.providers
        )
    else:
        sessions_found = inventory.source_count if inventory is not None else None
        shipped_sessions = 0 if progress is not None else None
    shipped = progress.acknowledged_source_bytes if progress is not None else None
    remaining = progress.remaining_source_bytes if progress is not None else None
    total = shipped + remaining if shipped is not None and remaining is not None else None

    rate = None
    if shipped is not None:
        rate = rate_tracker.observe(owner_id, item.device_id, reported_at=item.last_heartbeat_at.timestamp(), shipped_bytes=shipped)
    # A machine that stopped reporting is not shipping, whatever its last report said.
    away = item.is_stale or item.is_offline
    state = _state(effective_history_import_state(history), away=away)
    if budget_reached and state in {"running", "paused", "backpressured"} and remaining:
        # The Machine Agent holds history once the host stops it at the import
        # budget, and reports that as paused; here the host knows why.
        state = "limit_reached"
    if state != "running":
        rate = None
    eta = int(remaining / rate) if rate and rate > 0 and remaining else None
    raw_percent = round(100.0 * shipped / total, 1) if total else None
    if state == "current":
        percent = 100.0 if total else raw_percent
    elif raw_percent is not None and raw_percent >= 100.0:
        # Never claim a full 100% bar while an import is still active
        # (for example, SQLite records or reconciliation still finishing after byte sources reach 0 B).
        percent = 99.9
    else:
        percent = raw_percent
    return MachineImportStatus(
        device_id=item.device_id,
        machine_name=machine_name,
        state=state,
        sessions_found=sessions_found,
        sessions_shipped=shipped_sessions,
        bytes_total=total,
        bytes_shipped=shipped,
        bytes_remaining=remaining,
        percent=percent,
        rate_bytes_per_second=round(rate, 1) if rate else None,
        eta_seconds=eta,
        last_error=_last_error(item, state),
        last_seen_at=item.last_heartbeat_at,
        report_age_seconds=item.heartbeat_age_seconds,
    )


def _state(history_state: str, *, away: bool) -> ImportState:
    if history_state == "current":
        return "current"
    if history_state == "unavailable":
        return "unknown"
    if away:
        return "waiting_for_machine"
    return {
        "discovering": "discovering",
        "inventory_ready": "running",
        "importing": "running",
        "paused": "paused",
        "backpressured": "backpressured",
        "blocked_source": "blocked",
        "offline": "waiting_for_machine",
    }.get(history_state, "unknown")


def _last_error(item: MachineTransportHealthSummary, state: str) -> str | None:
    if state in {"current", "unknown"}:
        return None
    progress = item.history_import.progress
    if progress is not None and progress.latest_block_kind:
        return progress.latest_block_kind
    message = (item.last_ship_error_message or "").strip()
    # An old error from before the last successful upload is history, not news.
    if message and not item.ship_successes_10m:
        return message[:300]
    return None


def _import_budget_reached() -> bool:
    """Whether this tenant's imported transcript bytes have reached the import budget."""
    from zerg.services.historical_admission import import_budget_bytes
    from zerg.services.storage_telemetry_snapshot import get_storage_telemetry_snapshot

    budget = import_budget_bytes()
    if budget <= 0:
        return False
    snapshot = get_storage_telemetry_snapshot()
    imported = snapshot.history_source_bytes if snapshot.fresh and snapshot.last_error is None else None
    return imported is not None and imported >= budget


def build_import_status(*, owner_id: int, indexing: dict[str, Any] | None) -> ImportStatusResponse:
    enrollments = enrolled_machines(owner_id).get("enrollments", [])
    directory = build_machines_directory(owner_id=owner_id, enrollments=enrollments)
    names = {
        entry.to_response()["device_id"]: entry.to_response().get("machine_name") or entry.to_response()["device_id"] for entry in directory
    }
    budget_reached = _import_budget_reached()
    heartbeats = machine_heartbeats(owner_id=owner_id, device_id=None, recent_after=None, limit=100)
    summaries, _total = machine_transport_health_from_catalog_rows(heartbeats.get("heartbeats", []), limit=100)
    machines = [
        _name_a_stopped_runtime_host_machine(
            machine_import_status(
                item,
                machine_name=str(names.get(item.device_id) or item.device_id),
                owner_id=owner_id,
                budget_reached=budget_reached,
            )
        )
        for item in summaries
        if item.device_id in names
    ]
    machines.sort(key=lambda m: (m.state == "current", m.machine_name))
    return ImportStatusResponse(
        generated_at=datetime.now(timezone.utc),
        active=any(m.state not in {"current", "unknown"} for m in machines),
        machines=machines,
        indexing=_indexing(indexing),
    )


# The machine this Runtime Host runs on is awake (it is serving this request),
# so when it stops reporting, nothing is running its Machine Agent.
SYNC_NOT_RUNNING = "sync_not_running"


def _name_a_stopped_runtime_host_machine(status: MachineImportStatus) -> MachineImportStatus:
    if status.state != "waiting_for_machine" or not is_runtime_host_machine(status.device_id, status.machine_name):
        return status
    return status.model_copy(update={"last_error": SYNC_NOT_RUNNING})


async def read_import_status(*, owner_id: int) -> ImportStatusResponse:
    """The route body shared by the browser and machine surfaces.

    Reads the latest shipping heartbeats and the search projector's lag only,
    never the session catalog, so it stays cheap while a backfill is running.
    """
    from zerg.routers.agents_search import read_search_coverage

    coverage = await read_search_coverage(owner_id=owner_id)
    return await asyncio.to_thread(build_import_status, owner_id=owner_id, indexing=coverage)


def _indexing(coverage: dict[str, Any] | None) -> ImportIndexing | None:
    if not coverage:
        return None
    indexed, lagging = coverage.get("indexed_sessions"), coverage.get("lagging_sessions")
    if not isinstance(indexed, int) or not isinstance(lagging, int):
        return None
    return ImportIndexing(indexed_sessions=indexed, lagging_sessions=lagging, complete=lagging == 0, paused=coverage.get("paused") is True)


__all__ = ["build_import_status", "machine_import_status", "rate_tracker", "read_import_status"]
