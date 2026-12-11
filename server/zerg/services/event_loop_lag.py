"""Measure event-loop lag as a histogram.

``run_event_loop_lag_sampler`` runs for the life of the process and observes
``event_loop_lag_seconds`` (how late a 50 ms timer fires) for the speed ledger
and /speed. Its cost is one timer wake and one histogram observe every 50 ms.
"""

from __future__ import annotations

import asyncio
import time

_INTERVAL_SECONDS = 0.05


async def run_event_loop_lag_sampler(*, interval_seconds: float = _INTERVAL_SECONDS) -> None:
    """Observe ``event_loop_lag_seconds`` forever. A blocked loop shows as one late wake of its full length."""
    from zerg.metrics import event_loop_lag_seconds

    while True:
        before = time.monotonic()
        await asyncio.sleep(interval_seconds)
        event_loop_lag_seconds.observe(max(0.0, time.monotonic() - before - interval_seconds))
