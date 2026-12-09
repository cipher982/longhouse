"""A user write whose catalog call runs out its deadline is a typed, retryable 503.

david010, 2026-12-09 17:49Z: right after a deploy catalogd was saturated by
catch-up, and ``POST /api/sessions/{id}/input`` plus the session preferences
PATCH answered 500. The catalog client's 1 s deadline raised
``CatalogUnavailable`` out of the route; with no handler for it Starlette's
ServerErrorMiddleware sent a plain-text 500 (response started) and re-raised,
which SafeErrorResponseMiddleware logged as "Exception after response started".

These tests drive the real ``app`` (every middleware) with a real
``CatalogClient`` whose daemon never answers, so the exception type and the
deadline path are the production ones.
"""

from __future__ import annotations

import asyncio
import os
from types import SimpleNamespace
from uuid import uuid4

from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import pytest
from fastapi.testclient import TestClient

from zerg.catalogd.client import CatalogClient
from zerg.dependencies.browser_auth import get_current_browser_user
from zerg.dependencies.browser_route_auth import get_current_browser_route_user

_AUTH = {"Authorization": "Bearer test"}


@pytest.fixture
def hung_catalog(monkeypatch, tmp_path):
    """A catalog client whose daemon accepts the call and never answers."""

    client = CatalogClient(tmp_path / "catalogd.sock", default_timeout_seconds=0.05)
    attempts: list[str] = []

    async def never_answers(method, params, timeout_seconds):
        attempts.append(method)
        await asyncio.sleep(30)

    monkeypatch.setattr(client, "_call_once", never_answers)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: client)
    return attempts


@pytest.fixture
def api():
    from zerg.main import api_app
    from zerg.main import app

    user = SimpleNamespace(id=7, owner_id=7, role="USER")
    saved = dict(api_app.dependency_overrides)
    api_app.dependency_overrides[get_current_browser_route_user] = lambda: user
    api_app.dependency_overrides[get_current_browser_user] = lambda: user
    try:
        yield TestClient(app, raise_server_exceptions=False, backend="asyncio")
    finally:
        api_app.dependency_overrides.clear()
        api_app.dependency_overrides.update(saved)


def _assert_typed_wait(response):
    assert response.status_code == 503, response.text
    assert response.headers["content-type"].startswith("application/json")
    assert int(response.headers["retry-after"]) >= 1
    body = response.json()
    assert body["retryable"] is True
    # A deadline lost the answer, not the write: the retry must reuse its request id.
    assert body["outcome_unknown"] is True


def test_preferences_patch_with_a_busy_catalog_is_a_typed_503(api, hung_catalog):
    response = api.patch(f"/api/timeline/sessions/{uuid4()}/preferences", json={"done": True}, headers=_AUTH)
    _assert_typed_wait(response)
    assert hung_catalog == ["session.preferences.update.v2"]


def test_session_input_with_a_busy_catalog_is_a_typed_503_and_the_retry_reuses_its_id(api, hung_catalog, monkeypatch):
    from zerg.routers import session_chat

    session = SimpleNamespace(id=uuid4(), command_family="console_turn", owner_id=7)
    monkeypatch.setattr(session_chat, "_load_session_for_continuation", lambda *_a, **_k: session)

    body = {"text": "hello", "intent": "auto", "client_request_id": "send-deadline-1"}
    first = api.post(f"/api/sessions/{session.id}/input", json=body, headers=_AUTH)
    _assert_typed_wait(first)
    # Re-sending the same client_request_id is the supported way to resolve it.
    second = api.post(f"/api/sessions/{session.id}/input", json=body, headers=_AUTH)
    _assert_typed_wait(second)
    assert hung_catalog, "the send must have reached the catalog"
