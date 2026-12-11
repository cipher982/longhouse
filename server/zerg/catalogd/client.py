"""Persistent, deadline-bounded client for the local catalogd socket."""

from __future__ import annotations

import asyncio
import os
import secrets
import select
import socket
import struct
import threading
import time
from pathlib import Path
from typing import Any

from zerg.catalogd.protocol import HEADER_BYTES
from zerg.catalogd.protocol import MAX_PAYLOAD_BYTES
from zerg.catalogd.protocol import CatalogRpcMessage
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import FrameTooLarge
from zerg.catalogd.protocol import ProtocolError
from zerg.catalogd.protocol import decode_frame
from zerg.catalogd.protocol import encode_frame
from zerg.catalogd.protocol import read_frame
from zerg.catalogd.routing import READER_METHODS
from zerg.metrics import catalog_rpc_seconds
from zerg.request_context import current_request_id

_SAFE_RETRY_METHODS = {
    # create is an idempotent mutation keyed by caller-supplied token_id. It is
    # safe to replay the exact request after a response is lost.
    "auth.device.create.v2",
    "auth.device.list.v2",
    "auth.device.validate.v2",
    "auth.owner.get.v2",
    "auth.single_tenant.ensure.v2",
    "machine.enrollment.list.v2",
    "auth.user.get_cp.v2",
    "machine.health.list.v2",
    # apply is idempotent on (device_id, received_at) and rejects a key reused
    # with different content, so a lost response can safely replay once.
    "machine.heartbeat.apply.v2",
    "machine.presence.policy.v2",
    "machine.presence.upsert.v2",
    # Upserts on (owner, device, slept_at): a lost response can replay.
    "machine.sleeps.record.v2",
    "machine.sleeps.read.v2",
    "machine.workspace.list.v2",
    "notification.presence.upsert.v2",
    "notification.presence.visible.read.v2",
    "notification.apns.device.upsert.v2",
    "notification.apns.live_activity.upsert.v2",
    "notification.apns.live_activity.end.v2",
    # A pure read of the current lease.
    "control.grant.read.v2",
    # Both control mutations are caller-keyed and exact/idempotent. A replay
    # returns the reserved grant or observes the already-terminal operation.
    "control.command.prepare.v2",
    "control.operation.finish.v2",
    "session.runtime.apply.v2",
    "ping.v2",
    "schema.v2",
    "writer.stats.v2",
    "writer.admission.activation.read.v2",
    "writer.admission.activation.record.v2",
    "session.alias.resolve.v2",
    "session.console.create.v2",
    "session.console.turn.enqueue.v2",
    "session.console.turn.current.v2",
    "session.console.turn.starting_for_device.v2",
    "session.console.turn.update.v2",
    "session.launch.local.create.v2",
    "session.launch.local.resume.v2",
    "session.launch.local.finish.v2",
    "interaction.register.v2",
    "interaction.list.v2",
    "interaction.resolve.v2",
    "interaction.decision.read.v2",
    "session.input.queued.list.v2",
    "session.input.sweep_stale.v2",
    "session.input.claim.v2",
    "session.input.finish.v2",
    "session.input.attachment.create.v2",
    "session.input.attachment.delete.v2",
    "session.input.attachment.list.v2",
    "session.input.attachment.read.v2",
    "session.input.receipt.read.v2",
    "session.input.recent.list.v2",
    "session.read.v2",
    # Pure reads on the two-slot interactive lane. A full lane answers
    # resource_exhausted at once; without a retry here the session detail
    # page's subagent list read 503s whenever it lands beside a transcript read.
    "session.subagents.list.v2",
    "session.provider_facts.list.v2",
    "session.input.receipts.list.v2",
    "session.shadow_state.read.v2",
    "session.shadow_state.read.batch.v2",
    "session.shadow_state.health.v2",
    "session.read.batch.v2",
    "session.preferences.update.v2",
    "session.active.list.v2",
    "session.timeline.list.v2",
    # Read-only aggregate over the same snapshot as the timeline.
    "machine.activity.summary.v2",
    # Read-only aggregate of provider CLI releases seen per owner.
    "session.provider_versions.summary.v2",
    "session.titles.search.v2",
    "directed_input.create.v2",
    "directed_input.link_receipt.v2",
    "directed_input.list.v2",
    "directed_input.read.v2",
    # Storage-v2 manifests are caller-identified by UUID/envelope hash. Exact
    # replay returns the durable manifest receipt; conflicting replay is rejected.
    "storage.source_epoch.open.v2",
    "storage.raw_object.commit.v2",
    "storage.source_epoch.manifest.v2",
    "storage.source_epoch.precheck.v2",
    "storage.source_resume.read.v2",
    "storage.raw_object.exists.batch.v2",
    "storage.render.objects.known.batch.v2",
    "storage.session.read.v2",
    "storage.session.projector.read.v2",
    "storage.session.canary.lookup.v2",
    "storage.session.title.candidates.v2",
    "storage.session.title.complete.v2",
    "storage.session.title.fail.v2",
    "storage.session.title.dependency.reconcile.v2",
    "storage.session.title.dependency.acquire.v2",
    "storage.session.title.dependency.fail.v2",
    "storage.session.title.dependency.recover.v2",
    "storage.session.title.dependency.health.v2",
    "storage.session.delete.v2",
    "storage.session.relinked_legacy.reconcile.v2",
    "storage.session.legacy_twin.retire.v2",
    "storage.session.render_generation.restore.v2",
    "storage.session.timeline.list.v2",
    "storage.health.v2",
    "tenant.funnel.facts.read.v2",
    "storage.telemetry.summary.v2",
    "storage.session.raw_manifest.v2",
    "storage.session.raw_neighborhood.v2",
    "storage.session.projector.raw_manifest.v2",
    "storage.session.render_manifest.v2",
    "storage.session.turn_index.v2",
    # A transcript chunk write is guarded by its base revision: a replay of a
    # write that committed answers conflict, and the materializer recomputes.
    "storage.session.transcript_chunks.read.v2",
    "storage.session.transcript_chunks.select.v2",
    "storage.session.transcript_chunks.window.v2",
    "storage.session.transcript_chunks.known.batch.v2",
    "storage.session.transcript_chunks.unmaterialized.v2",
    "storage.session.transcript_chunks.write.v2",
    "storage.session.render_objects.list.v2",
    "storage.session.render_objects.ids.v2",
    "storage.session.render_objects.read.v2",
    # Deletion's two read RPCs: both are pure reads, safe to replay.
    "storage.session.purge_manifest.v2",
    "storage.session.owned.list.v2",
    "storage.session.semantic_projection.repair.v2",
    "storage.media.commit.v2",
    "storage.media.read.v2",
    "storage.media.exists.batch.v2",
    "projector.state.advance.v2",
    "projector.state.claim.v2",
    "projector.state.complete.v2",
    "projector.state.fail.v2",
    "projector.state.list_lag.v2",
    "projector.coverage.read.v2",
    "projector.state.requeue.v2",
    "projector.store.bind.v2",
    "migration.run.summary.v2",
    # search.db is disposable and every mutation is exact/idempotent on its
    # object, generation, or session identity. Reads and ping are replay-safe.
    "search.ping.v2",
    "search.index.object.v2",
    "search.index.objects.v2",
    "search.index.publish.v2",
    "search.embedding.source.v2",
    "search.query.v2",
    "worklog.day.v2",
    "worklog.snapshot.release.v2",
    "search.session.delete.v2",
    "search.session.reclassify_origin.v2",
    "search.session.reconcile_visibility.v2",
}

# speed-of-light-database.md separates the 250 ms p95 performance target from
# the 1 s hard-failure budget. The default client deadline is the hard bound;
# health probes and other callers that need a tighter bound pass one explicitly.
DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS = 1.0
_TEST_RPC_TIMEOUT_ENV = "LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS"


def default_catalog_rpc_timeout_seconds() -> float:
    """The deadline a client without its own budget uses.

    Production is always DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS. Inside the
    isolated test container (LONGHOUSE_TEST_ISOLATED=1, set by
    scripts/qa/test-isolation.py) the deadline is widened, because the
    tests assert what catalogd stores, not how fast a loaded shared runner
    schedules it: a 1 s miss failed unrelated tests on CI. Tests of the
    deadline itself pass an explicit budget.
    """

    if os.environ.get("LONGHOUSE_TEST_ISOLATED") == "1":
        try:
            widened = float(os.environ.get(_TEST_RPC_TIMEOUT_ENV, ""))
        except ValueError:
            return DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS
        if widened > 0:
            return widened
    return DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS


# The gate bounds connections, not catalog work: catalogd queues writes on its
# one writer and reads on their own executors. At 8 it was the first queue a
# bulk import hit (about six calls per envelope), and interactive reads waited
# behind import commits in it. At 32 imports queue at the writer instead, which
# is the stage that actually serializes (write-path-first-principles.md,
# "Bottleneck tiers").
DEFAULT_CATALOG_RPC_MAX_CONCURRENCY = 32

# Launch lifecycle RPCs do not belong under the hot-read budget. They are
# human-initiated and low-frequency, and the two costs are wildly asymmetric: a
# false "unavailable" aborts a launch the user asked for, while waiting longer
# is invisible inside a launch that already takes seconds. The 1 s bound also
# cannot cover the first call after a Runtime Host start, which pays cold
# schema and first-write-transaction costs -- that alone made the first managed
# launch after every restart fail, and made a committed launch outcome surface
# to the engine as a 503.
MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS = 10.0


class CatalogUnavailable(RuntimeError):
    """catalogd did not answer this call.

    ``outcome_unknown`` separates the two cases callers must not conflate. A
    socket or protocol error means the daemon never processed the request, so
    the effect definitely did not happen and a caller may safely say so or
    retry. A deadline expiry means only that the answer did not arrive in time:
    the write may well have committed, and telling the caller it failed is a
    lie that has already cost a killed launch and a duplicated peer message.

    The machine control channel already draws this distinction as
    ``delivery_certainty`` of ``not_sent`` versus ``ambiguous``.
    """

    def __init__(self, message: str, *, outcome_unknown: bool = False) -> None:
        super().__init__(message)
        self.outcome_unknown = outcome_unknown


class CatalogRequestInvalid(ValueError):
    """The request itself cannot be sent to catalogd; resending it unchanged cannot succeed.

    Not a :class:`CatalogUnavailable`: nothing about catalogd's health is in
    question. Reporting an unframeable request as "temporarily unavailable"
    made the Machine Agent resend one oversized runtime batch for ten hours on
    2026-10-05 while every event queued behind it waited.
    """


class CatalogRequestTooLarge(CatalogRequestInvalid):
    """The request exceeds the catalogd frame limit; a smaller request can succeed."""


def _encode_request(request: CatalogRpcRequest) -> bytes:
    try:
        return encode_frame(request)
    except FrameTooLarge as exc:
        raise CatalogRequestTooLarge(f"{request.method} request exceeds the catalogd frame limit") from exc
    except ValueError as exc:
        # ProtocolError, or json.dumps refusing a value such as NaN.
        raise CatalogRequestInvalid(f"{request.method} request cannot be framed: {exc}") from exc


class CatalogRemoteError(RuntimeError):
    def __init__(self, response_error) -> None:
        super().__init__(response_error.message)
        self.code = response_error.code
        self.retryable = response_error.retryable
        self.retry_after_ms = response_error.retry_after_ms
        self.details = response_error.details


class _Connection:
    """One socket to the daemon, used by one call at a time."""

    __slots__ = ("loop", "reader", "socket_identity", "writer")

    def __init__(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        *,
        loop: asyncio.AbstractEventLoop,
        socket_identity: tuple[int, int] | None,
    ) -> None:
        self.reader = reader
        self.writer = writer
        self.loop = loop
        self.socket_identity = socket_identity

    def idle_and_open(self) -> bool:
        """Still usable: no EOF, nothing unsolicited to read, not closing.

        The daemon never writes to an idle connection, so a readable socket
        here means the peer closed it (or broke the protocol).
        """

        if self.writer.is_closing() or self.reader.at_eof() or self.reader._buffer:  # type: ignore[attr-defined]
            return False
        sock = self.writer.get_extra_info("socket")
        if sock is None:
            return False
        try:
            poller = select.poll()  # select() cannot take a descriptor past FD_SETSIZE
            poller.register(sock.fileno(), select.POLLIN)
            return not poller.poll(0)
        except (OSError, ValueError):
            return False

    def discard(self) -> None:
        """Drop the socket without awaiting, from any loop (its own may be closed)."""
        try:
            self.writer.transport.abort()
        except RuntimeError:
            pass

    async def close(self) -> None:
        self.writer.close()
        try:
            await self.writer.wait_closed()
        except (OSError, RuntimeError):
            pass


def _socket_identity(socket_path: Path) -> tuple[int, int] | None:
    try:
        entry = os.stat(socket_path)
    except OSError:
        return None
    return (entry.st_dev, entry.st_ino)


class CatalogClient:
    def __init__(
        self,
        socket_path: Path,
        *,
        default_timeout_seconds: float | None = None,
        max_concurrency: int = DEFAULT_CATALOG_RPC_MAX_CONCURRENCY,
        reader_socket_path: Path | None = None,
        reuse_connections: bool = False,
    ) -> None:
        """``reuse_connections`` keeps finished calls' sockets for later calls.

        Only for a peer that serves many requests per connection, as catalogd
        does. Opening a socket per call cost a connect, an accept and a new
        handler task on the daemon's event loop for every RPC, which the
        daemon pays under the same GIL as its writer.
        """

        if max_concurrency <= 0:
            raise ValueError("max_concurrency must be positive")
        self.socket_path = socket_path
        # When set, READER_METHODS go to the read-only catalog reader process
        # (catalogd/reader.py) instead of catalogd. There is no fallback to
        # catalogd: the reader is supervised like catalogd, and its callers are
        # background workers that already retry an unavailable catalog.
        self.reader_socket_path = reader_socket_path
        self.default_timeout_seconds = default_catalog_rpc_timeout_seconds() if default_timeout_seconds is None else default_timeout_seconds
        self.max_concurrency = max_concurrency
        self.reuse_connections = reuse_connections
        self._admission = asyncio.Semaphore(max_concurrency)
        # Idle connections per socket path: a connection belongs to the
        # process (catalogd or the reader) that accepted it.
        self._idle: dict[Path, list[_Connection]] = {}

    async def close(self) -> None:
        """Close idle reused connections; a call in flight closes its own."""

        idle = [connection for connections in self._idle.values() for connection in connections]
        self._idle = {}
        loop = asyncio.get_running_loop()
        for connection in idle:
            if connection.loop is loop:
                await connection.close()
            else:
                connection.discard()

    def _checkout(self, socket_path: Path) -> _Connection | None:
        """An idle connection to the process that owns this socket now, if any.

        A restart or a warm handoff replaces the socket file, so a connection
        made to an older inode is dropped with the rest of that path's: its
        process is gone or going, and its peers were made to the same one.
        """

        idle = self._idle.get(socket_path)
        if not idle:
            return None
        loop = asyncio.get_running_loop()
        identity = _socket_identity(socket_path)
        while idle:
            connection = idle.pop()
            if connection.loop is not loop:
                # Made on another (possibly closed) loop; it cannot be awaited here.
                connection.discard()
                continue
            if identity is None or connection.socket_identity != identity:
                for item in [connection, *idle]:
                    item.discard()
                idle.clear()
                return None
            if connection.idle_and_open():
                return connection
            connection.discard()
        return None

    def _keep(self, socket_path: Path, connection: _Connection) -> bool:
        """Return a finished call's connection to its path's idle set, if it may carry another."""

        idle = self._idle.setdefault(socket_path, [])
        if not self.reuse_connections or len(idle) >= self.max_concurrency or not connection.idle_and_open():
            return False
        idle.append(connection)
        return True

    async def _drop_idle(self, socket_path: Path) -> None:
        loop = asyncio.get_running_loop()
        for connection in self._idle.pop(socket_path, []):
            if connection.loop is loop:
                await connection.close()
            else:
                connection.discard()

    async def call(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout_seconds: float | None = None,
    ) -> dict[str, Any]:
        timeout = self.default_timeout_seconds if timeout_seconds is None else timeout_seconds
        if timeout <= 0:
            raise ValueError("timeout_seconds must be positive")
        safe_to_retry = method in _SAFE_RETRY_METHODS
        deadline = asyncio.get_running_loop().time() + timeout
        started = time.monotonic()
        try:
            # One persistent socket plus a process-wide mutex turned unrelated
            # catalog RPCs into a head-of-line queue. Slow snapshots exhausted
            # later callers' deadlines before they sent a frame, which then
            # amplified SSE reconnect storms. The daemon already accepts
            # concurrent Unix connections; use one per call while retaining an
            # explicit bounded admission gate and one wall-clock deadline.
            async with asyncio.timeout_at(deadline):
                async with self._admission:
                    transport_attempts = 0
                    retry_delay_seconds = 0.025
                    while True:
                        remaining = deadline - asyncio.get_running_loop().time()
                        try:
                            return await self._call_once(method, params or {}, remaining)
                        except CatalogRemoteError as exc:
                            if not safe_to_retry or not exc.retryable:
                                raise
                            retry_seconds = max(
                                retry_delay_seconds,
                                max(0, exc.retry_after_ms or 0) / 1_000,
                            )
                            remaining = deadline - asyncio.get_running_loop().time()
                            if retry_seconds >= remaining:
                                raise
                            await asyncio.sleep(retry_seconds)
                            retry_delay_seconds = min(retry_delay_seconds * 2, 0.25)
                        except (OSError, EOFError, ProtocolError, asyncio.IncompleteReadError) as exc:
                            transport_attempts += 1
                            if not safe_to_retry or transport_attempts >= 2:
                                raise CatalogUnavailable(f"catalogd unavailable for {method}") from exc
        except TimeoutError as exc:
            # The request may have been processed and only its answer lost.
            raise CatalogUnavailable(
                f"catalogd deadline exceeded for {method}",
                outcome_unknown=True,
            ) from exc
        finally:
            # The caller's view: admission gate, retries, transport, catalogd
            # queue and execution. Failures count too; a timeout is the tail.
            catalog_rpc_seconds.labels(method=method).observe(time.monotonic() - started)
        raise AssertionError("unreachable")

    def socket_path_for(self, method: str) -> Path:
        if self.reader_socket_path is not None and method in READER_METHODS:
            return self.reader_socket_path
        return self.socket_path

    async def _call_once(self, method: str, params: dict[str, Any], timeout_seconds: float) -> dict[str, Any]:
        monotonic_deadline = time.monotonic_ns() + int(timeout_seconds * 1_000_000_000)
        request = CatalogRpcRequest(
            id=secrets.token_hex(16),
            method=method,
            deadline_mono_ns=str(monotonic_deadline),
            params=params,
            request_id=current_request_id(),
        )
        frame = _encode_request(request)
        socket_path = self.socket_path_for(method)
        connection = self._checkout(socket_path) if self.reuse_connections else None
        reused = connection is not None
        finished = False
        try:
            if connection is None:
                identity = _socket_identity(socket_path)
                reader, writer = await asyncio.open_unix_connection(socket_path)
                connection = _Connection(reader, writer, loop=asyncio.get_running_loop(), socket_identity=identity)
            connection.writer.write(frame)
            await connection.writer.drain()
            response = await read_frame(connection.reader)
            if not isinstance(response, CatalogRpcResponse):
                raise ProtocolError("invalid_request", "catalogd returned a request frame")
            if response.id != request.id:
                raise ProtocolError("invalid_request", "catalogd response id mismatch")
            finished = True
        except (OSError, EOFError, ProtocolError, asyncio.IncompleteReadError):
            if reused:
                # The process closed it; its other idle ones are suspect too.
                await self._drop_idle(socket_path)
            raise
        finally:
            # Cancelled or failed mid-call, an answer may still arrive on the
            # socket, so it can never carry another call.
            if connection is not None and not (finished and self._keep(socket_path, connection)):
                await connection.close()
        if response.error is not None:
            raise CatalogRemoteError(response.error)
        return response.result or {}


_SYNC_SOCKET_POOL = threading.local()


def _get_sync_pool() -> dict[tuple[str, int], socket.socket]:
    pool = getattr(_SYNC_SOCKET_POOL, "sockets", None)
    if pool is None:
        pool = {}
        _SYNC_SOCKET_POOL.sockets = pool
    return pool


def close_sync_catalogd_connections() -> None:
    """Close any thread-local idle sockets held for synchronous catalogd RPCs."""
    pool = getattr(_SYNC_SOCKET_POOL, "sockets", None)
    if not pool:
        return
    for sock in list(pool.values()):
        try:
            sock.close()
        except OSError:
            pass
    pool.clear()


def _take_sync_socket(socket_path: Path, timeout_seconds: float) -> tuple[socket.socket, bool]:
    key = (str(socket_path), os.getpid())
    pool = _get_sync_pool()
    cached = pool.pop(key, None)
    if cached is not None:
        try:
            # If an idle socket is readable, the server closed it (EOF) or left
            # unexpected bytes; discard it before sending anything.
            readable, _, errored = select.select([cached], [], [cached], 0.0)
            if not readable and not errored:
                cached.settimeout(timeout_seconds)
                return cached, True
        except (OSError, ValueError):
            pass
        try:
            cached.close()
        except OSError:
            pass
    fresh = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    fresh.settimeout(timeout_seconds)
    try:
        fresh.connect(str(socket_path))
    except BaseException:
        fresh.close()
        raise
    return fresh, False


def _return_sync_socket(socket_path: Path, sock: socket.socket) -> None:
    key = (str(socket_path), os.getpid())
    pool = _get_sync_pool()
    previous = pool.pop(key, None)
    if previous is not None and previous is not sock:
        try:
            previous.close()
        except OSError:
            pass
    pool[key] = sock


def call_catalogd_sync(
    socket_path: Path,
    method: str,
    *,
    params: dict[str, Any] | None = None,
    timeout_seconds: float | None = None,
    deadline_mono_ns: int | None = None,
) -> dict[str, Any]:
    """Deadline-bounded RPC for synchronous handlers, reusing one UDS per thread.

    ``timeout_seconds`` bounds this attempt's socket wait. ``deadline_mono_ns``
    is when the caller stops wanting the answer at all (its whole retry
    budget); catalogd cuts a read off at it, so a caller that retries must send
    the outer deadline here, or each attempt's read is cut before its retry can
    join it. Defaults to the attempt's own timeout.
    """

    if timeout_seconds is None:
        timeout_seconds = default_catalog_rpc_timeout_seconds()
    if deadline_mono_ns is None:
        deadline_mono_ns = time.monotonic_ns() + int(timeout_seconds * 1_000_000_000)
    request = CatalogRpcRequest(
        id=secrets.token_hex(16),
        method=method,
        deadline_mono_ns=str(deadline_mono_ns),
        params=params or {},
        request_id=current_request_id(),
    )
    frame = _encode_request(request)
    started = time.monotonic()
    response: CatalogRpcMessage | None = None
    try:
        for attempt in range(2):
            connection: socket.socket | None = None
            reused = False
            finished = False
            try:
                connection, reused = _take_sync_socket(socket_path, timeout_seconds)
                connection.sendall(frame)
                header = _recv_exact(connection, HEADER_BYTES)
                payload_length = struct.unpack(">I", header[4:])[0]
                if payload_length > MAX_PAYLOAD_BYTES:
                    raise ProtocolError("invalid_request", "catalogd response exceeds frame limit")
                response = decode_frame(header + _recv_exact(connection, payload_length))
                finished = True
                break
            except (EOFError, OSError):
                if (
                    reused
                    and attempt == 0
                    and (
                        method in _SAFE_RETRY_METHODS
                        or method == "ping.v2"
                        or ".read." in method
                        or ".list." in method
                        or ".get" in method
                        or ".health." in method
                    )
                ):
                    continue
                raise
            finally:
                if connection is not None:
                    if finished:
                        _return_sync_socket(socket_path, connection)
                    else:
                        try:
                            connection.close()
                        except OSError:
                            pass
    except (EOFError, OSError, ProtocolError) as exc:
        raise CatalogUnavailable(f"catalogd unavailable for {method}") from exc
    finally:
        # One attempt; a gateway that retries observes each attempt.
        catalog_rpc_seconds.labels(method=method).observe(time.monotonic() - started)
    if not isinstance(response, CatalogRpcResponse) or response.id != request.id:
        raise CatalogUnavailable("catalogd returned a mismatched response")
    if response.error is not None:
        raise CatalogRemoteError(response.error)
    return response.result or {}


def _recv_exact(connection: socket.socket, length: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < length:
        chunk = connection.recv(length - len(chunks))
        if not chunk:
            raise EOFError("catalogd closed a partial response")
        chunks.extend(chunk)
    return bytes(chunks)
