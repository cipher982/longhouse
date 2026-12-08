"""Derived work waits while a machine moves its history in (history_import_gate)."""

from __future__ import annotations

import asyncio

import pytest

import zerg.services.render_shadow as render_shadow
from zerg.services.search_v2_projector import SearchV2Projector
from zerg.services.semantic_v2_projector import SemanticV2Projector


class _Catalog:
    def __init__(self) -> None:
        self.calls: list[str] = []

    async def call(self, method, params=None, **_kwargs):
        self.calls.append(method)
        raise AssertionError(f"derived work touched the catalog during an import: {method}")


class _Gate:
    def __init__(self, answers: list[bool | BaseException]) -> None:
        self.answers = answers

    async def active(self, _observed_at) -> bool:
        answer = self.answers.pop(0)
        if isinstance(answer, BaseException):
            raise answer
        return answer


@pytest.mark.asyncio
async def test_search_projection_waits_for_history_import():
    catalog = _Catalog()
    projector = SearchV2Projector(catalog=catalog, search=_Catalog(), render_workers=object(), import_gate=_Gate([True]))

    assert await projector.run_once() == 0
    assert catalog.calls == []


@pytest.mark.asyncio
async def test_semantic_projection_waits_for_history_import():
    catalog = _Catalog()
    projector = SemanticV2Projector(catalog=catalog, render_workers=object(), raw_workers=object(), import_gate=_Gate([True]))

    assert await projector.run_once() == 0
    assert catalog.calls == []


@pytest.mark.asyncio
async def test_render_shadow_sweep_waits_for_history_import(monkeypatch):
    monkeypatch.setattr(render_shadow, "IMPORT_YIELD_RECHECK_SECONDS", 0)
    catalog = _Catalog()
    gate = _Gate([True, True, asyncio.CancelledError()])

    with pytest.raises(asyncio.CancelledError):
        await render_shadow._sweep(catalog, object(), object(), object(), gate)
    assert catalog.calls == []
    assert gate.answers == []
