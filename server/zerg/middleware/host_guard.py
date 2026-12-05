"""Refuse requests addressed to a foreign host name while auth is disabled.

With auth disabled the server trusts every request that reaches it, and a
loopback bind is the only thing keeping it private. A browser page can defeat
that boundary by re-pointing its own DNS name at 127.0.0.1: the page then talks
to this server as "same-origin", and the Host header still carries the page's
name. A name that is not ``localhost`` and not an IP literal is therefore never
a legitimate local caller. IP literals are safe because nobody else can serve a
page from that origin.

An operator who deliberately runs without auth on a public name opts out with
``LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1`` (``longhouse-server serve
--allow-public-no-auth`` sets it) or runs the read-only demo (``DEMO_MODE``).
When auth is enabled the check is off: a rebound page holds no credential.
"""

from __future__ import annotations

import importlib
import ipaddress
import os
from typing import Any
from typing import Mapping

from starlette.types import ASGIApp
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

_TRUTHY = {"1", "true", "yes", "on"}

# Starlette's in-process TestClient addresses the app as http://testserver.
_TEST_CLIENT_HOST = "testserver"

# Paths that carry their own complete credential gate, independent of
# AUTH_DISABLED. /metrics accepts a bearer token from a scraper that may only
# know the host by a Docker name such as host.docker.internal.
_SELF_GATED_PATHS = frozenset({"/metrics"})

_FORWARDING_HEADERS = ("x-forwarded-for", "forwarded", "x-real-ip")
_LOOPBACK_CLIENTS = frozenset({"127.0.0.1", "::1", "localhost"})

_BAD_HOST_BODY = (
    b'{"detail":"Invalid host header: with auth disabled this server answers only localhost '
    b'and IP addresses. Enable auth, or set LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1 to serve other names."}'
)


def _truthy(value: str | None) -> bool:
    return bool(value) and value.strip().lower() in _TRUTHY


def public_no_auth_opted_in() -> bool:
    """True when the operator explicitly chose to serve without auth on any host."""

    return _truthy(os.environ.get("LONGHOUSE_ALLOW_PUBLIC_NO_AUTH"))


def _host_name(host_header: str) -> str | None:
    """Return the host part of a Host header value, or None when malformed."""

    host = host_header.strip()
    if host.startswith("["):
        end = host.find("]")
        if end < 0:
            return None
        name, rest = host[1:end], host[end + 1 :]
        if rest and not (rest.startswith(":") and rest[1:].isascii() and rest[1:].isdigit()):
            return None
        return name
    name, sep, port = host.rpartition(":")
    if not sep:
        return host
    if not (port.isascii() and port.isdigit()):
        return None
    return name


def is_rebinding_safe_host(host_header: str | None) -> bool:
    """True for ``localhost`` or an IP literal (any port); False for any other name.

    A missing Host header is treated as safe: every browser sends one, so its
    absence means a non-browser client.
    """

    if host_header is None:
        return True
    name = _host_name(host_header)
    if not name:
        return False
    if name.lower() == "localhost":
        return True
    try:
        ipaddress.ip_address(name)
    except ValueError:
        return False
    return True


def is_direct_loopback_request(request: Any) -> bool:
    """True when a request comes straight from this machine, not through a proxy.

    Loopback alone is not enough: a same-host reverse proxy makes every public
    request arrive from 127.0.0.1, and a rebound browser page arrives from
    127.0.0.1 under a foreign Host name.
    """

    client = getattr(request, "client", None)
    if getattr(client, "host", None) not in _LOOPBACK_CLIENTS:
        return False
    headers: Mapping[str, str] = getattr(request, "headers", {}) or {}
    if any(headers.get(name) for name in _FORWARDING_HEADERS):
        return False
    return is_rebinding_safe_host(headers.get("host"))


def _scope_host(scope: Scope) -> str | None:
    for key, value in scope.get("headers") or ():
        if key == b"host":
            return value.decode("latin-1")
    return None


class HostGuardMiddleware:
    """Reject foreign Host names on HTTP and WebSocket requests while auth is off."""

    def __init__(self, app: ASGIApp, *, allow_any_host: bool = False) -> None:
        self.app = app
        self.allow_any_host = allow_any_host
        # Read the auth switch per request from the module the auth
        # dependencies read it from, so the guard and auth never disagree.
        self._auth = importlib.import_module("zerg.dependencies.auth")

    def _host_allowed(self, host: str | None) -> bool:
        if is_rebinding_safe_host(host):
            return True
        return host == _TEST_CLIENT_HOST and _truthy(os.environ.get("TESTING"))

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        scope_type = scope["type"]
        if (
            scope_type not in ("http", "websocket")
            or self.allow_any_host
            or not self._auth.AUTH_DISABLED
            or (scope_type == "http" and scope.get("path") in _SELF_GATED_PATHS)
        ):
            await self.app(scope, receive, send)
            return

        if self._host_allowed(_scope_host(scope)):
            await self.app(scope, receive, send)
            return

        if scope_type == "websocket":
            # A close before accept is answered with HTTP 403.
            await send({"type": "websocket.close", "code": 1008, "reason": "Invalid host header"})
            return
        await send(
            {
                "type": "http.response.start",
                "status": 400,
                "headers": [
                    (b"content-type", b"application/json"),
                    (b"content-length", str(len(_BAD_HOST_BODY)).encode()),
                ],
            }
        )
        await send({"type": "http.response.body", "body": _BAD_HOST_BODY})


__all__ = [
    "HostGuardMiddleware",
    "is_direct_loopback_request",
    "is_rebinding_safe_host",
    "public_no_auth_opted_in",
]
