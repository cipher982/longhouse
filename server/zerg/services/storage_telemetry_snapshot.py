"""TTL-cached catalog telemetry for scrapes and historical admission.

``total_stored_bytes`` is what the tenant stores on disk: the catalog's object
totals plus every other file in the data directory (``tenant_disk_usage``),
which the refresh loop re-measures on a slower cadence. Until the first disk
scan finishes after a start, only the object totals are known.
"""

from __future__ import annotations

import asyncio
import logging
import os
import time
from dataclasses import dataclass
from datetime import datetime
from datetime import timezone
from typing import Any

from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.tenant_disk_usage import DiskUsage
from zerg.services.tenant_disk_usage import last_tenant_disk_scan
from zerg.services.tenant_disk_usage import scan_interval_seconds
from zerg.services.tenant_disk_usage import scan_tenant_disk_usage

logger = logging.getLogger(__name__)

_DEFAULT_REFRESH_SECONDS = 15.0


def _refresh_seconds() -> float:
    raw = os.getenv("LONGHOUSE_STORAGE_TELEMETRY_REFRESH_SECONDS", "").strip()
    try:
        value = float(raw) if raw else _DEFAULT_REFRESH_SECONDS
    except ValueError:
        value = _DEFAULT_REFRESH_SECONDS
    return max(1.0, value)


@dataclass(frozen=True, slots=True)
class StorageTelemetrySnapshot:
    payload: dict[str, Any] | None
    refreshed_at_monotonic: float | None
    last_success_timestamp: float | None
    last_error: str | None
    # Bytes on disk outside the catalog's objects (databases, caches, uploads).
    disk_bytes: int | None = None

    @property
    def fresh(self) -> bool:
        if self.payload is None or self.refreshed_at_monotonic is None:
            return False
        return time.monotonic() - self.refreshed_at_monotonic <= _refresh_seconds() * 2.0

    @property
    def total_stored_bytes(self) -> int | None:
        if self.payload is None:
            return None
        objects = self.payload.get("objects")
        if not isinstance(objects, dict):
            return None
        total = 0
        for kind in ("raw", "render", "media"):
            row = objects.get(kind)
            if not isinstance(row, dict) or type(row.get("bytes")) is not int:
                return None
            total += int(row["bytes"])
        return total + (self.disk_bytes or 0)

    @property
    def history_source_bytes(self) -> int | None:
        """What the import budget counts: transcript bytes as they were on the
        machine plus stored media. An inline image is in both (its transcript
        line keeps its length), so images count a little high, never low."""
        if self.payload is None:
            return None
        objects = self.payload.get("objects") or {}
        raw, media = objects.get("raw"), objects.get("media")
        source = raw.get("source_bytes") if isinstance(raw, dict) else None
        media_bytes = media.get("bytes") if isinstance(media, dict) else None
        if type(source) is not int or type(media_bytes) is not int:
            return None
        return source + media_bytes


_snapshot = StorageTelemetrySnapshot(None, None, None, "not_started")
_refresh_lock = asyncio.Lock()
_disk_usage: DiskUsage | None = None


def get_tenant_disk_usage() -> DiskUsage | None:
    return _disk_usage


async def refresh_tenant_disk_usage(*, force: bool = False) -> DiskUsage | None:
    """Re-measure the data directory when the last scan is older than its interval."""

    global _disk_usage, _snapshot
    current = _disk_usage
    if not force and current is not None and time.monotonic() - current.scanned_at_monotonic < scan_interval_seconds():
        return current
    try:
        usage = await asyncio.to_thread(scan_tenant_disk_usage)
    except Exception as exc:  # noqa: BLE001 - keep the previous measurement
        logger.warning("Tenant disk usage scan failed: %s", exc)
        return current
    _disk_usage = usage
    snapshot = _snapshot
    _snapshot = StorageTelemetrySnapshot(
        snapshot.payload, snapshot.refreshed_at_monotonic, snapshot.last_success_timestamp, snapshot.last_error, usage.bytes
    )
    return usage


def get_storage_telemetry_snapshot() -> StorageTelemetrySnapshot:
    return _snapshot


async def refresh_storage_telemetry_snapshot(*, force: bool = False) -> StorageTelemetrySnapshot:
    global _snapshot
    current = _snapshot
    if not force and current.fresh:
        return current
    async with _refresh_lock:
        current = _snapshot
        if not force and current.fresh:
            return current
        client = get_catalogd_client()
        if client is None:
            _snapshot = StorageTelemetrySnapshot(
                current.payload,
                current.refreshed_at_monotonic,
                current.last_success_timestamp,
                "catalog_unavailable",
                current.disk_bytes,
            )
            return _snapshot
        try:
            payload = await client.call("storage.telemetry.summary.v2", {}, timeout_seconds=1.0)
            _validate_payload(payload)
        except Exception as exc:
            logger.warning("Storage telemetry refresh failed: %s", exc)
            _snapshot = StorageTelemetrySnapshot(
                current.payload,
                current.refreshed_at_monotonic,
                current.last_success_timestamp,
                f"{type(exc).__name__}: {exc}",
                current.disk_bytes,
            )
            return _snapshot
        now_monotonic = time.monotonic()
        disk = _disk_usage
        _snapshot = StorageTelemetrySnapshot(
            payload, now_monotonic, datetime.now(timezone.utc).timestamp(), None, disk.bytes if disk is not None else None
        )
        return _snapshot


# How long after boot the first disk scan waits when the last scan is kept.
_DISK_SCAN_BOOT_QUIET_SECONDS = 120.0


def seed_tenant_disk_usage_from_last_scan(*, now_monotonic: float | None = None) -> DiskUsage | None:
    """Start from the previous process's last disk scan and defer the next one.

    The walk stats every file outside ``objects-v2`` (268k on david010, mostly
    the older archive): 2.6 s on an idle host, 7 s of a Python thread during a
    boot, where it held the GIL against the first reads of every reconnecting
    client. With the last result kept, the first scan runs
    ``_DISK_SCAN_BOOT_QUIET_SECONDS`` after boot and the ceiling never reads an
    undercount meanwhile. With nothing kept (a new host) it scans at once.
    """

    global _disk_usage, _snapshot
    if _disk_usage is not None:
        return _disk_usage
    last = last_tenant_disk_scan()
    if last is None:
        return None
    now = time.monotonic() if now_monotonic is None else now_monotonic
    due_in = min(_DISK_SCAN_BOOT_QUIET_SECONDS, scan_interval_seconds())
    _disk_usage = DiskUsage(
        bytes=last.bytes,
        files=last.files,
        scanned_at_monotonic=now - scan_interval_seconds() + due_in,
        elapsed_seconds=last.elapsed_seconds,
    )
    snapshot = _snapshot
    _snapshot = StorageTelemetrySnapshot(
        snapshot.payload, snapshot.refreshed_at_monotonic, snapshot.last_success_timestamp, snapshot.last_error, last.bytes
    )
    return _disk_usage


async def run_storage_telemetry_refresh_loop() -> None:
    # The disk scan runs beside the loop, never inside it: a long walk must not
    # leave the catalog totals stale, which a ceiling reads as unknown usage.
    disk_scan: asyncio.Task | None = None
    try:
        seed_tenant_disk_usage_from_last_scan()
    except Exception:
        logger.exception("Could not read the last tenant disk scan")
    while True:
        try:
            await refresh_storage_telemetry_snapshot(force=True)
            if disk_scan is None or disk_scan.done():
                disk_scan = asyncio.create_task(refresh_tenant_disk_usage())
            await asyncio.sleep(_refresh_seconds())
        except asyncio.CancelledError:
            if disk_scan is not None:
                disk_scan.cancel()
            raise
        except Exception:
            logger.exception("Storage telemetry refresh loop failed")
            await asyncio.sleep(_refresh_seconds())


def reset_storage_telemetry_snapshot_for_tests() -> None:
    global _snapshot, _disk_usage
    _snapshot = StorageTelemetrySnapshot(None, None, None, "not_started")
    _disk_usage = None


def _validate_payload(payload: object) -> None:
    if not isinstance(payload, dict):
        raise ValueError("catalog telemetry summary is not an object")
    objects = payload.get("objects")
    projectors = payload.get("projectors")
    if not isinstance(objects, dict) or not isinstance(projectors, list):
        raise ValueError("catalog telemetry summary is incomplete")
    for kind in ("raw", "render", "media"):
        row = objects.get(kind)
        if not isinstance(row, dict) or type(row.get("count")) is not int or type(row.get("bytes")) is not int:
            raise ValueError(f"catalog telemetry {kind} summary is invalid")
    if type(objects["raw"].get("source_bytes")) is not int:
        raise ValueError("catalog telemetry raw source bytes are missing")
    for row in projectors:
        if not isinstance(row, dict) or not isinstance(row.get("projector"), str):
            raise ValueError("catalog projector telemetry row is invalid")
        if any(type(row.get(field)) is not int for field in ("lagging", "failed", "claimed")):
            raise ValueError("catalog projector telemetry counts are invalid")


__all__ = [
    "StorageTelemetrySnapshot",
    "get_storage_telemetry_snapshot",
    "get_tenant_disk_usage",
    "refresh_storage_telemetry_snapshot",
    "refresh_tenant_disk_usage",
    "seed_tenant_disk_usage_from_last_scan",
    "reset_storage_telemetry_snapshot_for_tests",
    "run_storage_telemetry_refresh_loop",
]
