"""Reclaim the files of retired raw objects whose every record lives on in live raw.

A source-epoch replacement retires the predecessor epoch's raw. Most
replacements re-ship the same records (a parser change replays a provider's
whole history; a status-file flip re-shipped one transcript 146 times), so the
retired copy is a byte-for-byte duplicate. Some replacements drop records, and
then the retired object is the only copy of them (146 Codex prompts on
david010). Raw history is never junk, so a retired object's file is deleted
only when one live epoch of the same source and session holds each record
at its original position. This preserves order and repeated messages. Its
row stays, marked ``reclaimed_at``: it still turns away a stale re-ship, and
generation restore reads ``retired_at``, not the bytes.

Recovery points (the catalog copies a schema deploy takes under
``.longhouse-recovery``) name object files by path. A row retired after the
oldest of them was taken is still live in that copy, so only rows retired
before the oldest recovery point, and at least a week ago, are candidates.
"""

from __future__ import annotations

import asyncio
import hashlib
import logging
import time
from collections.abc import Callable
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path

from zerg.catalogd.client import CatalogClient
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreError
from zerg.storage_v2.raw_objects import RawObjectError
from zerg.storage_v2.raw_objects import read_raw_object_from_store

logger = logging.getLogger(__name__)

DEFAULT_MIN_AGE_DAYS = 7
PLAN_MAX_OBJECTS = 5_000
PAUSE_SECONDS = 0.05
# The proof reads every retired object and its live counterparts. On cube's
# NVMe (scheduler "none") nice and ionice do not order disk reads, so an
# unpaced pass competes with catalogd's writes as an equal: on 2026-12-10 one
# read ~15 GB in 12 minutes beside a recovery-point hash and catalogd commits
# took seconds. The pass paces itself by compressed bytes read instead.
DEFAULT_MAX_READ_BYTES_PER_SECOND = 8 * 1024 * 1024
PROGRESS_EVERY_SOURCES = 500
RECOVERY_DIR = ".longhouse-recovery"
# The filesystem store is unbound; this name also skips the tenant check of a
# decoded object, which an operator tool reading its own tenant does not need.
_TENANT = "local-filesystem-read"


def recovery_point_floor(data_root: Path) -> datetime | None:
    """When the oldest recovery point under ``data_root`` was taken, or None when there is none.

    Raises OSError when the folder exists but cannot be read: a reclaim must
    not guess past a recovery point it cannot see.
    """

    folder = data_root / RECOVERY_DIR
    if not folder.exists():
        return None
    stamps = [entry.stat().st_mtime for entry in folder.iterdir() if entry.is_dir()]
    if not stamps:
        return None
    return datetime.fromtimestamp(min(stamps), tz=UTC)


def reclaim_cutoff(data_root: Path, *, min_age_days: int = DEFAULT_MIN_AGE_DAYS, now: datetime | None = None) -> datetime:
    """Rows retired before this may be reclaimed: a week ago, or the oldest recovery point if earlier."""

    cutoff = (now or datetime.now(UTC)) - timedelta(days=min_age_days)
    floor = recovery_point_floor(data_root)
    return min(cutoff, floor) if floor is not None else cutoff


def _record_digests(store: FilesystemImmutableObjectStore, source: dict, ref: dict) -> tuple[tuple, set[tuple[int, bytes]]]:
    decoded = read_raw_object_from_store(
        store,
        ref["object_path"],
        expected_object_hash=ref["object_hash"],
        expected_tenant_id=_TENANT,
    )
    spec = decoded.spec
    if decoded.envelope_id != ref["envelope_id"] or (spec.machine_id, spec.provider, spec.opaque_source_id) != (
        source["machine_id"],
        source["provider"],
        source["opaque_source_id"],
    ):
        raise RawObjectError("raw proof does not match its catalog source")
    identity = (spec.tenant_id, spec.session_id, spec.range_kind, spec.provenance_kind, spec.source_epoch)
    return identity, {(record.source_position, hashlib.sha256(record.data).digest()) for record in spec.records}


def prove_source(store: FilesystemImmutableObjectStore, source: dict) -> tuple[list[dict], dict]:
    """The candidates whose every record is in a live object, and counts of the rest."""

    counts = {"objects_unique": 0, "objects_unreadable": 0, "live_unreadable": 0}
    # One proof per epoch. Combining pieces from different versions could
    # certify a transcript that no single version contains.
    live: dict[tuple, set[tuple[int, bytes]]] = {}
    for ref in source["live"]:
        try:
            identity, records = _record_digests(store, source, ref)
            live.setdefault(identity, set()).update(records)
        except (ObjectStoreError, RawObjectError):
            counts["live_unreadable"] += 1
    if counts["live_unreadable"]:
        # An unreadable live object leaves the proof incomplete in the safe
        # direction only (fewer covered records), but it is a fault to report,
        # not a source to act on.
        return [], counts
    covered: list[dict] = []
    for ref in source["candidates"]:
        try:
            identity, records = _record_digests(store, source, ref)
        except (ObjectStoreError, RawObjectError):
            counts["objects_unreadable"] += 1
            continue
        if records and any(key[:-1] == identity[:-1] and records <= indexed for key, indexed in live.items()):
            covered.append(ref)
        else:
            counts["objects_unique"] += 1
    return covered, counts


async def reclaim_retired_raw(
    catalog: CatalogClient,
    store: FilesystemImmutableObjectStore,
    *,
    retired_before: datetime,
    dry_run: bool = False,
    max_sources: int | None = None,
    pause_seconds: float = PAUSE_SECONDS,
    max_read_bytes_per_second: int | None = DEFAULT_MAX_READ_BYTES_PER_SECOND,
    progress: Callable[[dict], None] | None = None,
) -> dict:
    """Walk every source with retired raw, prove and mark covered objects, then delete their files."""

    totals = {
        "retired_before": retired_before.isoformat(),
        "dry_run": dry_run,
        "sources_checked": 0,
        "objects_checked": 0,
        "objects_covered": 0,
        "bytes_covered": 0,
        "objects_unique": 0,
        "objects_unreadable": 0,
        "sources_live_unreadable": 0,
        "sources_stale_proof": 0,
        "objects_reclaimed": 0,
        "files_deleted": 0,
        "bytes_freed": 0,
        "files_missing": 0,
        "files_unverifiable": 0,
        "bytes_read": 0,
        "complete": False,
        "error": None,
    }
    after_source = None
    started = time.monotonic()
    try:
        while max_sources is None or totals["sources_checked"] < max_sources:
            page = await catalog.call(
                "storage.raw.reclaim.plan.v2",
                {"retired_before": retired_before.isoformat(), "after_source": after_source, "max_objects": PLAN_MAX_OBJECTS},
                timeout_seconds=120.0,
            )
            for source in page["sources"]:
                if max_sources is not None and totals["sources_checked"] >= max_sources:
                    break
                totals["sources_checked"] += 1
                totals["objects_checked"] += len(source["candidates"])
                covered, counts = await asyncio.to_thread(prove_source, store, source)
                totals["bytes_read"] += sum(int(ref["compressed_size"]) for ref in (*source["live"], *source["candidates"]))
                if max_read_bytes_per_second:
                    ahead = totals["bytes_read"] / max_read_bytes_per_second - (time.monotonic() - started)
                    if ahead > 0:
                        await asyncio.sleep(ahead)
                if progress is not None and totals["sources_checked"] % PROGRESS_EVERY_SOURCES == 0:
                    progress({**totals, "elapsed_seconds": round(time.monotonic() - started, 1)})
                totals["objects_unique"] += counts["objects_unique"]
                totals["objects_unreadable"] += counts["objects_unreadable"]
                totals["sources_live_unreadable"] += 1 if counts["live_unreadable"] else 0
                totals["objects_covered"] += len(covered)
                totals["bytes_covered"] += sum(int(ref["compressed_size"]) for ref in covered)
                if dry_run or not covered:
                    continue
                marked = await catalog.call(
                    "storage.raw.reclaim.mark.v2",
                    {
                        "retired_before": retired_before.isoformat(),
                        "envelope_ids": [ref["envelope_id"] for ref in covered],
                        "proof_envelope_ids": [ref["envelope_id"] for ref in source["live"]],
                    },
                    timeout_seconds=60.0,
                )
                if marked["stale_proof"]:
                    totals["sources_stale_proof"] += 1
                    continue
                totals["objects_reclaimed"] += len(marked["marked"])
                for ref in marked["marked"]:
                    try:
                        removed = await asyncio.to_thread(
                            store.delete_verified,
                            tenant_id=_TENANT,
                            key=ref["object_path"],
                            sha256=ref["object_hash"],
                            sync_directory=False,
                        )
                    except ObjectStoreError:
                        totals["files_unverifiable"] += 1
                        continue
                    if removed:
                        totals["files_deleted"] += 1
                        totals["bytes_freed"] += int(ref["compressed_size"])
                    else:
                        totals["files_missing"] += 1
                if pause_seconds:
                    await asyncio.sleep(pause_seconds)
            if max_sources is not None and totals["sources_checked"] >= max_sources:
                # A bounded sample can stop partway through the final page.
                break
            after_source = page["next_source"]
            if page["done"] or after_source is None:
                totals["complete"] = True
                break
    except Exception as exc:  # noqa: BLE001 - report the progress already committed
        totals["error"] = f"{type(exc).__name__}: {exc}"
    totals["elapsed_seconds"] = round(time.monotonic() - started, 1)
    return totals


__all__ = [
    "DEFAULT_MAX_READ_BYTES_PER_SECOND",
    "DEFAULT_MIN_AGE_DAYS",
    "prove_source",
    "reclaim_cutoff",
    "reclaim_retired_raw",
    "recovery_point_floor",
]
