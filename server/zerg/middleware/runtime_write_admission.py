"""Refuse mutating HTTP requests once the runtime has closed write admission.

A raw ASGI middleware, not ``@app.middleware("http")``: Starlette's
BaseHTTPMiddleware re-sends every response as a streamed body, and
JSONCompressionMiddleware deliberately passes streamed bodies through, so no
JSON response would leave the origin gzipped.

An admitted request counts as in flight until it starts its response; a long
streamed body does not hold shutdown. Once admission is closed (SIGTERM, see
``zerg.services.runtime_shutdown``) mutating requests and the runtime
WebSockets get the typed 503 ``runtime_restarting``.
"""

from __future__ import annotations

import asyncio
import json

from starlette.responses import JSONResponse
from starlette.types import ASGIApp
from starlette.types import Message
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

from zerg.services import runtime_admission as admission_module

_MUTATING_METHODS = frozenset({"POST", "PUT", "PATCH", "DELETE"})
_RUNTIME_WEBSOCKET_PATHS = frozenset({"/api/agents/control/ws", "/api/ws"})
_REQUEST_BODY_DISCARD_TIMEOUT_SECONDS = 1.0


async def _discard_body(receive: Receive) -> bool:
    """Consume a rejected request body, but never let a stalled upload hang its 503."""
    try:
        async with asyncio.timeout(_REQUEST_BODY_DISCARD_TIMEOUT_SECONDS):
            while True:
                message = await receive()
                if message["type"] == "http.disconnect":
                    return False
                if message["type"] == "http.request" and not message.get("more_body", False):
                    return True
    except TimeoutError:
        return False


async def _deny_websocket(scope: Scope, send: Send, content: dict) -> None:
    response = JSONResponse(status_code=503, content=content, headers={"Retry-After": "2"})
    if "websocket.http.response" not in scope.get("extensions", {}):
        await send({"type": "websocket.close", "code": 1013, "reason": json.dumps(content, separators=(",", ":"))})
        return
    await send({"type": "websocket.http.response.start", "status": response.status_code, "headers": response.raw_headers})
    await send({"type": "websocket.http.response.body", "body": response.body})


class RuntimeWriteAdmissionMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        path = scope.get("path", "")
        runtime = admission_module.runtime_admission()
        if scope["type"] == "websocket" and path.rstrip("/") in _RUNTIME_WEBSOCKET_PATHS:
            admitted, details = await runtime.try_admit(path=path)
            if not admitted:
                await _deny_websocket(scope, send, details)
                return

            released = False
            browser_socket = path.rstrip("/") == "/api/ws"

            async def release() -> None:
                nonlocal released
                if not released:
                    released = True
                    await runtime.release()

            if browser_socket:
                scope.setdefault("state", {})["runtime_admission_release"] = release

            async def send_and_release(message: Message) -> None:
                if message["type"] == "websocket.accept" and not browser_socket:
                    await release()
                await send(message)

            try:
                await self.app(scope, receive, send_and_release)
            finally:
                await release()
            return
        if scope["type"] != "http" or scope.get("method") not in _MUTATING_METHODS:
            await self.app(scope, receive, send)
            return

        admitted, details = await runtime.try_admit(path=path)
        if not admitted:
            body_complete = await _discard_body(receive)
            headers = {"Retry-After": "2"}
            if not body_complete:
                # Do not reuse a connection whose rejected upload is incomplete.
                headers["Connection"] = "close"
            await JSONResponse(status_code=503, content=details, headers=headers)(scope, receive, send)
            return

        released = False

        async def release() -> None:
            nonlocal released
            if not released:
                released = True
                await runtime.release()

        async def send_and_release(message: Message) -> None:
            if message["type"] == "http.response.start":
                await release()
            await send(message)

        try:
            await self.app(scope, receive, send_and_release)
        finally:
            await release()
