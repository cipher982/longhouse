"""The permanent sampler must see a blocked event loop."""

import asyncio
import time

import pytest


@pytest.mark.asyncio
async def test_the_permanent_sampler_observes_a_blocked_loop_as_one_late_wake():
    from prometheus_client import REGISTRY

    from zerg.services import event_loop_lag

    def bucket_count(le: str) -> float:
        return REGISTRY.get_sample_value("event_loop_lag_seconds_bucket", {"le": le}) or 0.0

    before_count = REGISTRY.get_sample_value("event_loop_lag_seconds_count") or 0.0
    before_under = bucket_count("0.19")
    task = asyncio.create_task(event_loop_lag.run_event_loop_lag_sampler(interval_seconds=0.01))
    try:
        await asyncio.sleep(0.05)
        time.sleep(0.25)
        await asyncio.sleep(0.05)
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
    count = REGISTRY.get_sample_value("event_loop_lag_seconds_count") - before_count
    slow = count - (bucket_count("0.19") - before_under)  # samples above 190 ms
    assert count >= 3
    assert slow == 1
