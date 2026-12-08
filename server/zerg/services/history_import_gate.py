"""Whether derived work should wait because a machine is moving its history in.

A first import is the user's first impression, and on a Starter tenant every
background job shares its few CPUs, its catalog writer and the repair lane's
object workers with the import. Derived work (search, embeddings, semantic
replay, the render shadow comparison) can be rebuilt at any time from the
transcripts, so while a machine is actively importing it waits instead of
competing (next-phase-plan W1/W2.2). A paused, blocked or offline import is not
moving data and holds nothing back.

Derived work also waits, with no time limit, while the tenant's stored bytes
are near its disk ceiling (`historical_admission.derived_work_paused`): the
indexes give way before the ceiling refuses any source history, and the
import status reports the index as paused.
"""

from __future__ import annotations

import logging
from datetime import datetime

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.schemas.history_import import history_import_is_drained
from zerg.services.agent_heartbeat_health import DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows

logger = logging.getLogger(__name__)

IMPORT_YIELD_STATES = frozenset({"importing", "backpressured"})
IMPORT_YIELD_RECHECK_SECONDS = 15.0
IMPORT_YIELD_MIN_OUTBOX_BYTES = 1_048_576
IMPORT_YIELD_WARN_AFTER_SECONDS = 900.0


def machine_has_active_import_work(summary: object) -> bool:
    """Return True only while a machine's history import still has data to move.

    A machine whose progress counters show zero remaining bytes, records, and
    provider units (with no large bulk outbox queued) is not moving history
    even if an older engine left `state == "importing"` due to an unknown
    provider unit. Yielding to a zero-work state stalls derived work
    indefinitely.
    """
    history = getattr(summary, "history_import", None)
    if history is None or history.state not in IMPORT_YIELD_STATES or history_import_is_drained(history):
        return False
    progress = history.progress
    if progress is None:
        return True
    if (
        progress.remaining_source_bytes > 0
        or progress.remaining_records > 0
        or progress.pending_outbox_bytes >= IMPORT_YIELD_MIN_OUTBOX_BYTES
    ):
        return True
    return any(provider.remaining_units > 0 for provider in progress.providers)


def derived_work_paused_for_disk() -> bool:
    """Whether this tenant's stored bytes have reached the derived-work pause level."""
    from zerg.services.historical_admission import derived_work_paused
    from zerg.services.storage_telemetry_snapshot import get_storage_telemetry_snapshot

    snapshot = get_storage_telemetry_snapshot()
    return derived_work_paused(snapshot.total_stored_bytes if snapshot.fresh and snapshot.last_error is None else None)


# How long search, semantic replay and the shadow sweep wait for one import.
# Twice the launch target for a full 2 GB import (W1: under 600 s), so a
# normal first import never shares the host with them, while a machine stuck
# reporting work it cannot ship cannot hold search back for good.
DERIVED_MAX_YIELD_SECONDS = 1_200.0


class HistoryImportGate:
    """Reads machine heartbeats at most every IMPORT_YIELD_RECHECK_SECONDS.

    With `max_yield_seconds`, one continuous wait ends after that long and the
    work runs beside the import until the import ends.
    """

    def __init__(self, catalog: CatalogClient, *, label: str, max_yield_seconds: float | None = None) -> None:
        self.catalog = catalog
        self.label = label
        self.max_yield_seconds = max_yield_seconds
        self._checked_at: datetime | None = None
        self._active = False
        self._yield_started_at: datetime | None = None
        self._yield_warned = False
        self._disk_paused = False

    async def active(self, observed_at: datetime) -> bool:
        disk_paused = derived_work_paused_for_disk()
        if disk_paused != self._disk_paused:
            self._disk_paused = disk_paused
            if disk_paused:
                logger.warning("%s paused: stored bytes are near the disk ceiling", self.label)
            else:
                logger.info("%s resuming: stored bytes are below the disk pause level", self.label)
        if disk_paused:
            return True
        importing = await self._importing(observed_at)
        if (
            importing
            and self.max_yield_seconds is not None
            and self._yield_started_at is not None
            and (observed_at - self._yield_started_at).total_seconds() >= self.max_yield_seconds
        ):
            return False
        return importing

    async def _importing(self, observed_at: datetime) -> bool:
        checked_at = self._checked_at
        if checked_at is not None and (observed_at - checked_at).total_seconds() < IMPORT_YIELD_RECHECK_SECONDS:
            return self._active
        importing: list[str] = []
        payload: dict = {}
        try:
            owner = await self.catalog.call("auth.owner.get.v2", {})
            if owner.get("found") is True and owner.get("owner_id") is not None:
                payload = await self.catalog.call(
                    "machine.health.list.v2",
                    {"owner_id": int(owner["owner_id"]), "device_id": None, "recent_after": None, "limit": 100, "include_tokenless": False},
                )
        except (CatalogUnavailable, CatalogRemoteError) as exc:
            # Fail open: an unreadable import state must not stall rebuildable work.
            logger.warning("%s could not read history import state: %s", self.label, exc)
        if payload:
            summaries, _total = machine_transport_health_from_catalog_rows(payload.get("heartbeats", []), limit=100)
            importing = [
                summary.device_id
                for summary in summaries
                if machine_has_active_import_work(summary)
                and not summary.is_offline
                and (observed_at - summary.last_heartbeat_at).total_seconds() <= DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
            ]
        active = bool(importing)
        if active != self._active:
            if active:
                self._yield_started_at = observed_at
                self._yield_warned = False
                logger.info("%s waiting for history import on %s", self.label, ", ".join(sorted(importing)))
            else:
                self._yield_started_at = None
                self._yield_warned = False
                logger.info("%s resuming: no history import in progress", self.label)
        elif (
            active
            and not self._yield_warned
            and self._yield_started_at is not None
            and (observed_at - self._yield_started_at).total_seconds() >= IMPORT_YIELD_WARN_AFTER_SECONDS
        ):
            self._yield_warned = True
            logger.warning(
                "%s has been waiting for history import on %s for %.0fs",
                self.label,
                ", ".join(sorted(importing)),
                (observed_at - self._yield_started_at).total_seconds(),
            )
        self._checked_at = observed_at
        self._active = active
        return active
