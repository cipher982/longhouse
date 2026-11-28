"""GET /api/speed: the unified latency picture /speed renders."""

from __future__ import annotations

import asyncio

from fastapi import APIRouter
from fastapi import Depends
from fastapi import Query

from zerg.auth.caller import Caller
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.browser_auth import get_current_browser_caller
from zerg.schemas.speed import SpeedResponse
from zerg.schemas.speed import SpeedWindow

router = APIRouter(
    prefix="/speed",
    tags=["speed"],
    dependencies=[Depends(get_current_browser_caller), Depends(require_single_tenant)],
)


@router.get("", response_model=SpeedResponse)
async def read_speed(
    window: SpeedWindow = Query("1h", description="Rollup window"),
    caller: Caller = Depends(get_current_browser_caller),
) -> SpeedResponse:
    """SLOs, propagation waterfall, route table, slowest exemplars, web vitals and the catalogd writer.

    Percentiles come from per-minute bucket deltas in speed.db, so the current
    minute is not in them yet. The catalogd writer's depth and slowest labels
    are live (``writer.stats.v2``).
    """
    from zerg.routers.telemetry import canary_selfcheck
    from zerg.speed.catalogd_stats import refresh_catalogd_stats
    from zerg.speed.report import build_speed_report

    stats = await refresh_catalogd_stats()
    report = await asyncio.to_thread(
        build_speed_report,
        window,
        owner_id=caller.owner_id,
        catalogd_stats=stats,
        canary=canary_selfcheck(),
    )
    return SpeedResponse.model_validate(report)
