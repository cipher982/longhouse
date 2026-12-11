"""Reclaim render objects that nothing serves: retired rows, and files no row names.

A source-epoch replacement retires the predecessor epoch's raw and render rows.
Raw stays: a replacement can drop turns, so a retired raw object may be the
only copy of them. Render is derived from raw and nothing serves a retired
render row once timeline paging has moved past the snapshot that held it, so
its row and file are reclaimable. Nothing removed them before this: on david010
they were 920k rows and 10.8 GB (2026-12-09), more than the live render they
replaced, beside 56k render files (2.9 GB) that no row named at all.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path

from zerg.catalogd.client import CatalogClient
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreError

# Retired render rows stay readable to a timeline page that holds an older
# snapshot revision. Paging is short-lived, so a week is a wide margin.
DEFAULT_MIN_AGE_DAYS = 7
# An object file is written before the catalog commit that names it, so a
# fresh file with no row may be a commit in flight. A day is a wide margin.
ORPHAN_MIN_AGE_SECONDS = 24 * 3600
# Each page's delete runs on catalogd's derived lane, behind live writes; a
# smaller page keeps the one transaction a live write can wait on short.
PAGE_ROWS = 200
PAUSE_SECONDS = 0.05
_KNOWN_BATCH = 1000
_RENDER_FILE = re.compile(r"\A([0-9a-f]{64})\.zst\Z")
# The filesystem store is not bound to a tenant; delete_verified only needs a
# non-empty name.
_TENANT = "local"
logger = logging.getLogger(__name__)
# The loop runs a full pass at most once a day, and never in the first half
# hour after a start, so it stays clear of deploys and of a restart's warm-up.
RECLAIM_INTERVAL = timedelta(days=1)
RECLAIM_START_DELAY_SECONDS = 30 * 60
RECLAIM_CHECK_SECONDS = 3600
_MARKER = ".render-reclaim.json"


def _new_totals() -> dict:
    return {"files_deleted": 0, "bytes_freed": 0, "files_missing": 0, "files_unverifiable": 0}


async def _delete_files(store: FilesystemImmutableObjectStore, items: list[tuple[str, str, int]], totals: dict) -> None:
    for key, sha256, size in items:
        try:
            removed = await asyncio.to_thread(store.delete_verified, tenant_id=_TENANT, key=key, sha256=sha256, sync_directory=False)
        except ObjectStoreError:
            totals["files_unverifiable"] += 1
            continue
        if removed:
            totals["files_deleted"] += 1
            totals["bytes_freed"] += size
        else:
            totals["files_missing"] += 1


async def reclaim_retired_render(
    catalog: CatalogClient,
    store: FilesystemImmutableObjectStore,
    *,
    retired_before: datetime,
    max_rows: int | None,
    page_rows: int = PAGE_ROWS,
    pause_seconds: float = PAUSE_SECONDS,
) -> dict:
    """Delete retired render rows page by page, then the files they named.

    Rows go first, files after: an interruption leaves orphan files (the
    orphan sweep removes them), never a row naming a missing file. On a failed
    page the totals so far are returned with ``error`` set, not lost.
    """

    totals = {
        "rows_deleted": 0,
        "rows_scanned": 0,
        "skipped_unrendered": 0,
        "skipped_current_generation": 0,
        "kept_on_recheck": 0,
        **_new_totals(),
        "complete": False,
        "error": None,
    }
    after_revision: str | None = None
    after_rowid: int | None = None
    started = time.monotonic()
    try:
        while max_rows is None or totals["rows_deleted"] < max_rows:
            limit = page_rows if max_rows is None else max(1, min(page_rows, max_rows - totals["rows_deleted"]))
            page = await catalog.call(
                "storage.render.retired.reclaim.v2",
                {
                    "retired_before": retired_before.isoformat(),
                    "limit": limit,
                    "after_revision": after_revision,
                    "after_rowid": after_rowid,
                },
                timeout_seconds=60.0,
            )
            totals["rows_deleted"] += int(page["deleted_rows"])
            totals["rows_scanned"] += int(page["scanned"])
            totals["skipped_unrendered"] += int(page["skipped_unrendered"])
            totals["skipped_current_generation"] += int(page["skipped_current_generation"])
            totals["kept_on_recheck"] += int(page["kept_on_recheck"])
            await _delete_files(
                store,
                [(item["object_path"], item["object_hash"], int(item["compressed_size"])) for item in page["objects"]],
                totals,
            )
            if page["next_revision"] is not None:
                after_revision, after_rowid = page["next_revision"], page["next_rowid"]
            if page["done"]:
                totals["complete"] = True
                break
            if pause_seconds:
                await asyncio.sleep(pause_seconds)
    except Exception as exc:  # noqa: BLE001 - report the progress already committed
        totals["error"] = f"{type(exc).__name__}: {exc}"
    totals["elapsed_seconds"] = round(time.monotonic() - started, 1)
    return totals


def _render_files(root: Path, *, older_than: float) -> list[tuple[str, str, int]]:
    """Every sealed render file under ``render/v2`` older than the cutoff: (key, hash, size)."""

    found: list[tuple[str, str, int]] = []
    base = root / "render" / "v2"
    if not base.is_dir():
        return found
    with os.scandir(base) as shards:
        for shard in shards:
            if not shard.is_dir(follow_symlinks=False):
                continue
            with os.scandir(shard.path) as files:
                for entry in files:
                    match = _RENDER_FILE.match(entry.name)
                    if match is None or not entry.is_file(follow_symlinks=False):
                        continue
                    stat = entry.stat(follow_symlinks=False)
                    if stat.st_mtime < older_than:
                        found.append((f"render/v2/{shard.name}/{entry.name}", match.group(1), stat.st_size))
    return found


async def sweep_orphan_render_files(
    catalog: CatalogClient,
    store: FilesystemImmutableObjectStore,
    *,
    root: Path,
    min_age_seconds: int = ORPHAN_MIN_AGE_SECONDS,
    dry_run: bool = False,
) -> dict:
    """Delete render files that no catalog row names and that are older than ``min_age_seconds``."""

    totals = {"files_checked": 0, "orphans": 0, "orphan_bytes": 0, **_new_totals(), "error": None}
    started = time.monotonic()
    try:
        files = await asyncio.to_thread(_render_files, root, older_than=time.time() - min_age_seconds)
        for start in range(0, len(files), _KNOWN_BATCH):
            batch = files[start : start + _KNOWN_BATCH]
            answer = await catalog.call(
                "storage.render.objects.known.batch.v2",
                {"object_hashes": [sha for _key, sha, _size in batch]},
                timeout_seconds=30.0,
            )
            known = set(answer["known"])
            orphans = [item for item in batch if item[1] not in known]
            totals["files_checked"] += len(batch)
            totals["orphans"] += len(orphans)
            totals["orphan_bytes"] += sum(size for _key, _sha, size in orphans)
            if not dry_run:
                await _delete_files(store, orphans, totals)
    except Exception as exc:  # noqa: BLE001 - report the progress already made
        totals["error"] = f"{type(exc).__name__}: {exc}"
    totals["elapsed_seconds"] = round(time.monotonic() - started, 1)
    return totals


_TRANSCRIPT_FILE = re.compile(r"\A([0-9a-f]{64})\.zst\Z")


def _transcript_files(root: Path, *, older_than: float) -> list[tuple[str, str, int]]:
    """Every transcript chunk file under ``transcript/v1/<session>/<shard>`` older than the cutoff: (key, hash, size)."""

    found: list[tuple[str, str, int]] = []
    base = root / "transcript" / "v1"
    if not base.is_dir():
        return found
    for session_dir in os.scandir(base):
        if not session_dir.is_dir(follow_symlinks=False):
            continue
        for shard in os.scandir(session_dir.path):
            if not shard.is_dir(follow_symlinks=False):
                continue
            for entry in os.scandir(shard.path):
                match = _TRANSCRIPT_FILE.match(entry.name)
                if match is None or not entry.is_file(follow_symlinks=False):
                    continue
                stat = entry.stat(follow_symlinks=False)
                if stat.st_mtime < older_than:
                    found.append((f"transcript/v1/{session_dir.name}/{shard.name}/{entry.name}", match.group(1), stat.st_size))
    return found


async def sweep_orphan_transcript_files(
    catalog: CatalogClient,
    store: FilesystemImmutableObjectStore,
    *,
    root: Path,
    min_age_seconds: int = ORPHAN_MIN_AGE_SECONDS,
    dry_run: bool = False,
) -> dict:
    """Delete materialized transcript chunk files no chunk index row names, older than ``min_age_seconds``.

    A chunk becomes unnamed when a materializer write replaces it, when a
    write that created it was refused and its own cleanup did not finish,
    and when its session is deleted (the delete drops the index rows). Chunks
    are derived from render and rebuilt by the materializer, so a lost chunk
    costs a recompute, not history. The age margin covers a write in flight
    (its object lands before the index row) and a reader holding an index read
    that still names a replaced chunk.
    """

    totals = {"files_checked": 0, "orphans": 0, "orphan_bytes": 0, **_new_totals(), "error": None}
    started = time.monotonic()
    try:
        files = await asyncio.to_thread(_transcript_files, root, older_than=time.time() - min_age_seconds)
        for start in range(0, len(files), _KNOWN_BATCH):
            batch = files[start : start + _KNOWN_BATCH]
            answer = await catalog.call(
                "storage.session.transcript_chunks.known.batch.v2",
                {"object_hashes": sorted({sha for _key, sha, _size in batch})},
                timeout_seconds=30.0,
            )
            known = set(answer["known"])
            orphans = [item for item in batch if item[1] not in known]
            totals["files_checked"] += len(batch)
            totals["orphans"] += len(orphans)
            totals["orphan_bytes"] += sum(size for _key, _sha, size in orphans)
            if not dry_run:
                await _delete_files(store, orphans, totals)
    except Exception as exc:  # noqa: BLE001 - report the progress already made
        totals["error"] = f"{type(exc).__name__}: {exc}"
    totals["elapsed_seconds"] = round(time.monotonic() - started, 1)
    return totals


def _last_pass(root: Path) -> datetime | None:
    try:
        finished = json.loads((root / _MARKER).read_text())["finished_at"]
        return datetime.fromisoformat(finished)
    except (OSError, ValueError, KeyError, TypeError):
        return None


async def run_render_reclaim_pass(catalog: CatalogClient, root: Path) -> dict:
    """One full reclaim and orphan sweep, recorded in ``root/.render-reclaim.json``."""

    from zerg.services.raw_reclaim import reclaim_cutoff

    store = FilesystemImmutableObjectStore(root)
    # Not past the oldest recovery point: its catalog copy may still serve a
    # row retired after it was taken.
    retired_before = reclaim_cutoff(root.parent, min_age_days=DEFAULT_MIN_AGE_DAYS)
    result: dict = {"retired_before": retired_before.isoformat()}
    result["retired"] = await reclaim_retired_render(catalog, store, retired_before=retired_before, max_rows=None)
    result["orphans"] = await sweep_orphan_render_files(catalog, store, root=root)
    result["transcript_orphans"] = await sweep_orphan_transcript_files(catalog, store, root=root)
    result["finished_at"] = datetime.now(UTC).isoformat()
    marker = root / _MARKER
    temporary = marker.with_suffix(".tmp")
    temporary.write_text(json.dumps(result, sort_keys=True))
    os.replace(temporary, marker)
    return result


async def run_render_reclaim_loop() -> None:
    """Reclaim retired render and orphan render files once a day, in the background.

    Before this, render that nothing served was removed only by hand
    (`longhouse-server db reclaim-retired-render`); on david010 it had grown to
    12.5 GB by 2026-12-10. Deletes run on catalogd's derived lane, behind live
    writes; a failed pass is logged and retried at the next hourly check.
    """

    from zerg.catalogd.client import CatalogClient
    from zerg.services.catalogd_supervisor import catalogd_paths
    from zerg.services.raw_object_workers import storage_v2_root

    await asyncio.sleep(RECLAIM_START_DELAY_SECONDS)
    while True:
        try:
            root = storage_v2_root()
            last = _last_pass(root)
            if last is None or datetime.now(UTC) - last >= RECLAIM_INTERVAL:
                _, socket_path = catalogd_paths()
                catalog = CatalogClient(socket_path)
                try:
                    result = await run_render_reclaim_pass(catalog, root)
                finally:
                    await catalog.close()
                retired, orphans, chunks = result["retired"], result["orphans"], result["transcript_orphans"]
                logger.info(
                    "render reclaim rows=%d files=%d bytes=%d orphans=%d orphan_bytes=%d transcript_orphans=%d "
                    "transcript_orphan_bytes=%d unverifiable=%d errors=%s",
                    retired["rows_deleted"],
                    retired["files_deleted"] + orphans["files_deleted"],
                    retired["bytes_freed"] + orphans["bytes_freed"],
                    orphans["files_deleted"],
                    orphans["bytes_freed"],
                    chunks["files_deleted"],
                    chunks["bytes_freed"],
                    retired["files_unverifiable"] + orphans["files_unverifiable"] + chunks["files_unverifiable"],
                    [part["error"] for part in (retired, orphans, chunks) if part.get("error")],
                )
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("render reclaim pass failed")
        await asyncio.sleep(RECLAIM_CHECK_SECONDS)


__all__ = [
    "DEFAULT_MIN_AGE_DAYS",
    "reclaim_retired_render",
    "run_render_reclaim_loop",
    "run_render_reclaim_pass",
    "sweep_orphan_render_files",
    "sweep_orphan_transcript_files",
]
