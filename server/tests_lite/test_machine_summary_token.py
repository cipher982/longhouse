"""The machine-summary token reads one route and nothing else."""

from __future__ import annotations

import os
import time
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401
from zerg.auth import machine_summary_token as mst  # noqa: E402

OWNER_EMAIL = "owner@machine-summary.test"


def _headers(token: str) -> dict[str, str]:
    return {"X-Agents-Token": token}


def test_token_round_trips_and_rejects_tampering(monkeypatch):
    token, expires_at = mst.issue_machine_summary_token(owner_id=7)
    parsed = mst.validate_machine_summary_token(token)
    assert parsed is not None and parsed.owner_id == 7 and parsed.expires_at == expires_at
    payload, _, mac = token[len(mst.MACHINE_SUMMARY_TOKEN_PREFIX) :].partition(".")
    forged = mst._b64(b'{"sub":8,"scp":"machine_summary:read","exp":%d}' % (expires_at,))
    assert mst.validate_machine_summary_token(f"zms_{forged}.{mac}") is None
    assert mst.validate_machine_summary_token("zms_" + payload) is None
    assert mst.validate_machine_summary_token("zms_.") is None


def test_token_expires():
    token, _ = mst.issue_machine_summary_token(owner_id=7, lifetime_seconds=-1)
    assert mst.validate_machine_summary_token(token) is None


def test_token_is_bound_to_the_tenant_secret(monkeypatch):
    token, _ = mst.issue_machine_summary_token(owner_id=7)
    settings = mst.get_settings()
    monkeypatch.setattr(type(settings), "internal_api_secret", "another-tenant-secret", raising=False)
    monkeypatch.setattr(mst, "get_settings", lambda: type("S", (), {"internal_api_secret": "another-tenant-secret"})())
    assert mst.validate_machine_summary_token(token) is None


def test_only_the_summary_route_is_allowed():
    assert mst.machine_summary_token_allowed("GET", "/agents/machines/summary")
    for method, path in [
        ("POST", "/agents/machines/summary"),
        ("GET", "/agents/machines"),
        ("GET", "/agents/sessions"),
        ("POST", "/agents/heartbeat"),
    ]:
        assert not mst.machine_summary_token_allowed(method, path)


def test_summary_route_accepts_token_and_everything_else_refuses(live_catalog, live_catalog_client):  # noqa: F811
    owner = live_catalog.create_user(OWNER_EMAIL)
    token, _ = mst.issue_machine_summary_token(owner_id=owner)
    sid = str(uuid4())

    ok = live_catalog_client.get("/agents/machines/summary", headers=_headers(token))
    assert ok.status_code == 200, ok.text
    assert "machines" in ok.json()

    refused = [
        live_catalog_client.get("/agents/machines", headers=_headers(token)),
        live_catalog_client.get("/agents/machines/health", headers=_headers(token)),
        live_catalog_client.get("/agents/sessions", headers=_headers(token)),
        live_catalog_client.get(f"/agents/sessions/{sid}", headers=_headers(token)),
        live_catalog_client.get(f"/agents/sessions/{sid}/events", headers=_headers(token)),
        live_catalog_client.get("/agents/recall?q=x", headers=_headers(token)),
        live_catalog_client.post("/agents/machines/summary", headers=_headers(token), json={}),
        live_catalog_client.post(f"/agents/sessions/{sid}/send-live", headers=_headers(token), json={"message": "hi"}),
        live_catalog_client.post(f"/sessions/{sid}/send-live", headers=_headers(token), json={"message": "hi"}),
        live_catalog_client.post("/agents/heartbeat", headers=_headers(token), json={}),
        live_catalog_client.post("/agents/directed-inputs", headers=_headers(token), json={}),
    ]
    for response in refused:
        assert response.status_code in (401, 403, 404, 405), (response.request.url, response.status_code)
    # The agents-surface routes that exist answer 403, not a body.
    assert refused[0].status_code == 403 and refused[2].status_code == 403 and refused[9].status_code == 403


def test_token_is_not_accepted_as_a_bearer_or_cookie(live_catalog, live_catalog_client):  # noqa: F811
    owner = live_catalog.create_user(OWNER_EMAIL)
    token, _ = mst.issue_machine_summary_token(owner_id=owner)
    for path in ("/timeline/machines/summary", "/devices/tokens", "/agents/sessions"):
        response = live_catalog_client.get(path, headers={"Authorization": f"Bearer {token}"})
        assert response.status_code in (401, 403), (path, response.status_code)


def test_invalid_or_expired_token_is_401(live_catalog, live_catalog_client):  # noqa: F811
    owner = live_catalog.create_user(OWNER_EMAIL)
    expired, _ = mst.issue_machine_summary_token(owner_id=owner, lifetime_seconds=-5)
    assert live_catalog_client.get("/agents/machines/summary", headers=_headers(expired)).status_code == 401
    assert live_catalog_client.get("/agents/machines/summary", headers=_headers("zms_garbage.garbage")).status_code == 401


def test_mint_route_needs_the_internal_secret(live_catalog_client, monkeypatch):  # noqa: F811
    from zerg.routers import internal_machine_summary_token as route

    class _Catalogd:
        async def call(self, method, params):
            assert method == "auth.owner.get.v2"
            return {"found": True, "owner_id": 42}

    monkeypatch.setattr(route, "get_catalogd_client", lambda: _Catalogd())
    assert live_catalog_client.post("/internal/machine-summary-token").status_code == 401
    assert live_catalog_client.post("/internal/machine-summary-token", headers={"X-Internal-Token": "wrong"}).status_code == 401
    good = live_catalog_client.post(
        "/internal/machine-summary-token", headers={"X-Internal-Token": route.get_settings().internal_api_secret}
    )
    assert good.status_code == 200, good.text
    body = good.json()
    assert body["scope"] == "machine_summary:read" and body["expires_at"] > time.time()
    assert mst.validate_machine_summary_token(body["token"]).owner_id == 42


def test_token_is_bound_to_the_tenant_audience(monkeypatch):
    token, _ = mst.issue_machine_summary_token(owner_id=7)
    monkeypatch.setattr(mst, "_managed_session_audience", lambda: "another-tenant")
    assert mst.validate_machine_summary_token(token) is None


def test_api_prefixed_paths_are_judged_like_the_mounted_routes(monkeypatch):
    """The workflow calls /api/agents/machines/summary; the dependency strips /api before the allowlist."""
    from fastapi import HTTPException
    from starlette.requests import Request

    from zerg.dependencies.agents_auth import verify_agents_token

    from zerg.dependencies import agents_auth

    monkeypatch.setattr(agents_auth, "get_settings", lambda: type("S", (), {"auth_disabled": False, "testing": True})())
    token, _ = mst.issue_machine_summary_token(owner_id=5)

    def call(method: str, path: str):
        scope = {"type": "http", "method": method, "path": path, "headers": [(b"x-agents-token", token.encode())], "query_string": b""}
        return verify_agents_token(Request(scope))

    assert call("GET", "/api/agents/machines/summary").owner_id == 5
    for method, path in [("GET", "/api/agents/sessions"), ("POST", "/api/agents/machines/summary"), ("GET", "/api/agents/machines")]:
        with pytest.raises(HTTPException) as refused:
            call(method, path)
        assert refused.value.status_code == 403
