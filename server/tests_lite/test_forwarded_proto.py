"""Redirects a hosted tenant generates keep the scheme the browser used.

Behind Cloudflare and zerg-caddy a tenant saw every request as plain http, so
a trailing-slash redirect sent the browser to http://<tenant>/... The tenant
takes the scheme from its proxy's X-Forwarded-Proto, and only the scheme: the
client address that rate limits and the access log read is never rewritten.
"""

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import httpx
import pytest
from fastapi import FastAPI
from fastapi import Request
from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

from zerg.main import app
from zerg.middleware.forwarded_proto import ForwardedProtoMiddleware


async def _get(target, path: str, *, peer: str, headers: dict[str, str]) -> httpx.Response:
    # uvicorn wraps every app in ProxyHeadersMiddleware with its default trust (loopback).
    transport = httpx.ASGITransport(app=ProxyHeadersMiddleware(target, trusted_hosts="127.0.0.1"), client=(peer, 41234))
    # testserver: auth is off in tests, and the host guard then answers only local names.
    async with httpx.AsyncClient(transport=transport, base_url="http://testserver") as client:
        return await client.get(path, headers=headers)


async def _redirect_location(peer: str) -> str:
    response = await _get(app, "/api/agents/sessions/", peer=peer, headers={"X-Forwarded-Proto": "https"})
    assert response.status_code in (307, 308), response.status_code
    return response.headers["location"]


@pytest.mark.asyncio
async def test_hosted_tenant_redirect_keeps_https_from_its_proxy(monkeypatch):
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.longhouse.ai")
    # zerg-caddy's address on the tenant's ingress network.
    assert await _redirect_location("10.0.19.2") == "https://testserver/api/agents/sessions"
    # A public or tailnet peer cannot choose the scheme.
    assert (await _redirect_location("100.64.1.2")).startswith("http://")
    assert (await _redirect_location("8.8.8.8")).startswith("http://")


@pytest.mark.asyncio
async def test_self_host_scheme_is_left_to_uvicorn(monkeypatch):
    monkeypatch.delenv("CONTROL_PLANE_URL", raising=False)
    assert (await _redirect_location("10.0.19.2")).startswith("http://")
    assert (await _redirect_location("127.0.0.1")).startswith("https://")  # uvicorn trusts loopback


@pytest.mark.asyncio
async def test_forwarded_for_never_replaces_the_peer_address(monkeypatch):
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.longhouse.ai")
    echo = FastAPI()

    @echo.get("/whoami")
    async def whoami(request: Request):
        return {"client": request.client.host, "scheme": request.url.scheme}

    response = await _get(
        ForwardedProtoMiddleware(echo),
        "/whoami",
        peer="10.0.19.3",
        headers={"X-Forwarded-Proto": "https", "X-Forwarded-For": "203.0.113.9"},
    )
    assert response.json() == {"client": "10.0.19.3", "scheme": "https"}
