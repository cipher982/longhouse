"""Read-only sibling process for catalogd's background catalog reads.

catalogd runs its one writer, the interactive readers and the background
(projector) readers as threads of one Python process, so a projector reading a
thousand render manifests holds the GIL the writer needs between its SQLite
calls, and a heartbeat that executes in a few milliseconds alone stretches
several-fold under a backfill. This process opens the same catalog read-only
(WAL readers never block the writer) and serves only the methods catalogd
already runs on its projector read lane, with catalogd's own handlers, so the
answer is the same and only the process is different.

Writes, interactive reads, control reads and health reads stay in catalogd.
catalogd still answers every method below too; which process a caller reaches
is the client's choice (``CatalogClient(reader_socket_path=...)``).

Schema fence: the reader never migrates. It refuses to start unless the
catalog's recorded schema version is the one this code was built for, and it
re-reads that record every ``fence_interval_seconds``. When a newer catalogd
migrates the file (or the catalog is replaced), the reader answers
``schema_incompatible`` and exits; its supervisor restarts it, and a restart
against a schema this code does not know fails the same check.

Start gate: a warm candidate (control-plane ``runtime-host-update-continuity.md``
B2) spawns its reader beside its catalogd, before the predecessor drains, so the
reader's interpreter boot and imports (1.2-2.4 s on david010) happen while the
predecessor still serves. Such a reader (``wait_for_start``) touches nothing
until its supervisor writes ``start`` on its stdin, which it does once its own
catalogd answers: the catalog is then this process's and already migrated, and
the socket path is free of the predecessor's reader. End of input means the
start was abandoned, and the reader exits.
"""

from __future__ import annotations

import asyncio
import logging
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from pathlib import Path

from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.routing import READER_METHODS
from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
from zerg.catalogd.schema import CatalogMeta
from zerg.catalogd.schema import CatalogSchemaMismatchError
from zerg.catalogd.schema import create_catalog_reader_engine
from zerg.catalogd.schema import read_catalog_meta
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.server import CatalogDaemonError
from zerg.catalogd.store import CatalogStore

logger = logging.getLogger(__name__)

# The same width as catalogd's projector read lane, so moving the work does not
# also change how much of it reaches the disk at once.
CATALOG_READER_WORKERS = 2
CATALOG_READER_FENCE_INTERVAL_SECONDS = 1.0


class CatalogReaderFenced(CatalogDaemonError):
    """The catalog's schema or identity changed under the reader; it must exit."""


class CatalogReaderStartAbandoned(CatalogDaemonError):
    """A gated reader's supervisor closed its stdin without letting it start."""


READER_START_SIGNAL = b"start\n"


def _read_start_signal() -> bool:
    """Block until the supervisor's start line, or end of input (abandoned)."""

    return sys.stdin.buffer.readline() == READER_START_SIGNAL


class CatalogReaderDaemon(CatalogDaemon):
    def __init__(
        self,
        *,
        database_path: Path,
        socket_path: Path,
        runtime_boot_id: str | None = None,
        schema_generation: str = CATALOG_SCHEMA_GENERATION,
        fence_interval_seconds: float = CATALOG_READER_FENCE_INTERVAL_SECONDS,
        wait_for_start: bool = False,
    ) -> None:
        super().__init__(
            database_path=database_path,
            socket_path=socket_path,
            schema_generation=schema_generation,
            checkpoint_interval_seconds=0.0,
            runtime_boot_id=runtime_boot_id,
        )
        self._fence_interval_seconds = fence_interval_seconds
        self._fence_task: asyncio.Task | None = None
        self._fenced: str | None = None
        self._wait_for_start = wait_for_start

    async def start(self) -> CatalogMeta:
        if self._wait_for_start and not await asyncio.to_thread(_read_start_signal):
            raise CatalogReaderStartAbandoned("catalog reader start was abandoned before its catalog was ready")
        started = time.perf_counter()
        self._validate_socket_parent()
        if not self.database_path.exists():
            # Never create the catalog: only catalogd may, with its schema.
            raise CatalogDaemonError("catalog database does not exist yet")
        try:
            self._engine = create_catalog_reader_engine(self.database_path)
            # Raises CatalogSchemaMismatchError unless the catalog is at this
            # code's schema version: the reader never reads a shape it was not
            # built for.
            self._meta = await asyncio.to_thread(read_catalog_meta, self._engine)
            self._projector_read_executor = ThreadPoolExecutor(
                max_workers=CATALOG_READER_WORKERS,
                thread_name_prefix="catalog-reader",
            )
            self._store = CatalogStore(self._engine)
            await self._publish_socket()
            self._fence_task = asyncio.create_task(self._fence_loop(), name="catalog-reader-fence")
            logger.info(
                "catalog reader ready pid=%d schema_version=%d elapsed_ms=%.1f",
                os.getpid(),
                self._meta.schema_version,
                (time.perf_counter() - started) * 1000.0,
            )
            return self._meta
        except BaseException:
            await self.close()
            raise

    async def serve_forever(self) -> None:
        if self._server is None or self._fence_task is None:
            raise CatalogDaemonError("catalog reader is not started")
        serve = asyncio.create_task(super().serve_forever(), name="catalog-reader-serve")
        fenced = False
        try:
            await asyncio.wait({serve, self._fence_task}, return_when=asyncio.FIRST_COMPLETED)
            if serve.done():
                await serve
                return
            fenced = True
            raise CatalogReaderFenced(self._fenced or "catalog reader fence stopped")
        finally:
            self.drop_idle_connections()
            serve.cancel()
            # A fenced reader stops now. Awaiting the cancelled server waits for
            # every client connection to close, and a client that leaves its
            # answers unread keeps one open forever; close() still drains for
            # an in-process owner that wants it.
            if not fenced:
                with suppress(asyncio.CancelledError):
                    await serve

    async def close(self) -> None:
        if self._fence_task is not None:
            self._fence_task.cancel()
            with suppress(asyncio.CancelledError):
                await self._fence_task
            self._fence_task = None
        await super().close()

    @property
    def fenced(self) -> str | None:
        return self._fenced

    async def _fence_loop(self) -> None:
        assert self._engine is not None and self._meta is not None
        while True:
            await asyncio.sleep(self._fence_interval_seconds)
            try:
                current = await asyncio.to_thread(read_catalog_meta, self._engine)
            except CatalogSchemaMismatchError as exc:
                reason = f"catalog schema changed under the reader: {exc}"
            except Exception:
                # A busy or briefly unreadable meta row is not a schema change.
                logger.warning("catalog reader fence check failed", exc_info=True)
                continue
            else:
                if current.catalog_id == self._meta.catalog_id:
                    continue
                reason = "catalog identity changed under the reader"
            self._fenced = reason
            logger.warning("catalog reader fenced: %s", reason)
            return

    async def _dispatch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if request.method == "ping.v2":
            if request.params:
                return self._error(request, "invalid_request", "catalog metadata methods accept empty params")
            if self._fenced is not None:
                return self._error(request, "schema_incompatible", self._fenced, retryable=True)
            assert self._meta is not None
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "role": "reader",
                    "catalog_id": str(self._meta.catalog_id),
                    "schema_generation": self._schema_generation,
                    "schema_version": self._meta.schema_version,
                    "pid": os.getpid(),
                    "runtime_boot_id": self._runtime_boot_id,
                    "ready": True,
                },
            )
        if request.method not in READER_METHODS:
            return self._error(request, "unknown_method", f"{request.method} is not served by the catalog reader")
        if self._fenced is not None:
            return self._error(request, "schema_incompatible", self._fenced, retryable=True)
        return await super()._dispatch(request)
