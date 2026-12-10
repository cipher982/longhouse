"""Take the request scheme from a hosted tenant's own proxy, and nothing else.

A hosted Runtime Host sits behind Cloudflare and zerg-caddy, which reaches it
from a private address on the tenant's ingress network, so uvicorn (which
trusts forwarded headers from loopback only) saw every request as http and
redirects it generated pointed at ``http://``. Trusting that peer in uvicorn's
own proxy handling would also rewrite the client address from
``X-Forwarded-For``, which rate limits and the access log read. This sets only
``scope["scheme"]`` from ``X-Forwarded-Proto``, only on a hosted tenant
(``CONTROL_PLANE_URL`` set; it publishes no port, so a private peer is the
host's own ingress), and only from a private or loopback peer. The client
address is never touched. Self-hosted instances keep uvicorn's behavior
(``FORWARDED_ALLOW_IPS``).
"""

from __future__ import annotations

import ipaddress
import os

from starlette.types import ASGIApp
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

# RFC 1918, loopback and IPv6 unique-local: where Docker puts the ingress peer.
_PROXY_NETWORKS = tuple(
    ipaddress.ip_network(cidr) for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8", "::1/128", "fc00::/7")
)
_SCHEMES = {
    "http": {"http": "http", "https": "https"},
    "websocket": {"http": "ws", "https": "wss"},
}


def _private_peer(scope: Scope) -> bool:
    client = scope.get("client")
    if not client:
        return False
    try:
        address = ipaddress.ip_address(str(client[0]))
    except ValueError:
        return False
    if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped is not None:
        address = address.ipv4_mapped
    return any(address in network for network in _PROXY_NETWORKS)


class ForwardedProtoMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        schemes = _SCHEMES.get(scope["type"])
        if schemes and os.getenv("CONTROL_PLANE_URL", "").strip() and _private_peer(scope):
            forwarded = next((value for name, value in scope.get("headers", ()) if name == b"x-forwarded-proto"), None)
            proto = forwarded.decode("latin-1").split(",")[0].strip().lower() if forwarded else ""
            if proto in schemes:
                # Mutate in place rather than copying scope: outer middlewares
                # (notably RequestMetricsMiddleware) read scope["route"] after
                # self.app returns, and a shallow copy hides the matched route.
                scope["scheme"] = schemes[proto]
        await self.app(scope, receive, send)
