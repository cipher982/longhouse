"""The public port opens only after the timeline's first page reads at steady-state speed."""

from __future__ import annotations

from pathlib import Path

import pytest
import uvicorn

from zerg.cli import runtime_server
from zerg.cli.runtime_server import RuntimeServer
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.serving_warmup import warm_before_public_bind
from zerg.services.serving_warmup import warm_timeline_first_page


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


def _reader(clock: FakeClock, outcomes: list[float | Exception]):
    calls: list[int] = []

    def read_page(owner_id: int) -> object:
        calls.append(owner_id)
        outcome = outcomes.pop(0)
        if isinstance(outcome, Exception):
            clock.now += 3.25
            raise outcome
        clock.now += outcome
        return {"sessions": []}

    return read_page, calls


def test_cold_reads_repeat_until_one_is_at_steady_state_speed() -> None:
    clock = FakeClock()
    # The 2026-12-13 david010 shape: two reads run out the catalog budget,
    # one succeeds slowly, then reads are back to steady state.
    read_page, calls = _reader(
        clock,
        [CatalogReadError("deadline_exceeded", "late"), CatalogReadError("deadline_exceeded", "late"), 2.879, 0.25],
    )

    result = warm_timeline_first_page(owner=lambda: 1, read_page=read_page, clock=clock, sleep=clock.sleep)

    assert result.state == "warm"
    assert calls == [1, 1, 1, 1]
    assert result.reads_ms == [3250.0, 3250.0, 2879.0, 250.0]
    assert result.last_error == "CatalogReadError: deadline_exceeded"


def test_a_fast_first_read_costs_one_read() -> None:
    clock = FakeClock()
    read_page, calls = _reader(clock, [0.2])

    result = warm_timeline_first_page(owner=lambda: 7, read_page=read_page, clock=clock, sleep=clock.sleep)

    assert result.state == "warm"
    assert calls == [7]


def test_a_tenant_with_no_owner_has_nothing_to_warm() -> None:
    clock = FakeClock()
    read_page, calls = _reader(clock, [])

    result = warm_timeline_first_page(owner=lambda: None, read_page=read_page, clock=clock, sleep=clock.sleep)

    assert result.state == "no_owner"
    assert calls == []


def test_a_catalog_that_stays_slow_is_served_after_the_budget() -> None:
    clock = FakeClock()
    read_page, calls = _reader(clock, [CatalogReadError("catalog_unavailable", "down")] * 20)

    result = warm_timeline_first_page(owner=lambda: 1, read_page=read_page, clock=clock, sleep=clock.sleep, budget_seconds=15.0)

    assert result.state == "budget_spent"
    assert 15.0 <= clock.now < 15.0 + 3.25 + 0.2
    assert len(calls) == 5


@pytest.mark.asyncio
async def test_the_public_port_opens_only_after_the_warmup(monkeypatch) -> None:
    order: list[str] = []

    async def no_uvicorn_startup(self, sockets=None) -> None:
        order.append("uvicorn_loopback")

    async def warmup() -> None:
        order.append("warmup")

    async def start_frontend(self) -> None:
        order.append("public_port")

    async def watch_frontend(self) -> None:
        return None

    monkeypatch.setattr(uvicorn.Server, "startup", no_uvicorn_startup)
    monkeypatch.setattr(RuntimeServer, "_start_frontend", start_frontend)
    monkeypatch.setattr(RuntimeServer, "_watch_frontend", watch_frontend)
    server = RuntimeServer(
        uvicorn.Config("zerg.main:app"),
        frontend_bin=Path("/bin/true"),
        frontend_bind=("0.0.0.0", 8000),
        before_public_bind=warmup,
    )

    await server.startup()

    assert order == ["uvicorn_loopback", "warmup", "public_port"]


@pytest.mark.asyncio
async def test_a_stop_during_the_warmup_never_opens_the_public_port(monkeypatch) -> None:
    started: list[str] = []

    async def no_uvicorn_startup(self, sockets=None) -> None:
        return None

    async def start_frontend(self) -> None:
        started.append("public_port")

    monkeypatch.setattr(uvicorn.Server, "startup", no_uvicorn_startup)
    monkeypatch.setattr(RuntimeServer, "_start_frontend", start_frontend)
    server = RuntimeServer(uvicorn.Config("zerg.main:app"), frontend_bin=Path("/bin/true"), frontend_bind=("0.0.0.0", 8000))

    async def warmup_interrupted_by_sigterm() -> None:
        server.should_exit = True

    server._before_public_bind = warmup_interrupted_by_sigterm

    await server.startup()

    assert started == []


def test_the_hosted_server_warms_before_binding(monkeypatch) -> None:
    captured: dict[str, object] = {}

    def capture_run(self, sockets=None) -> None:
        captured["before_public_bind"] = self._before_public_bind
        captured["frontend_bind"] = self._frontend_bind

    monkeypatch.setattr(runtime_server, "find_rust_runtime_binary", lambda: Path("/bin/true"))
    monkeypatch.setattr(runtime_server, "_live_catalog_is_file_backed", lambda: True)
    monkeypatch.setattr(RuntimeServer, "run", capture_run)

    runtime_server.run_runtime_server("zerg.main:app", reload=False, host="0.0.0.0", port=8000)

    assert captured["before_public_bind"] is warm_before_public_bind
    assert captured["frontend_bind"] == ("0.0.0.0", 8000)
