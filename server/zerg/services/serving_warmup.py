"""Hold the public port until the timeline's first page can be served.

A restarted Runtime Host used to bind its public port as soon as the app had
booted, and the first timeline reads then took 3-4 s or ran out the catalog
read budget as 503 ``deadline_exceeded`` (david010, every deploy on
2026-12-13: ready at 00:02:07.9, then 503 after 3,299 and 3,348 ms and 200
after 2,879 ms; steady state 180-320 ms). The deploy probe and every client
take the bound port as "serving", so the runtime binds it only after the
same read a browser makes first has come back at steady-state speed.

The wait is bounded: a catalog that stays slow past the budget is logged and
served as it is, since a closed port answers nobody.
"""

from __future__ import annotations

import logging
import time
from collections.abc import Callable
from dataclasses import dataclass
from dataclasses import field

logger = logging.getLogger(__name__)

# The browser's first read is a 50-row page (web PAGE_SIZE) whose catalog
# read is 0.2-0.3 s on david010 in steady state, with an hourly p95 of at most
# 0.25 s between deploys. Under one second means the catalog is serving; the
# cold reads this replaces took 2.9-4.4 s.
WARM_READ_TARGET_SECONDS = 1.0
# Longest the public port stays closed for this. Each read carries its own
# 3.25 s catalog budget, so this allows four or more cold reads.
WARM_BUDGET_SECONDS = 15.0
_RETRY_PAUSE_SECONDS = 0.1


@dataclass
class TimelineWarmup:
    """``warm``: a read came back under target. ``no_owner``: nothing to list yet.
    ``budget_spent``: the catalog stayed slow or unavailable for the whole budget."""

    state: str
    reads_ms: list[float] = field(default_factory=list)
    elapsed_ms: float = 0.0
    last_error: str | None = None


def _first_page_reader() -> tuple[Callable[[], int | None], Callable[[int], object]]:
    from zerg.services.catalog_read_gateway import active_owner_id
    from zerg.services.live_catalog_timeline import list_live_catalog_timeline
    from zerg.services.session_listing_types import resolve_search_days_back
    from zerg.services.timeline_session_listing import TimelineSessionListParams

    # The route's defaults for GET /api/timeline/sessions?limit=50, the web
    # timeline's first request.
    params = TimelineSessionListParams(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        device_id=None,
        days_back=resolve_search_days_back(None, has_query=False),
        query=None,
        limit=50,
        offset=0,
        sort=None,
        context_mode="forensic",
    )

    def read_page(owner_id: int) -> object:
        return list_live_catalog_timeline(params=params, owner_id=owner_id)

    return active_owner_id, read_page


def warm_timeline_first_page(
    *,
    target_seconds: float = WARM_READ_TARGET_SECONDS,
    budget_seconds: float = WARM_BUDGET_SECONDS,
    owner: Callable[[], int | None] | None = None,
    read_page: Callable[[int], object] | None = None,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> TimelineWarmup:
    """Read the owner's first timeline page until one read is under ``target_seconds``."""

    if owner is None or read_page is None:
        default_owner, default_read = _first_page_reader()
        owner = owner or default_owner
        read_page = read_page or default_read
    started = clock()
    result = TimelineWarmup(state="budget_spent")
    owner_id: int | None = None
    while True:
        attempt_started = clock()
        try:
            if owner_id is None:
                owner_id = owner()
                if owner_id is None:
                    result.state = "no_owner"
                    break
            read_page(owner_id)
            took = clock() - attempt_started
            result.reads_ms.append(round(took * 1000, 1))
            if took <= target_seconds:
                result.state = "warm"
                break
        except Exception as exc:  # noqa: BLE001 - any failed read means "not serving yet"
            result.reads_ms.append(round((clock() - attempt_started) * 1000, 1))
            result.last_error = f"{type(exc).__name__}: {getattr(exc, 'code', '') or exc}"
            if clock() - started + _RETRY_PAUSE_SECONDS < budget_seconds:
                sleep(_RETRY_PAUSE_SECONDS)
        if clock() - started >= budget_seconds:
            break
    result.elapsed_ms = round((clock() - started) * 1000, 1)
    return result


def log_timeline_warmup(result: TimelineWarmup) -> None:
    extra = {
        "event": "timeline_warmup",
        "state": result.state,
        "elapsed_ms": result.elapsed_ms,
        "reads_ms": result.reads_ms,
        "last_error": result.last_error,
    }
    if result.state == "budget_spent":
        logger.warning(
            "Timeline first page still not serving after %.0f ms (reads_ms=%s, last_error=%s); binding the public port anyway",
            result.elapsed_ms,
            result.reads_ms,
            result.last_error,
            extra=extra,
        )
        return
    logger.info(
        "Timeline first page %s before binding the public port: elapsed_ms=%.0f reads_ms=%s",
        result.state,
        result.elapsed_ms,
        result.reads_ms,
        extra=extra,
    )


async def warm_before_public_bind() -> None:
    import asyncio

    result = await asyncio.to_thread(warm_timeline_first_page)
    log_timeline_warmup(result)


__all__ = [
    "TimelineWarmup",
    "WARM_BUDGET_SECONDS",
    "WARM_READ_TARGET_SECONDS",
    "log_timeline_warmup",
    "warm_before_public_bind",
    "warm_timeline_first_page",
]
