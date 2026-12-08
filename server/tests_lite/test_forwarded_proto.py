"""Redirects a Runtime Host generates keep the scheme the browser used.

Behind Cloudflare and zerg-caddy a tenant saw every request as plain http, so
a trailing-slash redirect sent the browser to http://<tenant>/... The proxy
sets X-Forwarded-Proto; uvicorn honors it only from the peers serve trusts.
"""

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import httpx
import pytest
from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

from zerg.cli.serve import forwarded_allow_ips
from zerg.main import app


async def _redirect_location(*, peer: str, trusted: str | None, proto: str = "https") -> str:
    # The same middleware uvicorn wraps the app in, with the trust list serve passes.
    wrapped = ProxyHeadersMiddleware(app, trusted_hosts=trusted or "127.0.0.1")
    transport = httpx.ASGITransport(app=wrapped, client=(peer, 41234))
    # testserver: auth is off in tests, and the host guard then answers only local names.
    async with httpx.AsyncClient(transport=transport, base_url="http://testserver") as client:
        response = await client.get("/api/agents/sessions/", headers={"X-Forwarded-Proto": proto})
    assert response.status_code in (307, 308), response.status_code
    return response.headers["location"]


@pytest.mark.asyncio
async def test_hosted_tenant_redirect_keeps_https_from_its_proxy(monkeypatch):
    monkeypatch.delenv("FORWARDED_ALLOW_IPS", raising=False)
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.longhouse.ai")
    trusted = forwarded_allow_ips()

    # zerg-caddy's address on the tenant's ingress network.
    location = await _redirect_location(peer="10.0.19.2", trusted=trusted)
    assert location == "https://testserver/api/agents/sessions"

    # A peer outside the private ranges cannot choose the scheme.
    assert (await _redirect_location(peer="203.0.113.9", trusted=trusted)).startswith("http://")


@pytest.mark.asyncio
async def test_self_host_trusts_loopback_unless_forwarded_allow_ips_names_the_proxy(monkeypatch):
    monkeypatch.delenv("CONTROL_PLANE_URL", raising=False)
    monkeypatch.delenv("FORWARDED_ALLOW_IPS", raising=False)
    assert forwarded_allow_ips() is None  # uvicorn's default: loopback only
    assert (await _redirect_location(peer="127.0.0.1", trusted=None)).startswith("https://")
    assert (await _redirect_location(peer="10.0.19.2", trusted=None)).startswith("http://")

    # An operator who names their proxy keeps control, hosted or not.
    monkeypatch.setenv("FORWARDED_ALLOW_IPS", "192.168.1.5")
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.longhouse.ai")
    assert forwarded_allow_ips() is None
