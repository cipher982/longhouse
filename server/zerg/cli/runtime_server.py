"""The uvicorn server the Runtime Host runs under.

Uvicorn's graceful shutdown runs the app's lifespan shutdown only after every
open connection has drained or timed out, which is too late to close write
admission. ``handle_exit`` runs in the signal handler the moment SIGTERM (a
`docker stop`) or SIGINT arrives, so that is where admission closes and clients
are told the host is updating.
"""

from __future__ import annotations

import asyncio
import signal
import socket
from types import FrameType

import uvicorn

from zerg.services.runtime_shutdown import begin_runtime_shutdown


class RuntimeServer(uvicorn.Server):
    _loop: asyncio.AbstractEventLoop | None = None

    async def serve(self, sockets: list[socket.socket] | None = None) -> None:
        self._loop = asyncio.get_running_loop()
        await super().serve(sockets=sockets)

    def handle_exit(self, sig: int, frame: FrameType | None) -> None:
        if sig in (signal.SIGTERM, signal.SIGINT):
            begin_runtime_shutdown(self._loop)
        super().handle_exit(sig, frame)


def run_runtime_server(app: str, *, reload: bool, **options) -> None:
    """Serve ``app``. `--reload` (dev only) keeps uvicorn's reloader, whose child runs plain uvicorn."""
    if reload:
        uvicorn.run(app, reload=True, workers=1, **options)
    else:
        RuntimeServer(uvicorn.Config(app, **options)).run()
