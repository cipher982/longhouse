"""The render shadow sweep stays off the catalog right after boot (render_shadow._sweep)."""

from __future__ import annotations

import asyncio

import pytest

import zerg.services.render_shadow as render_shadow


class _Catalog:
    def __init__(self) -> None:
        self.calls: list[str] = []

    async def call(self, method, params=None, **_kwargs):
        self.calls.append(method)
        raise AssertionError(f"the sweep called the catalog during its boot quiet period: {method}")


@pytest.mark.asyncio
async def test_sweep_waits_out_the_boot_quiet_period_before_its_first_candidates_scan():
    catalog = _Catalog()

    with pytest.raises(TimeoutError):
        await asyncio.wait_for(render_shadow._sweep(catalog, object(), object(), object(), None, boot_quiet=30.0), timeout=0.2)
    assert catalog.calls == []


def test_boot_quiet_defaults_to_two_minutes_and_reads_the_override(monkeypatch):
    monkeypatch.delenv("LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS", raising=False)
    assert render_shadow.boot_quiet_seconds() == 120.0
    monkeypatch.setenv("LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS", "0")
    assert render_shadow.boot_quiet_seconds() == 0.0
    monkeypatch.setenv("LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS", "not-a-number")
    assert render_shadow.boot_quiet_seconds() == 120.0
