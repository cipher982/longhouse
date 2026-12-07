"""Global request-body size cap.

Most routes read their whole body into memory, and several (heartbeat,
session input JSON) never bounded it. This pure ASGI middleware answers 413
before a handler sees more than the route's limit: immediately when
``Content-Length`` already exceeds it, and mid-stream for a chunked body.

The default is small. The routes that really take big bodies are listed in
``_LIMITS`` with the arithmetic for each; they sit just above the largest body
the route itself accepts, so the route's own typed 413 still fires first for
a body that is merely over its own cap.
"""

from __future__ import annotations

import json

from starlette.types import ASGIApp
from starlette.types import Message
from starlette.types import Receive
from starlette.types import Scope
from starlette.types import Send

_MIB = 1024 * 1024

# Everything else: JSON bodies. The largest legitimate one is a session input,
# 400 KiB of UTF-8; JSON escapes a control character to 6 bytes, so the worst
# case is 2.4 MiB. 4 MiB covers that, so the route's own typed error wins.
DEFAULT_LIMIT_BYTES = 4 * _MIB

# (path prefix, limit). First match wins; most specific first.
# - storage v2 envelope: MAX_WIRE_BODY_BYTES 48 MiB, plus slack for framing.
# - media blobs: MAX_MEDIA_BYTES 32 MiB (storage v2 and legacy store).
# - runtime event batch: 16 MiB wire and decoded cap.
# - heartbeat: 8 MiB decoded cap; an identity-encoded body is the same size.
# - multipart uploads: 4 files x 2 MiB (session attachments, bug reports) plus
#   form overhead = 8 MiB + slack; avatars are 2 MB.
_LIMITS: tuple[tuple[str, int], ...] = (
    ("/api/agents/storage/v2/envelopes", 50 * _MIB),
    ("/api/agents/storage/v2/media/", 34 * _MIB),
    ("/api/agents/media/", 34 * _MIB),
    ("/api/agents/runtime/", 18 * _MIB),
    ("/api/agents/heartbeat", 10 * _MIB),
    ("/api/users/me/avatar", 4 * _MIB),
    ("/api/reports", 10 * _MIB),
    ("/api/agents/reports", 10 * _MIB),
)
_MULTIPART_LIMIT_BYTES = 10 * _MIB
# Compressed native-state snapshot upload (Antigravity SQLite DBs up to ~433 MB
# raw -> <= 96 MiB zstd + 4 MiB framing slack so route's typed 413 fires first).
_NATIVE_STATE_LIMIT_BYTES = 100 * _MIB


def limit_for(path: str) -> int:
    path = path.rstrip("/") or "/"
    for prefix, limit in _LIMITS:
        if path.startswith(prefix):
            return limit
    # Session attachments post multipart to /sessions/{id}/inputs-multipart on
    # both the browser and the machine surface.
    if path.endswith("/inputs-multipart"):
        return _MULTIPART_LIMIT_BYTES
    if path.endswith("/native-state"):
        return _NATIVE_STATE_LIMIT_BYTES
    return DEFAULT_LIMIT_BYTES


_BODY = json.dumps(
    {"detail": {"code": "request_too_large", "message": "Request body is too large."}},
    separators=(",", ":"),
).encode()


class BodySizeLimitMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return

        limit = limit_for(scope.get("path", ""))
        declared: int | None = None
        for name, value in scope.get("headers") or ():
            if name == b"content-length":
                try:
                    declared = int(value)
                except ValueError:
                    declared = None
                break
        if declared is not None and declared > limit:
            await self._reject(send)
            return

        received = 0
        exceeded = False
        response_started = False

        async def counting_receive() -> Message:
            nonlocal received, exceeded
            if exceeded:
                return {"type": "http.disconnect"}
            message = await receive()
            if message["type"] == "http.request":
                received += len(message.get("body", b""))
                if received > limit:
                    # Stop feeding the handler. Whatever it answers is
                    # replaced with the 413 below.
                    exceeded = True
                    return {"type": "http.disconnect"}
            return message

        async def guarded_send(message: Message) -> None:
            nonlocal response_started
            if exceeded and not response_started:
                response_started = True
                await self._reject(send)
                return
            if exceeded:
                return  # drop the handler's own response after we sent ours
            if message["type"] == "http.response.start":
                response_started = True
            await send(message)

        try:
            await self.app(scope, counting_receive, guarded_send)
        except Exception:
            if exceeded and not response_started:
                response_started = True
                await self._reject(send)
                return
            raise
        if exceeded and not response_started:
            await self._reject(send)

    @staticmethod
    async def _reject(send: Send) -> None:
        await send(
            {
                "type": "http.response.start",
                "status": 413,
                "headers": [
                    (b"content-type", b"application/json"),
                    (b"content-length", str(len(_BODY)).encode()),
                    (b"connection", b"close"),
                ],
            }
        )
        await send({"type": "http.response.body", "body": _BODY})


__all__ = ["BodySizeLimitMiddleware", "DEFAULT_LIMIT_BYTES", "limit_for"]
