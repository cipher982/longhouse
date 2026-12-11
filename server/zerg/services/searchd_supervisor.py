"""Non-fatal supervision for the disposable searchd process."""

from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import os
import shutil
import sys
import tempfile
import threading
import time
from contextlib import suppress
from pathlib import Path
from typing import Any

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings_unchecked
from zerg.config import sqlite_file_path
from zerg.searchd.store import SCHEMA_GENERATION
from zerg.searchd.store import SCHEMA_VERSION

logger = logging.getLogger(__name__)
SEARCHD_QUERY_RPC_TIMEOUT_SECONDS = 5.0
SEARCHD_PROJECTOR_RPC_TIMEOUT_SECONDS = 240.0
SEARCHD_HEALTHY_PING_INTERVAL_SECONDS = 5.0
SEARCHD_UNHEALTHY_PING_INTERVAL_SECONDS = 0.25
SEARCHD_STATUS_REWRITE_INTERVAL_SECONDS = 30.0
# A crashing searchd (e.g. a schema DDL the host's sqlite3 build rejects)
# prints its traceback to its own stdout/stderr, which the supervisor never
# read. The only thing that reached the status file was `last_exit_code`, so
# a caller three layers away saw a bare "catalogd unavailable for
# search.query.v2" with nothing to grep for. This tail is diagnostic only; a
# few KB is plenty for a Python traceback and keeps the status file small.
_CHILD_OUTPUT_TAIL_BYTES = 4096


def _forward_child_output(chunk: bytes) -> None:
    """Write searchd output to our stdout; a closed or failing stdout never stops the drain."""
    try:
        view = memoryview(chunk)
        while view:
            written = os.write(1, view)
            view = view[written:]
    except OSError:
        pass


def searchd_paths() -> tuple[Path, Path]:
    catalog_path = sqlite_file_path(get_settings_unchecked().live_database_url)
    if catalog_path is None:
        raise RuntimeError("searchd requires a file-backed live SQLite database")
    database_path = catalog_path.parent / "search.db"
    socket_directory = catalog_path.parent / ".searchd"
    longest_socket = socket_directory / f".searchd.sock.tmp.{os.getpid()}"
    if len(os.fsencode(longest_socket)) >= 104:
        digest = hashlib.sha256(os.fsencode(catalog_path.expanduser().resolve())).hexdigest()[:16]
        socket_directory = Path("/tmp") / f"lhsd-{os.getuid()}-{digest}"
    socket_directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(socket_directory, 0o700)
    return database_path, socket_directory / "searchd.sock"


def _resolve_rust_searchd_bin() -> Path | None:
    """Locate the Rust `longhouse-searchd` binary unless explicitly forced to Python."""
    if os.getenv("LONGHOUSE_SEARCHD_IMPL", "").strip().lower() == "python":
        return None
    override = os.getenv("LONGHOUSE_SEARCHD_BIN", "").strip()
    if override:
        candidate = Path(override)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which("longhouse-searchd")
    if found:
        return Path(found)
    installed = Path("/usr/local/bin/longhouse-searchd")
    if installed.is_file() and os.access(installed, os.X_OK):
        return installed
    repo_root = Path(__file__).resolve().parents[3]
    for profile in ("release", "ci", "debug"):
        local = repo_root / "runtime-host" / "target" / profile / "longhouse-searchd"
        if local.is_file() and os.access(local, os.X_OK):
            return local
    return None


def _searchd_inprocess_enabled() -> bool:
    return os.getenv("LONGHOUSE_SEARCHD_MODE", "subprocess").strip().lower() == "inprocess"


class SearchdSupervisor:
    """Keep searchd available without making it part of hot readiness."""

    def __init__(self, *, database_path: Path, socket_path: Path, inprocess: bool = False) -> None:
        self.database_path = database_path
        self.socket_path = socket_path
        self.inprocess = inprocess
        self.status_path = socket_path.with_name("searchd-status.json")
        # Search and worklog are user-facing all-history reads with a five-second
        # hard budget. Keep supervisor health probes on the generic one-second
        # budget so a dead sidecar is still replaced promptly.
        self.client = CatalogClient(
            socket_path,
            default_timeout_seconds=SEARCHD_QUERY_RPC_TIMEOUT_SECONDS,
        )
        self.health_client = CatalogClient(socket_path)
        # Background FTS writes can legitimately exceed the interactive query
        # budget for large render objects.
        self.projector_client = CatalogClient(
            socket_path,
            default_timeout_seconds=SEARCHD_PROJECTOR_RPC_TIMEOUT_SECONDS,
        )
        self._task: asyncio.Task | None = None
        self._process: asyncio.subprocess.Process | None = None
        self._inprocess_thread: threading.Thread | None = None
        self._inprocess_stop_fn: Any = None
        self._stopping = False
        self._restart_count = 0
        self._last_logged_status: tuple[object, ...] | None = None
        self._last_written_status: tuple[tuple[object, ...], float] | None = None
        self._child_output_tail = bytearray()
        self._child_output_task: asyncio.Task | None = None

    async def start(self, *, readiness_timeout_seconds: float = 2.0) -> dict[str, Any] | None:
        """Start supervision and return readiness if it arrives within the soft deadline.

        A timeout is deliberately non-fatal: the supervisor remains alive and
        keeps restarting searchd while the Runtime Host serves hot paths.
        """

        if self._task is None or self._task.done():
            self._stopping = False
            self._task = asyncio.create_task(self._run(), name="searchd-supervisor")
        deadline = asyncio.get_running_loop().time() + readiness_timeout_seconds
        last_error: Exception | None = None
        while asyncio.get_running_loop().time() < deadline:
            remaining = deadline - asyncio.get_running_loop().time()
            try:
                ping = await self.health_client.call(
                    "search.ping.v2",
                    timeout_seconds=max(0.01, min(0.1, remaining)),
                )
                if self._is_compatible(ping):
                    self._write_status("running", ping=ping, ownership=self.ownership)
                    return ping
            except Exception as exc:  # search readiness never blocks startup
                last_error = exc
            await asyncio.sleep(0.05)
        if self.ownership == "owned":
            # The child is alive and still starting, for example waiting for the
            # previous container's searchd to release the database during a
            # deploy. That is not a failure; a crash logs its own transition.
            self._write_status("starting", log_transition=False, ownership="owned", restart_count=self._restart_count)
            return None
        self._write_status(
            "degraded",
            ownership=self.ownership,
            error=f"{type(last_error).__name__}: {last_error}" if last_error else "readiness timeout",
            restart_count=self._restart_count,
        )
        return None

    @property
    def ownership(self) -> str:
        if (self._process is not None and self._process.returncode is None) or (
            self._inprocess_thread is not None and self._inprocess_thread.is_alive()
        ):
            return "owned"
        return "adopted"

    async def stop(self) -> None:
        self._stopping = True
        await self.client.close()
        await self.health_client.close()
        await self.projector_client.close()
        await self._stop_inprocess_daemon()
        await self._terminate_owned_process()
        if self._task is not None:
            if not self._task.done():
                self._task.cancel()
                try:
                    await self._task
                except asyncio.CancelledError:
                    pass
            self._task = None
        self._write_status("stopped", ownership="none")

    async def _stop_inprocess_daemon(self) -> None:
        stop_fn = self._inprocess_stop_fn
        thread = self._inprocess_thread
        if stop_fn is not None:
            try:
                stop_fn()
            except Exception:
                pass
        if thread is not None and thread.is_alive():
            await asyncio.to_thread(thread.join, 10.0)
        if thread is not None and thread.is_alive():
            logger.error("In-process searchd thread did not exit within 10s; retaining thread handle")
            return
        self._inprocess_stop_fn = None
        self._inprocess_thread = None

    async def _run_inprocess_once(self) -> None:
        """Run SearchDaemon on a dedicated thread+loop so sync callers never deadlock."""
        from zerg.searchd.server import SearchDaemon

        self._write_status("starting", ownership="owned", pid=os.getpid(), mode="inprocess")
        stop_flag = threading.Event()
        thread_loop_holder: list[asyncio.AbstractEventLoop] = []
        stop_event_holder: list[asyncio.Event] = []
        error_holder: list[BaseException] = []
        started_event = threading.Event()

        def _request_stop() -> None:
            stop_flag.set()
            if thread_loop_holder and stop_event_holder:
                with suppress(RuntimeError):
                    thread_loop_holder[0].call_soon_threadsafe(stop_event_holder[0].set)

        def _thread_main() -> None:
            async def _serve() -> None:
                daemon = SearchDaemon(database_path=self.database_path, socket_path=self.socket_path)
                stop_ev = asyncio.Event()
                thread_loop_holder.append(asyncio.get_running_loop())
                stop_event_holder.append(stop_ev)
                if stop_flag.is_set():
                    stop_ev.set()
                await daemon.start()
                started_event.set()
                serve_task = asyncio.create_task(daemon.serve_forever(), name="searchd-inprocess-serve")
                stop_task = asyncio.create_task(stop_ev.wait(), name="searchd-inprocess-stop")
                try:
                    done, _ = await asyncio.wait({serve_task, stop_task}, return_when=asyncio.FIRST_COMPLETED)
                    if serve_task in done:
                        await serve_task
                finally:
                    daemon.drop_idle_connections()
                    for task in (serve_task, stop_task):
                        task.cancel()
                    for task in (serve_task, stop_task):
                        with suppress(BaseException):
                            await task
                    await daemon.close()

            try:
                asyncio.run(_serve())
            except BaseException as exc:  # noqa: BLE001
                error_holder.append(exc)
            finally:
                started_event.set()

        thread = threading.Thread(target=_thread_main, name="searchd-inprocess-loop", daemon=True)
        self._inprocess_stop_fn = _request_stop
        self._inprocess_thread = thread
        thread.start()
        try:
            failures = 0
            while thread.is_alive() and not self._stopping:
                if started_event.is_set():
                    try:
                        ping = await self.health_client.call("search.ping.v2")
                        if self._is_compatible(ping):
                            failures = 0
                            self._write_status(
                                "running",
                                ping=ping,
                                ownership="owned",
                                restart_count=self._restart_count,
                                mode="inprocess",
                            )
                        else:
                            failures += 1
                    except CatalogUnavailable:
                        failures += 1
                    if failures >= 3:
                        self._write_status("degraded", ownership="owned", mode="inprocess", error="searchd is not responding")
                await asyncio.sleep(SEARCHD_HEALTHY_PING_INTERVAL_SECONDS if started_event.is_set() else 0.05)
            await asyncio.to_thread(thread.join, 10.0)
            if error_holder and not self._stopping:
                raise error_holder[0]
        finally:
            await self._stop_inprocess_daemon()

    async def _run(self) -> None:
        backoff = 0.1
        while not self._stopping:
            try:
                ping = await self.health_client.call("search.ping.v2")
            except CatalogUnavailable:
                ping = None
            if ping is not None and self._is_compatible(ping):
                self._write_status("running", ping=ping, ownership=self.ownership)
                await asyncio.sleep(SEARCHD_HEALTHY_PING_INTERVAL_SECONDS)
                continue
            if ping is not None:
                self._write_status("waiting_for_compatible_owner", ping=ping, ownership="adopted")
                await self.health_client.close()
                await asyncio.sleep(0.1)
                continue

            try:
                if self.inprocess:
                    await self._run_inprocess_once()
                    if self._stopping:
                        return
                    self._restart_count += 1
                    self._write_status("degraded", ownership="none", restart_count=self._restart_count)
                else:
                    process = await self._spawn_process()
                    self._process = process
                    self._child_output_tail = bytearray()
                    self._child_output_task = asyncio.create_task(self._drain_child_output(process), name="searchd-child-output")
                    self._write_status("starting", ownership="owned", pid=process.pid)
                    returncode = await self._monitor_owned_process(process)
                    if self._stopping:
                        return
                    self._restart_count += 1
                    self._write_status(
                        "degraded",
                        ownership="none",
                        last_exit_code=returncode,
                        restart_count=self._restart_count,
                        **self._child_error_fields(returncode),
                    )
            except asyncio.CancelledError:
                await self._stop_inprocess_daemon()
                await self._terminate_owned_process()
                raise
            except Exception as exc:
                self._restart_count += 1
                self._write_status(
                    "degraded",
                    ownership="none",
                    error=f"{type(exc).__name__}: {exc}",
                    restart_count=self._restart_count,
                )
            finally:
                await self._stop_draining_child_output()
                if self._process is not None and self._process.returncode is not None:
                    self._process = None
                await self.client.close()
                await self.health_client.close()
                await self.projector_client.close()
            await asyncio.sleep(backoff)
            backoff = min(5.0, backoff * 2)

    async def _spawn_process(self) -> asyncio.subprocess.Process:
        rust_bin = _resolve_rust_searchd_bin()
        if rust_bin is not None:
            return await asyncio.create_subprocess_exec(
                str(rust_bin),
                "--database",
                str(self.database_path),
                "--socket",
                str(self.socket_path),
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.STDOUT,
            )
        return await asyncio.create_subprocess_exec(
            sys.executable,
            "-m",
            "zerg.searchd",
            "--database",
            str(self.database_path),
            "--socket",
            str(self.socket_path),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )

    async def _drain_child_output(self, process: asyncio.subprocess.Process) -> None:
        """Pass the child's combined stdout/stderr to ours and keep a bounded tail.

        A pipe nobody reads fills its OS buffer and can wedge the child, so
        this has to run for the process's whole life, not just after it
        exits. Only the last `_CHILD_OUTPUT_TAIL_BYTES` are kept for the status
        file. Everything is also written to this process's stdout, as catalogd's
        output already is: searchd's own logs (FTS merges, maintenance) were
        otherwise invisible, and on 2026-12-10 it wrote 2.8 GB in ten minutes
        after a restart with no log line saying why.
        """

        stream = process.stdout
        if stream is None:
            return
        try:
            while True:
                chunk = await stream.read(4096)
                if not chunk:
                    return
                _forward_child_output(chunk)
                self._child_output_tail += chunk
                overflow = len(self._child_output_tail) - _CHILD_OUTPUT_TAIL_BYTES
                if overflow > 0:
                    del self._child_output_tail[:overflow]
        except (asyncio.CancelledError, ValueError):
            raise
        except Exception:
            logger.debug("searchd child output drain stopped unexpectedly", exc_info=True)

    async def _stop_draining_child_output(self) -> None:
        task, self._child_output_task = self._child_output_task, None
        if task is None:
            return
        if not task.done():
            task.cancel()
        with suppress(asyncio.CancelledError):
            await task

    def _child_error_fields(self, returncode: int) -> dict[str, Any]:
        if returncode == 0 or not self._child_output_tail:
            return {}
        tail = bytes(self._child_output_tail).decode("utf-8", errors="replace").strip()
        return {"child_output_tail": tail} if tail else {}

    async def _monitor_owned_process(self, process: asyncio.subprocess.Process) -> int:
        while process.returncode is None and not self._stopping:
            healthy = False
            try:
                ping = await self.health_client.call("search.ping.v2")
                if self._is_compatible(ping):
                    healthy = True
                    self._write_status(
                        "running",
                        ping=ping,
                        ownership="owned",
                        restart_count=self._restart_count,
                    )
            except CatalogUnavailable as exc:
                self._write_status(
                    "degraded",
                    log_transition=False,
                    ownership="owned",
                    pid=process.pid,
                    error=f"{type(exc).__name__}: {exc}",
                    restart_count=self._restart_count,
                )
            wait_timeout = SEARCHD_HEALTHY_PING_INTERVAL_SECONDS if healthy else SEARCHD_UNHEALTHY_PING_INTERVAL_SECONDS
            try:
                return await asyncio.wait_for(process.wait(), timeout=wait_timeout)
            except TimeoutError:
                continue
        return await process.wait()

    async def _terminate_owned_process(self) -> None:
        process = self._process
        if process is None or process.returncode is not None:
            return
        process.terminate()
        try:
            await asyncio.wait_for(process.wait(), timeout=5.0)
        except TimeoutError:
            process.kill()
            await process.wait()
        self._process = None

    @staticmethod
    def _is_compatible(ping: dict[str, Any]) -> bool:
        return (
            ping.get("ready") is True
            and ping.get("schema_version") == SCHEMA_VERSION
            and ping.get("schema_generation") == SCHEMA_GENERATION
        )

    def _write_status(self, status: str, *, log_transition: bool = True, **details: Any) -> None:
        if log_transition:
            self._log_status_transition(status, details)
        ping = details.get("ping") if isinstance(details.get("ping"), dict) else None
        status_key = (
            status,
            details.get("ownership"),
            details.get("pid") or (ping.get("pid") if ping else None),
            details.get("restart_count"),
            details.get("last_exit_code"),
            details.get("error"),
            ping.get("ready") if ping else None,
            ping.get("schema_version") if ping else None,
            ping.get("schema_generation") if ping else None,
        )
        now = time.monotonic()
        if (
            self._last_written_status is not None
            and self._last_written_status[0] == status_key
            and (now - self._last_written_status[1]) < SEARCHD_STATUS_REWRITE_INTERVAL_SECONDS
            and self.status_path.exists()
        ):
            return
        self.status_path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "schema_version": SCHEMA_VERSION,
            "schema_generation": SCHEMA_GENERATION,
            "status": status,
            "observed_at_unix": time.time(),
            "supervisor_pid": os.getpid(),
            **details,
        }
        fd, temporary = tempfile.mkstemp(prefix=f".{self.status_path.name}.", dir=self.status_path.parent)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                json.dump(payload, handle, sort_keys=True, separators=(",", ":"))
                handle.write("\n")
                handle.flush()
            os.replace(temporary, self.status_path)
            self._last_written_status = (status_key, now)
        finally:
            try:
                os.unlink(temporary)
            except FileNotFoundError:
                pass

    def _log_status_transition(self, status: str, details: dict[str, Any]) -> None:
        restart_count = details.get("restart_count", self._restart_count)
        signature = (
            status,
            details.get("ownership"),
            restart_count,
            details.get("last_exit_code"),
            details.get("error"),
        )
        if signature == self._last_logged_status:
            return
        self._last_logged_status = signature
        level = logging.WARNING if status in {"degraded", "waiting_for_compatible_owner"} else logging.INFO
        context = {
            "tag": "SEARCHD",
            "event": "supervisor_state_changed",
            "status": status,
            "ownership": details.get("ownership", "unknown"),
            "restart_count": restart_count,
        }
        for key in ("pid", "last_exit_code", "error"):
            if key in details:
                context[key] = details[key]
        # The status file is overwritten by the next transition, so the log line
        # is the only durable record of why a child exited. It goes in the
        # message because the log formatter truncates extra fields.
        tail_lines = [line for line in str(details.get("child_output_tail", "")).splitlines() if line.strip()]
        child_error = f": child said {tail_lines[-1].strip()[:300]}" if tail_lines else ""
        logger.log(level, "searchd supervisor state changed%s", child_error, extra=context)


_supervisor: SearchdSupervisor | None = None


async def start_searchd_supervisor() -> dict[str, Any] | None:
    global _supervisor
    if _supervisor is None:
        database_path, socket_path = searchd_paths()
        _supervisor = SearchdSupervisor(
            database_path=database_path,
            socket_path=socket_path,
            inprocess=_searchd_inprocess_enabled(),
        )
    return await _supervisor.start()


async def stop_searchd_supervisor() -> None:
    global _supervisor
    if _supervisor is not None:
        await _supervisor.stop()
    _supervisor = None


def get_searchd_client() -> CatalogClient | None:
    return _supervisor.client if _supervisor is not None else None


def get_searchd_projector_client() -> CatalogClient | None:
    return _supervisor.projector_client if _supervisor is not None else None
