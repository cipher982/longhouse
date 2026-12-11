"""``http_request_seconds{route,method,status_class}``: one histogram for every HTTP route.

Pure ASGI, so it never re-streams a body. The route label is the matched route
template (``/api/timeline/sessions/{session_id}``), read from ``scope["route"]``
after the app has routed the request, never the raw path, so label cardinality
is bounded by the app's own route table. Server-sent event responses are
long-lived and excluded (their latency is ``stream_push_seconds``); WebSocket
scopes are not HTTP and pass straight through.
"""

from __future__ import annotations

import time

from starlette.types import ASGIApp
from starlette.types import Message
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

from zerg.metrics import http_request_seconds
from zerg.speed.ledger import observe

_METHODS = frozenset({"GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"})
UNMATCHED_ROUTE = "unmatched"
# Monotonic time this middleware first saw the request.
RECEIVED_AT_SCOPE_KEY = "longhouse.received_monotonic"


def route_template(scope: Scope) -> str:
    route = scope.get("route")
    path = getattr(route, "path", None)
    if not isinstance(path, str):
        return UNMATCHED_ROUTE
    return f"{scope.get('root_path') or ''}{path}" or "/"


class RequestMetricsMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return

        started = time.monotonic()
        # The transcript latency trace times ingest from here, before auth.
        scope[RECEIVED_AT_SCOPE_KEY] = started
        status_code = 0
        streaming = False

        async def send_with_status(message: Message) -> None:
            nonlocal status_code, streaming
            if message["type"] == "http.response.start":
                status_code = int(message["status"])
                for key, value in message.get("headers") or ():
                    if key.lower() == b"content-type" and value.startswith(b"text/event-stream"):
                        streaming = True
                        break
            await send(message)

        try:
            await self.app(scope, receive, send_with_status)
        finally:
            if not streaming:
                method = str(scope.get("method") or "").upper()
                labels = {
                    "route": route_template(scope),
                    "method": method if method in _METHODS else "other",
                    # No response at all is an unhandled error, which the
                    # client sees as a 500.
                    "status_class": f"{(status_code or 500) // 100}xx",
                }
                session_id = (scope.get("path_params") or {}).get("session_id")
                observe(
                    http_request_seconds,
                    time.monotonic() - started,
                    labels,
                    exemplar=("session", str(session_id)) if session_id else None,
                )
