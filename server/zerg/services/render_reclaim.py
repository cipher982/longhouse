"""Reclaim render objects that a source-epoch replacement retired.

A replacement retires the predecessor epoch's raw and render rows. Raw stays:
a replacement can drop turns, so a retired raw object may be the only copy of
them. Render is derived from raw and nothing serves a retired render row once
timeline paging has moved past the snapshot that held it, so its row and file
are reclaimable. Nothing removed them before this: on david010 they were 920k
rows and 10.8 GB (2026-12-09), more than the live render they replaced.
"""

from __future__ import annotations

import asyncio
import time
from datetime import datetime

from zerg.catalogd.client import CatalogClient
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreError

# Retired render rows stay readable to a timeline page that holds an older
# snapshot revision. Paging is short-lived, so a week is a wide margin.
DEFAULT_MIN_AGE_DAYS = 7
# One page holds the catalog writer for a few milliseconds (an index range read
# and one hash probe per row); the pause between pages lets live ingest in.
PAGE_ROWS = 500
PAUSE_SECONDS = 0.05
# The filesystem store is not bound to a tenant; delete_verified only needs a
# non-empty name.
_TENANT = "local"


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

    Rows go first, files after: an interruption leaves orphan files, never a
    row naming a missing file. A file that is already gone counts as missing,
    so a rerun after an interruption is safe.
    """

    totals = {
        "rows_deleted": 0,
        "files_deleted": 0,
        "bytes_freed": 0,
        "files_missing": 0,
        "files_unverifiable": 0,
        "skipped_shared": 0,
        "skipped_unrendered": 0,
    }
    after_revision: str | None = None
    after_rowid: int | None = None
    started = time.monotonic()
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
            timeout_seconds=30.0,
        )
        totals["rows_deleted"] += int(page["deleted_rows"])
        totals["skipped_shared"] += int(page["skipped_shared"])
        totals["skipped_unrendered"] += int(page["skipped_unrendered"])
        for item in page["objects"]:
            try:
                removed = await asyncio.to_thread(
                    store.delete_verified, tenant_id=_TENANT, key=item["object_path"], sha256=item["object_hash"]
                )
            except ObjectStoreError:
                totals["files_unverifiable"] += 1
                continue
            if removed:
                totals["files_deleted"] += 1
                totals["bytes_freed"] += int(item["compressed_size"])
            else:
                totals["files_missing"] += 1
        if page["next_revision"] is not None:
            after_revision, after_rowid = page["next_revision"], page["next_rowid"]
        if page["done"]:
            break
        if pause_seconds:
            await asyncio.sleep(pause_seconds)
    return {**totals, "elapsed_seconds": round(time.monotonic() - started, 1)}


__all__ = ["DEFAULT_MIN_AGE_DAYS", "reclaim_retired_render"]
