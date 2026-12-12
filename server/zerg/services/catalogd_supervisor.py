"""Rollout-safe supervision for the catalogd process."""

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
from pathlib import Path
from typing import Any

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import catalog_reader_ping_is_compatible
from zerg.catalogd.schema import catalogd_ping_is_compatible
from zerg.config import get_settings_unchecked
from zerg.config import sqlite_file_path
from zerg.runtime_boot import RUNTIME_BOOT_ID

logger = logging.getLogger(__name__)

# Large hosted catalogs can spend tens of seconds warming SQLite/schema pages
# after a container replacement. The 4.8 GB hosted catalog measured 47.5
# seconds and crossed the former 45-second bound, forcing a needless warm
# crash-loop retry. Health checks have a 60-second start period plus three
# 30-second retries, so let the indispensable catalog owner finish one bounded
# cold start.
CATALOGD_COLD_START_READINESS_TIMEOUT_SECONDS = 90.0
# Projector catalog mutations share the single ordered writer with ingest. On
# the hosted 4.8 GB catalog, the embedding claim SQL itself measured 52 ms but
# waited longer than the generic one-second interactive deadline during active
# ingest. A background projector can safely wait for writer admission; timing
# out only abandons the response and immediately queues another claim attempt.
CATALOGD_PROJECTOR_RPC_TIMEOUT_SECONDS = 15.0
# The catalog reader (catalogd/reader.py) opens an already-migrated catalog and
# binds a socket; it measured well under a second on a temp catalog. Its
# readiness is soft: start() waits this long, then returns with the reader
# still supervised, because only background work depends on it. A warm
# candidate does not wait at all (see _start_reader).
CATALOG_READER_READINESS_TIMEOUT_SECONDS = 10.0
# An owned reader that answered and then stops answering usably for this long
# is killed and restarted: a fenced reader should exit on its own, and one that
# hangs instead would otherwise stall background reads until the host restarts.
CATALOG_READER_UNUSABLE_KILL_SECONDS = 10.0
# Healthy child processes already wake `process.wait()` immediately on exit;
# periodic pings only catch wedged processes or schema drift.
SUPERVISOR_HEALTHY_PING_INTERVAL_SECONDS = 5.0
SUPERVISOR_UNHEALTHY_PING_INTERVAL_SECONDS = 0.25
SUPERVISOR_STATUS_REWRITE_INTERVAL_SECONDS = 30.0
# An owned reader that never becomes ready within this long is killed too.
CATALOG_READER_START_KILL_SECONDS = 60.0
# How long a reader being killed gets to exit on SIGTERM before SIGKILL. A
# stopped (SIGSTOP) or wedged reader cannot act on SIGTERM and uses all of it.
CATALOG_READER_TERMINATE_GRACE_SECONDS = 5.0
# Shorter than "catalogd.sock", so it fits wherever catalogd_paths() put that.
CATALOG_READER_SOCKET_NAME = "reader.sock"


def catalogd_paths() -> tuple[Path, Path]:
    database_path = sqlite_file_path(get_settings_unchecked().live_database_url)
    if database_path is None:
        raise RuntimeError("catalogd requires a file-backed live SQLite database")
    socket_directory = database_path.parent / ".catalogd"
    longest_socket = socket_directory / f".catalogd.sock.tmp.{os.getpid()}"
    if len(os.fsencode(longest_socket)) >= 104:
        digest = hashlib.sha256(os.fsencode(database_path.expanduser().resolve())).hexdigest()[:16]
        # `/tmp` remains short after macOS resolves it to `/private/tmp`; the
        # platform temp dir under `/private/var/folders/...` often does not.
        socket_directory = Path("/tmp") / f"lhcd-{os.getuid()}-{digest}"
    socket_directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(socket_directory, 0o700)
    return database_path, socket_directory / "catalogd.sock"


def catalog_reader_enabled() -> bool:
    """Return whether the separate read-only catalog reader process is enabled."""
    if _supervisor is not None:
        return _supervisor.reader_enabled
    return _catalog_reader_enabled(inprocess=_catalogd_inprocess_enabled())


def catalog_reader_socket_path() -> Path:
    """The read-only catalog reader's socket, beside catalogd's."""

    return catalogd_paths()[1].with_name(CATALOG_READER_SOCKET_NAME)


def _catalogd_inprocess_enabled() -> bool:
    return os.getenv("LONGHOUSE_CATALOGD_MODE", "subprocess").strip().lower() == "inprocess"


def _resolve_rust_catalogd_bin() -> str | None:
    """Resolve the compiled Rust `longhouse-catalogd` binary when available.

    Set ``LONGHOUSE_CATALOG_READER_IMPL=python`` for instant rollback to the
    Python reader subprocess.
    """
    impl = os.getenv("LONGHOUSE_CATALOG_READER_IMPL", "auto").strip().lower()
    if impl == "python":
        return None
    return _find_rust_catalogd_binary()


def _resolve_rust_catalogd_writer_bin() -> str | None:
    """Resolve the compiled Rust `longhouse-catalogd` binary for the writer lane.

    Set ``LONGHOUSE_CATALOGD_IMPL=python`` for instant rollback to the Python
    catalogd writer subprocess.
    """
    impl = os.getenv("LONGHOUSE_CATALOGD_IMPL", "auto").strip().lower()
    if impl == "python":
        return None
    return _find_rust_catalogd_binary()


def _find_rust_catalogd_binary() -> str | None:
    override = os.getenv("LONGHOUSE_CATALOGD_BIN", "").strip()
    if override and os.access(override, os.X_OK):
        return override
    for candidate in (
        Path("/usr/local/bin/longhouse-catalogd"),
        Path(__file__).resolve().parents[3] / "runtime-host" / "target" / "release" / "longhouse-catalogd",
        Path(__file__).resolve().parents[3] / "runtime-host" / "target" / "ci" / "longhouse-catalogd",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which("longhouse-catalogd")
    if found:
        return found
    return None


def _ensure_catalog_schema_ready(database_path: Path) -> None:
    """Ensure ``database_path`` exists and is at the current catalog schema.

    Fast path: a single SQLite read of ``catalog_meta`` (<1 ms on warm boots).
    Cold/upgrade path: runs ``initialize_catalog_schema`` and one-time startup
    data migrations before handing ownership to the Rust writer binary.
    """
    import sqlite3

    database_path.parent.mkdir(parents=True, exist_ok=True)
    if database_path.is_file() and database_path.stat().st_size > 0:
        conn: sqlite3.Connection | None = None
        try:
            conn = sqlite3.connect(str(database_path), timeout=5.0)
            row = conn.execute("SELECT schema_version FROM catalog_meta WHERE singleton = 1").fetchone()
            if row is not None and int(row[0]) == CATALOG_SCHEMA_VERSION:
                return
        except sqlite3.OperationalError:
            pass
        finally:
            if conn is not None:
                conn.close()

    from zerg.catalogd.schema import create_catalog_engine
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store_mixins._storage_render import adopt_orphan_subagents_once
    from zerg.catalogd.store_mixins._storage_render import release_human_roots_from_worker_flag_once

    engine = create_catalog_engine(database_path)
    try:
        initialize_catalog_schema(engine)
        adopt_orphan_subagents_once(engine)
        release_human_roots_from_worker_flag_once(engine)
    finally:
        engine.dispose()


def _catalog_reader_enabled(*, inprocess: bool) -> bool:
    raw = os.getenv("LONGHOUSE_CATALOG_READER_ENABLED", "").strip().lower()
    if raw in {"0", "false", "no", "off"}:
        return False
    if raw in {"1", "true", "yes", "on"}:
        return True
    # Running catalogd in-process targets compact/low-memory tenants where
    # spawning a second 100+ MiB reader interpreter defeats the goal.
    return not inprocess


class CatalogdSupervisor:
    def __init__(
        self,
        *,
        database_path: Path,
        socket_path: Path,
        inprocess: bool = False,
        reader_enabled: bool = True,
    ) -> None:
        self.database_path = database_path
        self.socket_path = socket_path
        self.inprocess = inprocess
        self.reader_enabled = reader_enabled
        self.status_path = socket_path.with_name("catalogd-status.json")
        # Background reads (routing.READER_METHODS) go to the read-only
        # sibling process when enabled; otherwise they route straight to
        # catalogd's own projector read lane with zero extra Python process.
        self.reader_socket_path = socket_path.with_name(CATALOG_READER_SOCKET_NAME) if reader_enabled else None
        self.reader_status_path = socket_path.with_name("catalogd-reader-status.json")
        self.client = CatalogClient(socket_path, reader_socket_path=self.reader_socket_path, reuse_connections=True)
        self.projector_client = CatalogClient(
            socket_path,
            default_timeout_seconds=CATALOGD_PROJECTOR_RPC_TIMEOUT_SECONDS,
            reader_socket_path=self.reader_socket_path,
            reuse_connections=True,
        )
        self.reader_health_client = CatalogClient(self.reader_socket_path) if self.reader_socket_path is not None else None
        self._task: asyncio.Task | None = None
        self._process: asyncio.subprocess.Process | None = None
        self._inprocess_thread: threading.Thread | None = None
        self._inprocess_stop_fn: Any = None
        self._reader_task: asyncio.Task | None = None
        self._reader_process: asyncio.subprocess.Process | None = None
        self._reader_restart_count = 0
        # (pid, loop time) of the last compatible reader ping anyone saw.
        self._reader_seen_usable: tuple[int, float] | None = None
        self._last_logged_reader_status: tuple[object, ...] | None = None
        self._stopping = False
        self._restart_count = 0
        self._last_logged_status: tuple[object, ...] | None = None
        self._last_written_status_files: dict[Path, tuple[tuple[object, ...], float]] = {}

    async def start(self, *, readiness_timeout_seconds: float = 15.0) -> dict[str, Any]:
        if self._task is None or self._task.done():
            self._stopping = False
            self._task = asyncio.create_task(self._run(), name="catalogd-supervisor")
        deadline = asyncio.get_running_loop().time() + readiness_timeout_seconds
        last_error: Exception | None = None
        while asyncio.get_running_loop().time() < deadline:
            try:
                ping = await self.client.call("ping.v2")
                if self._is_compatible(ping):
                    self._write_status("running", ping=ping, ownership=self.ownership)
                    await self._start_reader()
                    return ping
            except Exception as exc:
                last_error = exc
            await asyncio.sleep(0.05)
        await self.stop()
        raise RuntimeError(f"catalogd did not become ready: {last_error}")

    @property
    def ownership(self) -> str:
        if (self._process is not None and self._process.returncode is None) or (
            self._inprocess_thread is not None and self._inprocess_thread.is_alive()
        ):
            return "owned"
        return "adopted"

    @property
    def reader_ownership(self) -> str:
        return "owned" if self._reader_process is not None and self._reader_process.returncode is None else "adopted"

    async def _start_reader(self) -> dict[str, Any] | None:
        """Start reader supervision once catalogd (which migrates) is ready.

        Soft readiness: only background reads depend on the reader, so a slow
        or failing reader is reported in its status file and retried by its
        loop rather than failing Runtime Host startup.
        """

        if not self.reader_enabled or self.reader_socket_path is None:
            return None

        self._ensure_reader_task()
        deadline = asyncio.get_running_loop().time() + CATALOG_READER_READINESS_TIMEOUT_SECONDS
        while asyncio.get_running_loop().time() < deadline:
            ping = await self._reader_ping()
            if ping is not None and catalog_reader_ping_is_compatible(ping):
                self._note_reader_usable(ping)
                self._write_reader_status("running", ping=ping, ownership=self.reader_ownership, restart_count=self._reader_restart_count)
                return ping
            await asyncio.sleep(0.05)
        logger.warning("catalog reader not ready after %.0fs; background reads wait for it", CATALOG_READER_READINESS_TIMEOUT_SECONDS)
        return None

    def _ensure_reader_task(self) -> None:
        if self._reader_task is None or self._reader_task.done():
            self._reader_task = asyncio.create_task(self._run_reader(), name="catalog-reader-supervisor")

    def _note_reader_usable(self, ping: dict[str, Any]) -> None:
        pid = ping.get("pid")
        if isinstance(pid, int):
            self._reader_seen_usable = (pid, asyncio.get_running_loop().time())

    async def _reader_ping(self) -> dict[str, Any] | None:
        if self.reader_health_client is None:
            return None
        try:
            return await self.reader_health_client.call("ping.v2")
        except CatalogUnavailable:
            return None
        except CatalogRemoteError as exc:
            # A fenced reader answers schema_incompatible until it exits.
            return {"ready": False, "error": exc.code}

    async def _run_reader(self) -> None:
        backoff = 0.1
        while not self._stopping:
            ping = await self._reader_ping()
            if ping is not None and catalog_reader_ping_is_compatible(ping):
                backoff = 0.1
                self._write_reader_status("running", ping=ping, ownership=self.reader_ownership)
                await asyncio.sleep(self._reader_ping_interval())
                continue
            if ping is not None:
                # Answering but not usable: a fenced reader on its way out, or
                # a blue-green peer's reader for another schema. Never race it
                # for the socket; spawn only when nothing answers.
                self._write_reader_status("waiting_for_compatible_reader", ping=ping, ownership="adopted")
                await asyncio.sleep(0.1)
                continue
            try:
                rust_bin = _resolve_rust_catalogd_bin()
                if rust_bin is not None:
                    reader_cmd = [
                        rust_bin,
                        "--reader",
                        "--database",
                        str(self.database_path),
                        "--socket",
                        str(self.reader_socket_path),
                        "--runtime-boot-id",
                        RUNTIME_BOOT_ID,
                    ]
                else:
                    reader_cmd = [
                        sys.executable,
                        "-m",
                        "zerg.catalogd",
                        "--reader",
                        "--database",
                        str(self.database_path),
                        "--socket",
                        str(self.reader_socket_path),
                        "--runtime-boot-id",
                        RUNTIME_BOOT_ID,
                    ]
                process = await asyncio.create_subprocess_exec(*reader_cmd)
                self._reader_process = process
                self._write_reader_status("starting", ownership="owned", pid=process.pid)
                loop = asyncio.get_running_loop()
                started_at = loop.time()
                last_usable_at: float | None = None
                last_ping_usable = False
                while process.returncode is None and not self._stopping:
                    poll_timeout = self._reader_ping_interval() if last_ping_usable else SUPERVISOR_UNHEALTHY_PING_INTERVAL_SECONDS
                    try:
                        await asyncio.wait_for(process.wait(), timeout=poll_timeout)
                    except TimeoutError:
                        ping = await self._reader_ping()
                        now = loop.time()
                        # Only this process's reader counts: until it publishes
                        # its socket, a predecessor's may still answer there.
                        usable = (
                            ping is not None and catalog_reader_ping_is_compatible(ping) and ping.get("runtime_boot_id") == RUNTIME_BOOT_ID
                        )
                        last_ping_usable = usable
                        if usable:
                            self._note_reader_usable(ping)
                        seen = self._reader_seen_usable
                        if seen is not None and seen[0] == process.pid:
                            last_usable_at = seen[1]
                        if usable:
                            backoff = 0.1
                            self._write_reader_status("running", ping=ping, ownership="owned", restart_count=self._reader_restart_count)
                        else:
                            if ping is not None and ping.get("error") == "schema_incompatible":
                                # Release pooled keep-alive sockets so a fenced
                                # reader can drain and exit without waiting out
                                # the kill timer.
                                await self.client.close()
                                await self.projector_client.close()
                                await self.reader_health_client.close()
                            if (last_usable_at is not None and now - last_usable_at > CATALOG_READER_UNUSABLE_KILL_SECONDS) or (
                                last_usable_at is None and now - started_at > CATALOG_READER_START_KILL_SECONDS
                            ):
                                logger.warning("catalog reader pid %s stopped answering usably; killing it", process.pid)
                                await self._terminate_reader_process()
                if self._stopping:
                    return
                self._reader_restart_count += 1
                self._write_reader_status(
                    "degraded",
                    ownership="none",
                    last_exit_code=process.returncode,
                    restart_count=self._reader_restart_count,
                )
            except asyncio.CancelledError:
                await self._terminate_reader_process()
                raise
            except Exception as exc:
                self._reader_restart_count += 1
                self._write_reader_status(
                    "degraded",
                    ownership="none",
                    error=f"{type(exc).__name__}: {exc}",
                    restart_count=self._reader_restart_count,
                )
            finally:
                if self._reader_process is not None and self._reader_process.returncode is not None:
                    self._reader_process = None
            await asyncio.sleep(backoff)
            backoff = min(5.0, backoff * 2)

    async def _terminate_reader_process(self) -> None:
        process = self._reader_process
        if process is None or process.returncode is not None:
            return
        process.terminate()
        try:
            await asyncio.wait_for(process.wait(), timeout=CATALOG_READER_TERMINATE_GRACE_SECONDS)
        except TimeoutError:
            process.kill()
            await process.wait()
        self._reader_process = None

    async def stop(self) -> None:
        self._stopping = True
        # Close the clients' idle connections before SIGTERM so the daemon's
        # shutdown does not wait on them.
        await self.client.close()
        await self.projector_client.close()
        if self.reader_health_client is not None:
            await self.reader_health_client.close()
        await self._terminate_reader_process()
        if self._reader_task is not None:
            if not self._reader_task.done():
                self._reader_task.cancel()
                try:
                    await self._reader_task
                except asyncio.CancelledError:
                    pass
            self._reader_task = None
            self._write_reader_status("stopped", ownership="none")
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
            logger.error("In-process catalogd thread did not exit within 10s; retaining thread handle")
            return
        self._inprocess_stop_fn = None
        self._inprocess_thread = None

    async def _run_inprocess_once(self) -> None:
        """Run CatalogDaemon on a dedicated thread+loop so sync callers never deadlock."""
        from contextlib import suppress

        from zerg.catalogd.server import CatalogDaemon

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
                daemon = CatalogDaemon(
                    database_path=self.database_path,
                    socket_path=self.socket_path,
                    runtime_boot_id=RUNTIME_BOOT_ID,
                )
                stop_ev = asyncio.Event()
                thread_loop_holder.append(asyncio.get_running_loop())
                stop_event_holder.append(stop_ev)
                if stop_flag.is_set():
                    stop_ev.set()
                await daemon.start()
                started_event.set()
                serve_task = asyncio.create_task(daemon.serve_forever(), name="catalogd-inprocess-serve")
                stop_task = asyncio.create_task(stop_ev.wait(), name="catalogd-inprocess-stop")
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

        thread = threading.Thread(target=_thread_main, name="catalogd-inprocess-loop", daemon=True)
        self._inprocess_stop_fn = _request_stop
        self._inprocess_thread = thread
        thread.start()
        try:
            failures = 0
            while thread.is_alive() and not self._stopping:
                if started_event.is_set():
                    try:
                        ping = await self.client.call("ping.v2")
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
                        self._write_status("degraded", ownership="owned", mode="inprocess", error="catalogd is not responding")
                await asyncio.sleep(SUPERVISOR_HEALTHY_PING_INTERVAL_SECONDS if started_event.is_set() else 0.05)
            await asyncio.to_thread(thread.join, 10.0)
            if error_holder and not self._stopping:
                raise error_holder[0]
        finally:
            await self._stop_inprocess_daemon()

    async def _run(self) -> None:
        backoff = 0.1
        while not self._stopping:
            try:
                ping = await self.client.call("ping.v2")
            except CatalogUnavailable:
                ping = None
            if ping is not None and self._is_compatible(ping):
                self._write_status("running", ping=ping, ownership=self.ownership)
                await asyncio.sleep(SUPERVISOR_HEALTHY_PING_INTERVAL_SECONDS)
                continue
            if ping is not None:
                # A blue-green peer still owns the shared socket with an older
                # table shape. Never claim readiness or race its schema lock.
                self._write_status("waiting_for_compatible_owner", ping=ping, ownership="adopted")
                await self.client.close()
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
                    rust_bin = _resolve_rust_catalogd_writer_bin()
                    if rust_bin is not None:
                        await asyncio.to_thread(_ensure_catalog_schema_ready, self.database_path)
                        cmd = [
                            rust_bin,
                            "--writer",
                            "--database",
                            str(self.database_path),
                            "--socket",
                            str(self.socket_path),
                            "--runtime-boot-id",
                            RUNTIME_BOOT_ID,
                        ]
                    else:
                        cmd = [
                            sys.executable,
                            "-m",
                            "zerg.catalogd",
                            "--database",
                            str(self.database_path),
                            "--socket",
                            str(self.socket_path),
                            "--runtime-boot-id",
                            RUNTIME_BOOT_ID,
                        ]
                    process = await asyncio.create_subprocess_exec(*cmd)
                    self._process = process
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
                if self._process is not None and self._process.returncode is not None:
                    self._process = None
                await self.client.close()
                await self.projector_client.close()
            await asyncio.sleep(backoff)
            backoff = min(5.0, backoff * 2)

    async def _monitor_owned_process(self, process: asyncio.subprocess.Process) -> int:
        """Publish live owned-daemon state while retaining process supervision."""

        while process.returncode is None and not self._stopping:
            healthy = False
            try:
                ping = await self.client.call("ping.v2")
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
            wait_timeout = SUPERVISOR_HEALTHY_PING_INTERVAL_SECONDS if healthy else SUPERVISOR_UNHEALTHY_PING_INTERVAL_SECONDS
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
        return catalogd_ping_is_compatible(ping)

    def _write_reader_status(self, status: str, **details: Any) -> None:
        signature = (status, details.get("ownership"), details.get("restart_count"), details.get("last_exit_code"), details.get("error"))
        if signature != self._last_logged_reader_status:
            self._last_logged_reader_status = signature
            level = logging.WARNING if status in {"degraded", "waiting_for_compatible_reader"} else logging.INFO
            context = {"tag": "CATALOGD", "event": "reader_state_changed", "status": status}
            for key in ("ownership", "pid", "last_exit_code", "error", "restart_count"):
                if key in details:
                    context[key] = details[key]
            logger.log(level, "catalog reader supervisor state changed", extra=context)
        self._write_status_file(self.reader_status_path, status, details)

    def _write_status(self, status: str, *, log_transition: bool = True, **details: Any) -> None:
        if log_transition:
            self._log_status_transition(status, details)
        self._write_status_file(self.status_path, status, details)

    @staticmethod
    def _reader_ping_interval() -> float:
        return max(0.1, min(SUPERVISOR_HEALTHY_PING_INTERVAL_SECONDS, CATALOG_READER_UNUSABLE_KILL_SECONDS / 2.0))

    def _write_status_file(self, status_path: Path, status: str, details: dict[str, Any]) -> None:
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
        previous = self._last_written_status_files.get(status_path)
        if (
            previous is not None
            and previous[0] == status_key
            and (now - previous[1]) < SUPERVISOR_STATUS_REWRITE_INTERVAL_SECONDS
            and status_path.exists()
        ):
            return
        status_path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "schema_version": CATALOG_SCHEMA_VERSION,
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "status": status,
            "observed_at_unix": time.time(),
            "supervisor_pid": os.getpid(),
            **details,
        }
        fd, temporary = tempfile.mkstemp(prefix=f".{status_path.name}.", dir=status_path.parent)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                json.dump(payload, handle, sort_keys=True, separators=(",", ":"))
                handle.write("\n")
                handle.flush()
            os.replace(temporary, status_path)
            self._last_written_status_files[status_path] = (status_key, now)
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
            "tag": "CATALOGD",
            "event": "supervisor_state_changed",
            "status": status,
            "ownership": details.get("ownership", "unknown"),
            "restart_count": restart_count,
        }
        for key in ("pid", "last_exit_code", "error"):
            if key in details:
                context[key] = details[key]
        logger.log(level, "catalogd supervisor state changed", extra=context)


_supervisor: CatalogdSupervisor | None = None


async def start_catalogd_supervisor(*, readiness_timeout_seconds: float | None = None) -> dict[str, Any]:
    global _supervisor
    if _supervisor is None:
        database_path, socket_path = catalogd_paths()
        inprocess = _catalogd_inprocess_enabled()
        reader_enabled = _catalog_reader_enabled(inprocess=inprocess)
        _supervisor = CatalogdSupervisor(
            database_path=database_path,
            socket_path=socket_path,
            inprocess=inprocess,
            reader_enabled=reader_enabled,
        )
    return await _supervisor.start(
        readiness_timeout_seconds=readiness_timeout_seconds or CATALOGD_COLD_START_READINESS_TIMEOUT_SECONDS,
    )


async def stop_catalogd_supervisor() -> None:
    global _supervisor
    if _supervisor is not None:
        await _supervisor.stop()
    _supervisor = None


# A process with no supervisor of its own can be pointed at a catalogd that something else runs (the provider
# factory's harness runs one as a child process and drives served routes in-process against it). The socket path
# comes from this variable; each call gets a fresh client, because a CatalogClient binds its admission semaphore
# to the first event loop that uses it and such callers run several loops.
CATALOGD_EXTERNAL_SOCKET_ENV = "LONGHOUSE_CATALOGD_EXTERNAL_SOCKET"
EXTERNAL_CATALOGD_RPC_TIMEOUT_SECONDS = 15.0


def _external_catalogd_client() -> CatalogClient | None:
    raw = os.environ.get(CATALOGD_EXTERNAL_SOCKET_ENV, "").strip()
    if not raw:
        return None
    return CatalogClient(Path(raw), default_timeout_seconds=EXTERNAL_CATALOGD_RPC_TIMEOUT_SECONDS)


def get_catalogd_client() -> CatalogClient | None:
    if _supervisor is not None:
        return _supervisor.client
    return _external_catalogd_client()


def get_catalogd_projector_client() -> CatalogClient | None:
    if _supervisor is not None:
        return _supervisor.projector_client
    return _external_catalogd_client()
