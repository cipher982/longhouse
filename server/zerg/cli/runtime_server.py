"""The Runtime Host HTTP server (`longhouse-runtime` fronting `uvicorn`).

When the compiled Rust `longhouse-runtime` binary is available (always in the
container image and whenever built locally) and `--reload` is not set,
`longhouse-runtime` binds the public `host:port` and serves verified read,
search, recall, worklog, storage-v2, and presence routes directly against
`catalogd` and `searchd`, while transparently proxying all remaining HTTP, SSE,
and WebSocket traffic to `uvicorn` on a loopback port.

Uvicorn's graceful shutdown runs the app's lifespan shutdown only after every
open connection has drained or timed out, which is too late to close write
admission. ``handle_exit`` runs in the signal handler the moment SIGTERM (a
`docker stop`) or SIGINT arrives, so that is where we signal `longhouse-runtime`
to drain, close write admission, and tell clients the host is updating.
"""

from __future__ import annotations

import asyncio
import logging
import os
import shutil
import signal
import socket
import time
from collections.abc import Awaitable
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from types import FrameType

import uvicorn

from zerg.services.runtime_shutdown import begin_runtime_shutdown

logger = logging.getLogger(__name__)

_FRONTEND_READY_TIMEOUT_SECONDS = 10.0
_FRONTEND_STOP_TIMEOUT_SECONDS = 5.0
_FRONTEND_MAX_CRASHES_IN_WINDOW = 3
_FRONTEND_CRASH_WINDOW_SECONDS = 30.0


def find_rust_runtime_binary() -> Path | None:
    """Locate the compiled Rust `longhouse-runtime` front-end binary."""
    override = os.getenv("LONGHOUSE_RUNTIME_BIN", "").strip()
    if override:
        candidate = Path(override)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    installed = Path("/usr/local/bin/longhouse-runtime")
    if installed.is_file() and os.access(installed, os.X_OK):
        return installed
    repo_root = Path(__file__).resolve().parents[3]
    for candidate in (
        Path("/work/.build/runtime-host-target/ci-test/longhouse-runtime"),
        repo_root / "runtime-host" / "target" / "release" / "longhouse-runtime",
        repo_root / "runtime-host" / "target" / "ci" / "longhouse-runtime",
        repo_root / "runtime-host" / "target" / "ci-test" / "longhouse-runtime",
        repo_root / "runtime-host" / "target" / "debug" / "longhouse-runtime",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which("longhouse-runtime")
    if found:
        return Path(found)
    return None


def _reserve_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _format_socket_addr(host: str, port: int) -> tuple[str, str]:
    """Return `(bind_arg, probe_host)` suitable for `longhouse-runtime --bind`."""
    normalized = host.strip()
    if normalized in ("", "0.0.0.0"):
        return f"0.0.0.0:{port}", "127.0.0.1"
    if normalized == "localhost":
        return f"127.0.0.1:{port}", "127.0.0.1"
    if normalized == "::":
        return f"[::]:{port}", "::1"
    if ":" in normalized and not normalized.startswith("["):
        return f"[{normalized}]:{port}", normalized
    probe = normalized.strip("[]")
    return f"{normalized}:{port}", probe


def _probe_tcp_ready(host: str, port: int) -> bool:
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        sock.settimeout(0.25)
        return sock.connect_ex((host, port)) == 0
    except OSError:
        return False
    finally:
        sock.close()


class RuntimeServer(uvicorn.Server):
    _loop: asyncio.AbstractEventLoop | None = None

    def __init__(
        self,
        config: uvicorn.Config,
        *,
        frontend_bin: Path | None = None,
        frontend_bind: tuple[str, int] | None = None,
        before_public_bind: Callable[[], Awaitable[None]] | None = None,
    ) -> None:
        super().__init__(config)
        self._frontend_bin = frontend_bin
        self._frontend_bind = frontend_bind
        self._before_public_bind = before_public_bind
        self._frontend_proc: asyncio.subprocess.Process | None = None
        self._frontend_watch_task: asyncio.Task[None] | None = None
        self._shutting_down = False

    async def serve(self, sockets: list[socket.socket] | None = None) -> None:
        self._loop = asyncio.get_running_loop()
        await super().serve(sockets=sockets)

    async def startup(self, sockets: list[socket.socket] | None = None) -> None:
        await super().startup(sockets=sockets)
        if self._frontend_bin is not None and self._frontend_bind is not None and not self.should_exit:
            # The public port is what the deploy probe and every client take as
            # "serving", so it opens only once the first reads are fast
            # (services/serving_warmup.py). uvicorn's loopback port is not public.
            if self._before_public_bind is not None:
                await self._before_public_bind()
            if self.should_exit:
                return
            await self._start_frontend()
            self._frontend_watch_task = asyncio.create_task(
                self._watch_frontend(),
                name="longhouse-runtime-frontend-supervisor",
            )

    def _build_frontend_command_and_env(self) -> tuple[list[str], dict[str, str], str, int]:
        assert self._frontend_bin is not None
        assert self._frontend_bind is not None

        from zerg.config import get_settings_unchecked
        from zerg.services.catalogd_supervisor import catalog_reader_enabled
        from zerg.services.catalogd_supervisor import catalog_reader_socket_path
        from zerg.services.catalogd_supervisor import catalogd_paths
        from zerg.services.searchd_supervisor import searchd_paths

        public_host, public_port = self._frontend_bind
        bind_addr, probe_host = _format_socket_addr(public_host, public_port)
        _catalog_db, catalog_socket = catalogd_paths()
        _search_db, search_socket = searchd_paths()
        upstream_url = f"http://127.0.0.1:{self.config.port}"

        cmd = [
            str(self._frontend_bin),
            "--bind",
            bind_addr,
            "--catalog-socket",
            str(catalog_socket),
            "--search-socket",
            str(search_socket),
            "--upstream",
            upstream_url,
        ]
        if catalog_reader_enabled():
            cmd.extend(["--reader-socket", str(catalog_reader_socket_path())])

        settings = get_settings_unchecked()
        env = dict(os.environ)
        for key in (
            "LONGHOUSE_SERVER_BIND",
            "LONGHOUSE_UPSTREAM_URL",
            "LONGHOUSE_CATALOG_DATABASE",
            "LONGHOUSE_SEARCH_DATABASE",
            "LONGHOUSE_CATALOGD_SOCKET",
            "LONGHOUSE_CATALOG_READER_SOCKET",
            "LONGHOUSE_SEARCHD_SOCKET",
        ):
            env.pop(key, None)

        env["JWT_SECRET"] = settings.jwt_secret
        env["AUTH_DISABLED"] = "true" if settings.auth_disabled else "false"
        allow_public = os.environ.get("LONGHOUSE_ALLOW_PUBLIC_NO_AUTH", "").strip().lower() in {
            "1",
            "true",
            "yes",
            "on",
        }
        env["LONGHOUSE_ALLOW_PUBLIC_NO_AUTH"] = "true" if allow_public else "false"
        return cmd, env, probe_host, public_port

    async def _start_frontend(self) -> None:
        cmd, env, probe_host, public_port = self._build_frontend_command_and_env()
        logger.info(
            "Starting Rust front-end %s on %s fronting http://127.0.0.1:%s",
            self._frontend_bin,
            cmd[2],
            self.config.port,
        )
        proc = await asyncio.create_subprocess_exec(*cmd, env=env)
        self._frontend_proc = proc

        deadline = time.monotonic() + _FRONTEND_READY_TIMEOUT_SECONDS
        while time.monotonic() < deadline:
            if self._shutting_down or self.should_exit:
                return
            if proc.returncode is not None:
                raise RuntimeError(f"longhouse-runtime exited during startup with code {proc.returncode}")
            if await asyncio.to_thread(_probe_tcp_ready, probe_host, public_port):
                logger.info("Rust front-end longhouse-runtime ready (pid=%s)", proc.pid)
                return
            await asyncio.sleep(0.01)

        await self._stop_frontend()
        raise RuntimeError(f"longhouse-runtime did not start listening on {cmd[2]} within {_FRONTEND_READY_TIMEOUT_SECONDS}s")

    async def _watch_frontend(self) -> None:
        crash_times: list[float] = []
        while not self._shutting_down:
            proc = self._frontend_proc
            if proc is None:
                return
            rc = await proc.wait()
            if self._shutting_down:
                return
            now = time.monotonic()
            crash_times = [t for t in crash_times if now - t < _FRONTEND_CRASH_WINDOW_SECONDS]
            crash_times.append(now)
            logger.error("longhouse-runtime exited unexpectedly (code=%s)", rc)
            if len(crash_times) >= _FRONTEND_MAX_CRASHES_IN_WINDOW:
                logger.error("longhouse-runtime crash-looped %s times; stopping server", len(crash_times))
                self.should_exit = True
                return
            await asyncio.sleep(0.5)
            if self._shutting_down:
                return
            try:
                await self._start_frontend()
            except Exception:
                logger.exception("Failed to restart longhouse-runtime; stopping server")
                self.should_exit = True
                return

    async def _stop_frontend(self) -> None:
        task = self._frontend_watch_task
        self._frontend_watch_task = None
        if task is not None and not task.done():
            task.cancel()
            with suppress(asyncio.CancelledError):
                await task

        proc = self._frontend_proc
        self._frontend_proc = None
        if proc is None or proc.returncode is not None:
            return
        with suppress(ProcessLookupError):
            proc.terminate()
        try:
            await asyncio.wait_for(proc.wait(), timeout=_FRONTEND_STOP_TIMEOUT_SECONDS)
        except TimeoutError:
            logger.warning("longhouse-runtime did not exit after SIGTERM; killing pid=%s", proc.pid)
            with suppress(ProcessLookupError):
                proc.kill()
            with suppress(Exception):
                await asyncio.wait_for(proc.wait(), timeout=2.0)

    def handle_exit(self, sig: int, frame: FrameType | None) -> None:
        if sig in (signal.SIGTERM, signal.SIGINT):
            self._shutting_down = True
            proc = self._frontend_proc
            if proc is not None and proc.returncode is None:
                with suppress(ProcessLookupError):
                    proc.terminate()
            begin_runtime_shutdown(self._loop)
        super().handle_exit(sig, frame)

    async def shutdown(self, sockets: list[socket.socket] | None = None) -> None:
        self._shutting_down = True
        await self._stop_frontend()
        await super().shutdown(sockets=sockets)


def _live_catalog_is_file_backed() -> bool:
    try:
        from zerg.config import get_settings_unchecked
        from zerg.config import sqlite_file_path

        return sqlite_file_path(get_settings_unchecked().live_database_url) is not None
    except Exception:
        return False


def run_runtime_server(app: str, *, reload: bool, **options) -> None:
    """Serve ``app`` fronted by `longhouse-runtime` when available.

    `--reload` (dev only) keeps uvicorn's reloader, whose child runs plain uvicorn.
    """
    if reload:
        uvicorn.run(app, reload=True, workers=1, **options)
        return

    rust_bin = find_rust_runtime_binary()
    if rust_bin is not None and _live_catalog_is_file_backed():
        from zerg.services.serving_warmup import warm_before_public_bind

        public_host = str(options.get("host", "127.0.0.1"))
        public_port = int(options.get("port", 8080))
        internal_port = _reserve_loopback_port()
        upstream_options = dict(options)
        upstream_options["host"] = "127.0.0.1"
        upstream_options["port"] = internal_port
        RuntimeServer(
            uvicorn.Config(app, **upstream_options),
            frontend_bin=rust_bin,
            frontend_bind=(public_host, public_port),
            before_public_bind=warm_before_public_bind,
        ).run()
        return

    RuntimeServer(uvicorn.Config(app, **options)).run()
