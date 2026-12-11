"""The reads behind GET /api/health/served.

The deploy probe asks whether the catalog answers and whether the reads a
timeline page and a session page run still work, as the owner of the newest
stored session.
"""

from __future__ import annotations

import asyncio
import time
from datetime import datetime
from datetime import timezone
from typing import Any
from typing import cast

from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.client import call_catalogd_sync

# The probe asks that reads are *consistent*, not that a
# just-started catalogd answers instantly. A catalog that is not answering yet
# (socket not published, "not ready") is retried quickly inside a bounded
# budget; one that answers slowly is waited for, never abandoned and resent.
_READ_CONSISTENCY_READY_BUDGET_SECONDS = 6.0
_READ_CONSISTENCY_RETRY_SECONDS = 0.05


async def catalog_consistency_read(catalog_socket) -> dict[str, Any]:
    """Read the probe's evidence from one catalog snapshot on the control lane."""

    deadline = time.monotonic() + _READ_CONSISTENCY_READY_BUDGET_SECONDS
    while True:
        started = time.monotonic()
        try:
            result = await asyncio.to_thread(
                call_catalogd_sync,
                catalog_socket,
                "deployment.read_consistency.v2",
                params={"observed_at": datetime.now(timezone.utc).isoformat()},
                timeout_seconds=max(0.05, deadline - started),
            )
        except (CatalogUnavailable, CatalogRemoteError) as exc:
            # Not answering yet: the socket refused, or catalogd says it is not
            # ready or its control lane is full. A timeout or an expired
            # deadline means this read already had the whole budget.
            if isinstance(exc, CatalogRemoteError):
                not_answering_yet = exc.retryable and exc.code != "deadline_exceeded"
            else:
                not_answering_yet = not isinstance(exc.__cause__, TimeoutError)
            if not not_answering_yet or time.monotonic() + _READ_CONSISTENCY_RETRY_SECONDS >= deadline:
                raise
            await asyncio.sleep(_READ_CONSISTENCY_RETRY_SECONDS)
            continue
        return result


class ServedReadFailed(RuntimeError):
    """A read a page serves found nothing where the catalog says something is."""


async def served_reads(probe_session: Any) -> str:
    """Read what the timeline and a session page read, as the user who sees them.

    The catalog check above proves the schema version and a commit coordinate; it
    never runs the queries a page runs. A schema change that breaks those (a renamed
    column, a missing pass, a projection that raises on old rows) passed it and
    reached users. These are the route functions themselves, called in-process as
    the owner of the newest stored session: the first timeline page, then the
    detail and newest transcript page of the first card it shows. Any exception
    fails the probe; the deployer polls a failing probe until its deadline and
    then rolls the image back.
    """

    if not isinstance(probe_session, dict) or not probe_session.get("session_id"):
        return "served reads skipped: no owned session yet"
    from uuid import UUID

    from zerg.services.live_catalog_timeline import list_live_catalog_timeline
    from zerg.services.live_catalog_timeline import read_live_catalog_session
    from zerg.services.session_listing_types import resolve_search_days_back
    from zerg.services.storage_v2_workspace import build_storage_v2_workspace
    from zerg.services.timeline_session_listing import TimelineSessionListParams

    owner_id = int(probe_session["owner_id"])
    started = time.monotonic()
    params = TimelineSessionListParams(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        device_id=None,
        days_back=resolve_search_days_back(None, has_query=False),
        query=None,
        limit=20,
        offset=0,
        sort=None,
        context_mode="forensic",
    )
    page = await asyncio.to_thread(list_live_catalog_timeline, params=params, owner_id=owner_id)
    timeline_ms = round((time.monotonic() - started) * 1000)
    if not page.sessions:
        return f"served reads passed in {timeline_ms} ms: timeline 0 cards, no session to open"
    # Open what the page shows: the first card. A stored session the timeline does not
    # serve (deleted, hidden, test) is not one a user can open, and the detail read
    # rightly finds nothing for it.
    session_id = UUID(str(page.sessions[0].head.id))

    async def read_detail():
        return await asyncio.to_thread(read_live_catalog_session, session_id, owner_id=owner_id)

    async def read_transcript():
        return await build_storage_v2_workspace(session_id=session_id, owner_id=owner_id, branch_mode="head", limit=20, detail="lite")

    # Neither read depends on the other, and a page issues them together too.
    # The detail's verdict comes first, as when they ran in series.
    detail, workspace = await asyncio.gather(read_detail(), read_transcript(), return_exceptions=True)
    if isinstance(detail, BaseException):
        raise detail
    if detail[0] is None:
        raise ServedReadFailed(f"the timeline lists session {session_id} but its detail read found nothing")
    if isinstance(workspace, BaseException):
        raise workspace
    if workspace is None:
        raise ServedReadFailed(f"transcript read found no session {session_id}")
    items = (cast("dict[str, Any]", workspace).get("projection") or {}).get("items") or []
    elapsed_ms = round((time.monotonic() - started) * 1000)
    return (
        f"served reads passed in {elapsed_ms} ms (timeline {timeline_ms} ms): timeline {len(page.sessions)} cards, "
        f"detail {session_id}, transcript {len(items)} items"
    )
