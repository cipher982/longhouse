"""When the storage-v2 title reconciler reads the catalog.

The reconciler used to poll `storage.session.title.candidates.v2` twice a
second forever (86 ms p50 on dogfood, about 100 calls a minute), plus a
dependency write each tick. It is a backstop: ingest schedules a new session's
title itself. These tests pin that an idle reconciler stays off the catalog and
that every signal that can make an obligation due still wakes it promptly.
"""

from __future__ import annotations

import asyncio
import time
from collections import Counter
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace

import pytest

import zerg.services.storage_session_titles as storage_titles

IDLE_WINDOW_SECONDS = 3.0


@pytest.fixture
def reconciler(monkeypatch):
    monkeypatch.setenv("AI_TITLES_AND_SUMMARIES_ENABLED", "1")
    monkeypatch.setattr(storage_titles, "get_settings", lambda: SimpleNamespace(llm_disabled=False, title_relay_enabled=False))
    monkeypatch.setattr(storage_titles, "_dependency_identity", lambda: {"provider": "fake"})
    monkeypatch.setattr(storage_titles, "_scheduled_tasks", {})
    monkeypatch.setattr(storage_titles, "_capacity_deferred", False)
    monkeypatch.setattr(storage_titles, "_reconcile_requested", False)
    monkeypatch.setattr(storage_titles, "_reconcile_due_at", None)

    state = SimpleNamespace(calls=Counter(), poll_times=[], candidates=[], polled=asyncio.Event())

    async def fake_catalog_call(method, _params):
        state.calls[method] += 1
        if method == "storage.session.title.candidates.v2":
            state.poll_times.append(time.monotonic())
            state.polled.set()
            return {"sessions": list(state.candidates)}
        return {}

    monkeypatch.setattr(storage_titles, "_catalog_call", fake_catalog_call)
    return state


async def _wait_for_poll(state, *, count: int, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while len(state.poll_times) < count:
        state.polled.clear()
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise AssertionError(f"reconciler made {len(state.poll_times)} polls, expected {count}")
        try:
            await asyncio.wait_for(state.polled.wait(), timeout=remaining)
        except TimeoutError:
            pass


@pytest.mark.asyncio
async def test_idle_reconciler_reads_the_catalog_once_not_twice_a_second(reconciler):
    task = asyncio.create_task(storage_titles.run_storage_title_reconciler())
    try:
        await asyncio.sleep(IDLE_WINDOW_SECONDS)
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
    print(f"idle {IDLE_WINDOW_SECONDS:.0f}s: {dict(reconciler.calls)}")
    # The startup poll, then nothing until the idle poll. The fixed 0.5 s loop
    # made 6-7 of each here: ~120 calls a minute against the catalog.
    assert reconciler.calls == {
        "storage.session.title.dependency.reconcile.v2": 1,
        "storage.session.title.candidates.v2": 1,
    }


@pytest.mark.asyncio
async def test_a_reconcile_request_polls_within_the_minimum_interval(reconciler):
    task = asyncio.create_task(storage_titles.run_storage_title_reconciler())
    try:
        await _wait_for_poll(reconciler, count=1, timeout=2)
        storage_titles.request_storage_title_reconcile()
        await _wait_for_poll(reconciler, count=2, timeout=2)
        gap = reconciler.poll_times[1] - reconciler.poll_times[0]
        assert storage_titles.STORAGE_TITLE_RECONCILE_MIN_INTERVAL_SECONDS - 0.05 <= gap < 1.5
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)


@pytest.mark.asyncio
async def test_a_retry_time_from_the_catalog_wakes_the_reconciler_when_it_comes(reconciler):
    task = asyncio.create_task(storage_titles.run_storage_title_reconciler())
    try:
        await _wait_for_poll(reconciler, count=1, timeout=2)
        due = datetime.now(UTC) + timedelta(seconds=1.2)
        storage_titles._reconcile_at(due.isoformat())
        await _wait_for_poll(reconciler, count=2, timeout=3)
        assert datetime.now(UTC) >= due - timedelta(milliseconds=50)
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)


@pytest.mark.asyncio
async def test_a_row_failure_reports_its_retry_time_to_the_reconciler(reconciler, monkeypatch):
    """The worker hands the reconciler the catalog's retry time, not a guess."""

    retry_at = datetime.now(UTC) + timedelta(seconds=8)

    async def fail_call(method, _params):
        if method == "storage.session.title.fail.v2":
            return {"changed": True, "terminal": False, "retry_at": retry_at.isoformat()}
        return {}

    monkeypatch.setattr(storage_titles, "_catalog_call", fail_call)
    generated = await storage_titles.generate_storage_session_title(
        {
            "session_id": "00000000-0000-4000-8000-000000000001",
            # Whitespace sanitizes to no title text: a row-scoped failure.
            "first_user_message": "   ",
            "provider": "claude",
            "canonical_title_eligible": True,
        }
    )
    assert generated is False
    assert storage_titles._reconcile_due_at is not None
    assert 7 <= storage_titles._reconcile_due_at - time.monotonic() <= 8.5


@pytest.mark.asyncio
async def test_a_candidate_turned_away_for_capacity_is_found_when_a_worker_frees(reconciler, monkeypatch):
    release = asyncio.Event()
    started: list[str] = []

    async def slow_title(candidate):
        started.append(candidate["session_id"])
        await release.wait()
        return True

    monkeypatch.setattr(storage_titles, "generate_storage_session_title", slow_title)
    capacity = storage_titles.STORAGE_TITLE_MAX_CONCURRENCY
    reconciler.candidates = [{"session_id": f"session-{index}", "first_user_message": "name this session"} for index in range(capacity + 1)]
    task = asyncio.create_task(storage_titles.run_storage_title_reconciler())
    try:
        await _wait_for_poll(reconciler, count=1, timeout=2)
        await asyncio.sleep(0)
        assert len(started) == capacity
        # The overflow candidate is still owed; finishing work asks for it.
        reconciler.candidates = reconciler.candidates[capacity:]
        release.set()
        await _wait_for_poll(reconciler, count=2, timeout=2)
        await asyncio.sleep(0)
        assert started[-1] == f"session-{capacity}"
    finally:
        release.set()
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        await storage_titles.stop_storage_title_workers()
