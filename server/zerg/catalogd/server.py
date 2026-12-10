"""Narrow Unix-socket daemon that exclusively owns catalog schema work."""

from __future__ import annotations

import asyncio
import contextvars
import fcntl
import logging
import os
import stat
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from contextvars import ContextVar
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import ClassVar

from sqlalchemy import exc as sqlalchemy_exc

from zerg.catalogd.handlers import CATALOGD_INLINE_METHODS
from zerg.catalogd.handlers import CATALOGD_ROUTES
from zerg.catalogd.handlers import AccountsMachinesHandlersMixin
from zerg.catalogd.handlers import ControlConsoleHandlersMixin
from zerg.catalogd.handlers import InputsRenderHandlersMixin
from zerg.catalogd.handlers import SessionsHandlersMixin
from zerg.catalogd.handlers import StorageProjectorsHandlersMixin
from zerg.catalogd.handlers import _Route as _Route
from zerg.catalogd.handlers._base import CatalogDaemonError as CatalogDaemonError
from zerg.catalogd.handlers._base import CatalogReaderBusy as CatalogReaderBusy
from zerg.catalogd.handlers._base import CatalogReadExpired as CatalogReadExpired
from zerg.catalogd.handlers._base import CatalogWriterBusy as CatalogWriterBusy
from zerg.catalogd.handlers._base import CatalogWriterClosed as CatalogWriterClosed
from zerg.catalogd.handlers._base import CatalogWriterExpired as CatalogWriterExpired
from zerg.catalogd.handlers.validators import _HEARTBEAT_FIELDS as _HEARTBEAT_FIELDS
from zerg.catalogd.handlers.validators import _HEARTBEAT_OPTIONAL_INTEGER_FIELDS as _HEARTBEAT_OPTIONAL_INTEGER_FIELDS
from zerg.catalogd.handlers.validators import _HEARTBEAT_REQUIRED_INTEGER_FIELDS as _HEARTBEAT_REQUIRED_INTEGER_FIELDS
from zerg.catalogd.handlers.validators import _INPUT_ATTACHMENT_FIELDS as _INPUT_ATTACHMENT_FIELDS
from zerg.catalogd.handlers.validators import _INPUT_RECEIPT_FIELDS as _INPUT_RECEIPT_FIELDS
from zerg.catalogd.handlers.validators import _INTERACTION_REGISTRATION_FIELDS as _INTERACTION_REGISTRATION_FIELDS
from zerg.catalogd.handlers.validators import _LOCAL_LAUNCH_FIELDS as _LOCAL_LAUNCH_FIELDS
from zerg.catalogd.handlers.validators import _LOCAL_LAUNCH_OUTCOME_FIELDS as _LOCAL_LAUNCH_OUTCOME_FIELDS
from zerg.catalogd.handlers.validators import _LOCAL_LAUNCH_PLAN_FIELDS as _LOCAL_LAUNCH_PLAN_FIELDS
from zerg.catalogd.handlers.validators import _LOCAL_RESUME_FIELDS as _LOCAL_RESUME_FIELDS
from zerg.catalogd.handlers.validators import _MANAGED_LEASE_FIELDS as _MANAGED_LEASE_FIELDS
from zerg.catalogd.handlers.validators import PROVIDER_FACT_KINDS as PROVIDER_FACT_KINDS
from zerg.catalogd.handlers.validators import _canonical_uuid as _canonical_uuid
from zerg.catalogd.handlers.validators import _input_link_candidates as _input_link_candidates
from zerg.catalogd.handlers.validators import _is_hash as _is_hash
from zerg.catalogd.handlers.validators import _parse_datetime as _parse_datetime
from zerg.catalogd.handlers.validators import _user_turns_json as _user_turns_json
from zerg.catalogd.handlers.validators import _validate_control_command_result as _validate_control_command_result
from zerg.catalogd.handlers.validators import _validate_conversation_resets as _validate_conversation_resets
from zerg.catalogd.handlers.validators import _validate_delegation_metadata as _validate_delegation_metadata
from zerg.catalogd.handlers.validators import _validate_delegation_payload as _validate_delegation_payload
from zerg.catalogd.handlers.validators import _validate_hash_batch as _validate_hash_batch
from zerg.catalogd.handlers.validators import _validate_heartbeat_stamp as _validate_heartbeat_stamp
from zerg.catalogd.handlers.validators import _validate_input_attachment as _validate_input_attachment
from zerg.catalogd.handlers.validators import _validate_input_receipt as _validate_input_receipt
from zerg.catalogd.handlers.validators import _validate_interaction_registration as _validate_interaction_registration
from zerg.catalogd.handlers.validators import _validate_local_launch_outcome_rpc as _validate_local_launch_outcome_rpc
from zerg.catalogd.handlers.validators import _validate_local_launch_rpc as _validate_local_launch_rpc
from zerg.catalogd.handlers.validators import _validate_local_resume_rpc as _validate_local_resume_rpc
from zerg.catalogd.handlers.validators import _validate_managed_lease as _validate_managed_lease
from zerg.catalogd.handlers.validators import _validate_media_commit as _validate_media_commit
from zerg.catalogd.handlers.validators import _validate_native_id as _validate_native_id
from zerg.catalogd.handlers.validators import _validate_projector_identity as _validate_projector_identity
from zerg.catalogd.handlers.validators import _validate_provider_fact as _validate_provider_fact
from zerg.catalogd.handlers.validators import _validate_provider_facts as _validate_provider_facts
from zerg.catalogd.handlers.validators import _validate_raw_object_commit as _validate_raw_object_commit
from zerg.catalogd.handlers.validators import _validate_render_manifest as _validate_render_manifest
from zerg.catalogd.handlers.validators import _validate_render_order_key as _validate_render_order_key
from zerg.catalogd.handlers.validators import _validate_storage_identity_fields as _validate_storage_identity_fields
from zerg.catalogd.protocol import CatalogRpcError
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import FrameTooLarge
from zerg.catalogd.protocol import ProtocolError
from zerg.catalogd.protocol import read_frame
from zerg.catalogd.protocol import write_frame
from zerg.catalogd.read_deadline import ReadDeadline
from zerg.catalogd.read_deadline import bound_read_deadline
from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import CatalogMeta
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.schema import read_catalog_meta
from zerg.catalogd.schema import read_deployment_activation
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store import adopt_orphan_subagents_once
from zerg.catalogd.store import release_human_roots_from_worker_flag_once
from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import PRIMARY
from zerg.catalogd.writer_lanes import WriterLanes
from zerg.catalogd.writer_stats import CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT as CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT
from zerg.catalogd.writer_stats import CATALOG_WRITER_MAX_DEPTH_DEFAULT as CATALOG_WRITER_MAX_DEPTH_DEFAULT
from zerg.catalogd.writer_stats import CatalogWriterStats as CatalogWriterStats
from zerg.catalogd.writer_stats import thread_write_chars
from zerg.request_context import reset_request_id
from zerg.request_context import set_request_id

logger = logging.getLogger(__name__)

# Reads are cut off once every caller has given up (read_deadline.py), so an
# abandoned read no longer holds a slot and the lane is sized for throughput.
# Rows are materialized in Python, which holds the GIL, so more threads in this
# one process stop helping well before the host's cores run out; six overlap
# SQLite's page reads without starving the writer and the socket loop.
# Requests wait in FIFO order behind the workers, and one that expires while
# waiting never runs. Only a full line is refused (catalog-read-path.md).
CATALOG_INTERACTIVE_READ_WORKERS = 6
CATALOG_INTERACTIVE_READ_QUEUE = 24
CATALOG_CONTROL_READ_WORKERS = 1
CATALOG_CONTROL_READ_MAX_DEPTH = 8

CATALOG_WRITER_SLOW_MS_DEFAULT = 250.0
CATALOG_WAL_RECLAIM_BUSY_TIMEOUT_MS = 250
_HEARTBEAT_PRUNE_MAX_BATCHES = 20
_PLANNER_STATISTICS_MAX_AGE = timedelta(hours=24)
_PLANNER_STATISTICS_SLOW_TABLE_MS = 500.0

_REQUEST_DEADLINE_NS: ContextVar[int | None] = ContextVar("catalogd_request_deadline_ns", default=None)


class CatalogDaemon(
    AccountsMachinesHandlersMixin,
    ControlConsoleHandlersMixin,
    InputsRenderHandlersMixin,
    SessionsHandlersMixin,
    StorageProjectorsHandlersMixin,
):
    _INLINE_METHODS = CATALOGD_INLINE_METHODS
    _METHODS: ClassVar[dict[str, _Route]] = CATALOGD_ROUTES

    def __init__(
        self,
        *,
        database_path: Path,
        socket_path: Path,
        schema_generation: str = CATALOG_SCHEMA_GENERATION,
        checkpoint_interval_seconds: float = 30.0,
        runtime_boot_id: str | None = None,
        wait_for_handoff: bool = False,
    ) -> None:
        self._e2e_reset_enabled = os.getenv("ENVIRONMENT", "").strip() == "test:e2e" and os.getenv("TESTING", "").strip().lower() in {
            "1",
            "true",
            "yes",
            "on",
        }
        self.database_path = database_path.expanduser().resolve()
        self.socket_path = socket_path.expanduser().resolve()
        self.lock_path = self.database_path.with_suffix(f"{self.database_path.suffix}.catalogd.lock")
        self._lock_handle = None
        self._engine = None
        self._server: asyncio.AbstractServer | None = None
        # Connections waiting for their next request. Clients keep sockets
        # open between calls, and the server's wait_closed waits for every
        # connection, so shutdown closes these and lets in-flight ones finish.
        self._idle_connections: set[asyncio.StreamWriter] = set()
        self._closing_connections = False
        self._published_inode: tuple[int, int] | None = None
        self._meta: CatalogMeta | None = None
        self._schema_generation = schema_generation
        self._checkpoint_interval_seconds = checkpoint_interval_seconds
        self._runtime_boot_id = runtime_boot_id
        self._wait_for_handoff = wait_for_handoff
        self._executor: WriterLanes | None = None
        self._read_executor: ThreadPoolExecutor | None = None
        self._control_read_executor: ThreadPoolExecutor | None = None
        self._projector_read_executor: ThreadPoolExecutor | None = None
        self._store: CatalogStore | None = None
        self._checkpoint_task: asyncio.Task | None = None
        self._device_touch_tasks: set[asyncio.Task] = set()
        self._wal_trim_task: asyncio.Task | None = None
        self._projector_repair_task: asyncio.Task | None = None
        self._maintenance_executor: ThreadPoolExecutor | None = None
        self._repair_executor: ThreadPoolExecutor | None = None
        self._timeline_reads: dict[tuple[tuple[str, object], ...], tuple[asyncio.Task[dict], ReadDeadline]] = {}
        self._session_detail_reads: dict[
            tuple[str, tuple[object, ...], tuple[tuple[str, object], ...]], tuple[asyncio.Task[dict], ReadDeadline]
        ] = {}
        self._read_depth = 0
        self._read_max_depth = CATALOG_INTERACTIVE_READ_WORKERS + CATALOG_INTERACTIVE_READ_QUEUE
        self._control_read_depth = 0
        self._writer_stats = CatalogWriterStats()
        # Set whenever writer admission is open; a pending deployment starts closed.
        self._writer_admission_opened = asyncio.Event()
        if self._writer_stats.snapshot()["accepting"]:
            self._writer_admission_opened.set()
        self._writer_derived_max_depth = max(
            1,
            int(os.getenv("CATALOGD_WRITER_DERIVED_MAX_DEPTH", str(CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT))),
        )
        self._writer_slow_ms = float(os.getenv("CATALOGD_WRITER_SLOW_MS", str(CATALOG_WRITER_SLOW_MS_DEFAULT)))
        self._writer_max_depth = max(
            1,
            int(os.getenv("CATALOGD_WRITER_MAX_DEPTH", str(CATALOG_WRITER_MAX_DEPTH_DEFAULT))),
        )
        self._wal_reclaim_bytes = int(os.getenv("CATALOGD_WAL_RECLAIM_BYTES", str(256 * 1024 * 1024)))
        self._title_health_cache: tuple[float, dict] | None = None

    async def start(self) -> CatalogMeta:
        startup_started = time.perf_counter()

        stage_started = time.perf_counter()
        self.database_path.parent.mkdir(parents=True, exist_ok=True)
        self._validate_socket_parent()
        if self._wait_for_handoff:
            # Warm candidate (B2): spawned before the permit, this process may
            # touch the database only once the predecessor's catalogd let go.
            from zerg.services.catalog_handoff import wait_for_handoff_from_env

            await asyncio.to_thread(wait_for_handoff_from_env, self.lock_path)
            _log_startup_stage("handoff_wait", stage_started)
            stage_started = time.perf_counter()
        self._acquire_lock()
        _log_startup_stage("prepare_paths_and_lock", stage_started)
        try:
            stage_started = time.perf_counter()
            self._engine = create_catalog_engine(self.database_path)
            self._meta = initialize_catalog_schema(self._engine)
            _log_startup_stage("initialize_schema", stage_started)

            stage_started = time.perf_counter()
            adopted = adopt_orphan_subagents_once(self._engine)
            _log_startup_stage("adopt_orphan_subagents", stage_started)
            if adopted:
                logger.info("catalogd adopted %d orphan subagent(s) whose parent now resolves", adopted)

            stage_started = time.perf_counter()
            released = release_human_roots_from_worker_flag_once(self._engine)
            _log_startup_stage("release_human_roots_from_worker_flag", stage_started)
            if released:
                logger.info("catalogd cleared a merged worker's flag from %d human-launched session(s)", released)

            stage_started = time.perf_counter()
            self._executor = WriterLanes()
            self._read_executor = ThreadPoolExecutor(
                max_workers=CATALOG_INTERACTIVE_READ_WORKERS,
                thread_name_prefix="catalogd-read",
            )
            self._control_read_executor = ThreadPoolExecutor(
                max_workers=CATALOG_CONTROL_READ_WORKERS,
                thread_name_prefix="catalogd-control-read",
            )
            self._projector_read_executor = ThreadPoolExecutor(max_workers=2, thread_name_prefix="catalogd-projector-read")
            # A PASSIVE checkpoint yields instead of blocking, so it does not
            # need the writer's exclusivity -- it only ever needed a thread.
            # Running it on the writer meant a periodic maintenance burst
            # head-of-line blocked every interactive write. One worker keeps
            # checkpoints from overlapping each other.
            self._maintenance_executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="catalogd-maintenance")
            # The deferred projector repair scan reads the whole catalog and
            # took 305 s on david010 (2026-12-06). It has its own thread so it
            # can never queue the checkpoint behind it.
            self._repair_executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="catalogd-repair")
            self._store = CatalogStore(self._engine)
            _log_startup_stage("initialize_executors", stage_started)

            stage_started = time.perf_counter()
            retired_outbox = self._store.retire_archive_outbox()
            _log_startup_stage("retire_archive_outbox", stage_started, **retired_outbox)
            # Reap before ensuring, so a generation retired by this build's
            # config is gone before its replacement's rows are created.
            stage_started = time.perf_counter()
            reaped = self._store.reap_retired_projector_states()
            _log_startup_stage("reap_retired_projectors", stage_started, rows=reaped["reaped_rows"])
            if reaped["reaped_rows"]:
                logger.info(
                    "Reaped retired projector generations projectors=%s rows=%d",
                    ",".join(reaped["reaped_projectors"]),
                    reaped["reaped_rows"],
                )
            # A Runtime Host replacement cannot retain claim ownership, but a
            # child-only catalogd restart must preserve work still running in
            # the same host process. The shared boot id distinguishes them.
            active_workers = (
                ()
                if self._runtime_boot_id is None
                else (
                    f"semantic-v2:{self._runtime_boot_id}",
                    f"search-v2:{self._runtime_boot_id}",
                    f"embeddings-v2:{self._runtime_boot_id}",
                )
            )
            stage_started = time.perf_counter()
            released = self._store.release_projector_claims_on_startup(
                active_worker_ids=active_workers,
                observed_at=datetime.now(UTC),
            )
            _log_startup_stage("release_stale_projector_claims", stage_started, released=released["released"])

            stage_started = time.perf_counter()
            self._meta = read_catalog_meta(self._engine)
            if os.getenv("LONGHOUSE_CATALOGD_TEST_EXIT_AFTER_SCHEMA") == "1":
                os._exit(93)
            await self._publish_socket()
            if self._checkpoint_interval_seconds > 0:
                self._checkpoint_task = asyncio.create_task(
                    self._checkpoint_loop(),
                    name="catalogd-checkpoint",
                )
                self._wal_trim_task = asyncio.create_task(
                    self._wal_trim_loop(),
                    name="catalogd-wal-trim",
                )
            _log_startup_stage("publish_socket", stage_started)
            self._projector_repair_task = asyncio.create_task(
                self._repair_projector_states(),
                name="catalogd-projector-repair",
            )
            # The cutover probe's queued-input read imports this module lazily,
            # and its first import cost 160-250 ms inside the probe. Importing
            # it here overlaps that with the runtime's own startup instead.
            threading.Thread(target=_warm_cutover_read_imports, name="catalogd-import-warmup", daemon=True).start()
            _log_startup_stage("total", startup_started)
            return self._meta
        except BaseException:
            await self.close()
            raise

    async def serve_forever(self) -> None:
        if self._server is None:
            raise CatalogDaemonError("catalogd is not started")
        async with self._server:
            await self._server.serve_forever()

    def drop_idle_connections(self) -> None:
        """Close connections waiting for their next request; in-flight ones finish.

        Cancelling `serve_forever` waits for every connection to close, and
        clients keep theirs open between calls. Call this first, or shutdown
        waits on them until the supervisor kills the process.
        """
        self._closing_connections = True
        for idle in list(self._idle_connections):
            idle.close()

    async def close(self) -> None:
        if self._projector_repair_task is not None:
            self._projector_repair_task.cancel()
            with suppress(asyncio.CancelledError):
                await self._projector_repair_task
            self._projector_repair_task = None
        if self._wal_trim_task is not None:
            self._wal_trim_task.cancel()
            with suppress(asyncio.CancelledError):
                await self._wal_trim_task
            self._wal_trim_task = None
        if self._checkpoint_task is not None:
            self._checkpoint_task.cancel()
            with suppress(asyncio.CancelledError):
                await self._checkpoint_task
            self._checkpoint_task = None
        if self._server is not None:
            self._server.close()
            self.drop_idle_connections()
            await self._server.wait_closed()
            self._server = None
        self._unlink_published_socket()
        self._store = None
        if self._executor is not None:
            self._executor.shutdown(wait=True, cancel_futures=True)
            self._executor = None
        if self._read_executor is not None:
            self._read_executor.shutdown(wait=True, cancel_futures=True)
            self._read_executor = None
        if self._control_read_executor is not None:
            self._control_read_executor.shutdown(wait=True, cancel_futures=True)
            self._control_read_executor = None
        if self._projector_read_executor is not None:
            self._projector_read_executor.shutdown(wait=True, cancel_futures=True)
            self._projector_read_executor = None
        if self._maintenance_executor is not None:
            self._maintenance_executor.shutdown(wait=True, cancel_futures=True)
            self._maintenance_executor = None
        if self._repair_executor is not None:
            self._repair_executor.shutdown(wait=True, cancel_futures=True)
            self._repair_executor = None
        if self._engine is not None:
            self._engine.dispose()
            self._engine = None
        if self._lock_handle is not None:
            fcntl.flock(self._lock_handle.fileno(), fcntl.LOCK_UN)
            self._lock_handle.close()
            self._lock_handle = None

    def _validate_socket_parent(self) -> None:
        self.socket_path.parent.mkdir(parents=True, exist_ok=True)
        socket_parent = self.socket_path.parent.lstat()
        if stat.S_ISLNK(socket_parent.st_mode) or not stat.S_ISDIR(socket_parent.st_mode):
            raise CatalogDaemonError("catalog socket parent must be a directory, not a symlink")
        if socket_parent.st_uid != os.getuid():
            raise CatalogDaemonError("catalog socket parent is not owned by the runtime user")
        if stat.S_IMODE(socket_parent.st_mode) & 0o077:
            raise CatalogDaemonError("catalog socket parent must not be group/world accessible")

    async def _publish_socket(self) -> None:
        """Bind a private temporary socket, then atomically replace the published path."""
        self._prepare_final_socket_path()
        temporary_socket = self.socket_path.with_name(f".{self.socket_path.name}.tmp.{os.getpid()}")
        if len(os.fsencode(temporary_socket)) >= 104:
            raise CatalogDaemonError("catalog socket path exceeds the portable Unix limit")
        temporary_socket.unlink(missing_ok=True)
        self._closing_connections = False
        self._server = await asyncio.start_unix_server(self._handle_connection, path=temporary_socket)
        os.chmod(temporary_socket, 0o600)
        os.replace(temporary_socket, self.socket_path)
        published = self.socket_path.stat()
        self._published_inode = (published.st_dev, published.st_ino)

    def _acquire_lock(self) -> None:
        self.lock_path.parent.mkdir(parents=True, exist_ok=True)
        handle = self.lock_path.open("a+", encoding="utf-8")
        try:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            handle.close()
            raise CatalogDaemonError("catalog lock is already held") from exc
        handle.seek(0)
        handle.truncate()
        handle.write(f"{os.getpid()}\n")
        handle.flush()
        self._lock_handle = handle

    def _prepare_final_socket_path(self) -> None:
        try:
            entry = self.socket_path.lstat()
        except FileNotFoundError:
            return
        if stat.S_ISLNK(entry.st_mode) or not stat.S_ISSOCK(entry.st_mode):
            raise CatalogDaemonError("catalog socket path exists and is not a socket")
        if entry.st_uid != os.getuid():
            raise CatalogDaemonError("catalog socket is not owned by the runtime user")
        self.socket_path.unlink()

    def _unlink_published_socket(self) -> None:
        if self._published_inode is None:
            return
        try:
            current = self.socket_path.stat()
        except FileNotFoundError:
            self._published_inode = None
            return
        if (current.st_dev, current.st_ino) == self._published_inode and stat.S_ISSOCK(current.st_mode):
            self.socket_path.unlink()
        self._published_inode = None

    async def _handle_connection(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while not self._closing_connections:
                self._idle_connections.add(writer)
                try:
                    message = await read_frame(reader)
                finally:
                    self._idle_connections.discard(writer)
                if not isinstance(message, CatalogRpcRequest):
                    raise ProtocolError("invalid_request", "catalogd accepts request frames only")
                try:
                    deadline_token = _REQUEST_DEADLINE_NS.set(int(message.deadline_mono_ns))
                    request_id_token = set_request_id(message.request_id)
                    try:
                        response = await self._dispatch(message)
                    finally:
                        reset_request_id(request_id_token)
                        _REQUEST_DEADLINE_NS.reset(deadline_token)
                except CatalogReaderBusy:
                    response = self._error(
                        message,
                        "resource_exhausted",
                        "catalog read lane is full",
                        retryable=True,
                        retry_after_ms=25,
                    )
                except CatalogWriterClosed:
                    response = self._error(
                        message,
                        "admission_closed",
                        "catalog writer admission is closed",
                        retryable=True,
                    )
                except CatalogWriterBusy:
                    response = self._error(
                        message,
                        "resource_exhausted",
                        "catalog writer queue is full",
                        retryable=True,
                        retry_after_ms=self._writer_stats.suggested_retry_after_ms(),
                    )
                except CatalogWriterExpired:
                    response = self._error(
                        message,
                        "deadline_exceeded",
                        "request expired before reaching the catalog writer",
                        retryable=True,
                    )
                except CatalogReadExpired:
                    response = self._error(
                        message,
                        "deadline_exceeded",
                        "catalog read stopped after its deadline",
                        retryable=True,
                    )
                except Exception:
                    logger.exception("catalogd operation failed method=%s", message.method)
                    response = self._error(
                        message,
                        "internal",
                        "catalog operation failed",
                        # A mutation may have committed before its response was
                        # lost. Callers must reconcile/replay idempotently, not
                        # blindly retry an unknown operation.
                        retryable=False,
                    )
                try:
                    await write_frame(writer, response)
                except FrameTooLarge:
                    # Answer instead of dropping the connection, which the
                    # caller would read as catalogd being down.
                    logger.warning("catalogd response exceeds the frame limit method=%s", message.method)
                    await write_frame(
                        writer,
                        self._error(message, "resource_exhausted", "response exceeds the catalogd frame limit", retryable=False),
                    )
        except (EOFError, asyncio.IncompleteReadError, ConnectionError, ProtocolError):
            pass
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass

    async def _dispatch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if time.monotonic_ns() > int(request.deadline_mono_ns):
            return self._error(request, "deadline_exceeded", "request deadline exceeded", retryable=True)
        if self._engine is None or self._meta is None or self._store is None:
            return self._error(request, "catalog_unavailable", "catalog is not ready", retryable=True)
        if request.method == "test.user_data.reset.v2" and self._e2e_reset_enabled:
            if request.params:
                return self._error(request, "invalid_request", "test.user_data.reset.v2 accepts no parameters")
            return CatalogRpcResponse(
                id=request.id,
                result=await self._run_store(self._store.reset_e2e_user_data),
            )
        route = self._METHODS.get(request.method)
        if route is not None:
            if route.params is not None and set(request.params) != route.params:
                return self._error(request, "invalid_request", route.invalid_message)
            return await getattr(self, route.handler)(request, **dict(route.kwargs))
        if request.method in {"writer.admission.close.v2", "writer.admission.open.v2"}:
            if request.params:
                return self._error(request, "invalid_request", f"{request.method} accepts no parameters")
            writer = self._close_writer_admission() if request.method == "writer.admission.close.v2" else self._open_writer_admission()
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "ready": True,
                    "writer_admission": {
                        **writer,
                        "max_depth": self._writer_max_depth,
                    },
                },
            )
        if request.method == "writer.stats.v2":
            # Read-only and lock-cheap: no catalog read, so it answers even
            # while the writer and readers are saturated, which is when it
            # matters.
            if request.params:
                return self._error(request, "invalid_request", "writer.stats.v2 accepts no parameters")
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "pid": os.getpid(),
                    "runtime_boot_id": self._runtime_boot_id,
                    "writer": {**self._writer_stats.snapshot(), "max_depth": self._writer_max_depth},
                    "histograms": self._writer_stats.histograms(),
                },
            )
        if request.method == "writer.admission.activation.read.v2":
            if request.params:
                return self._error(request, "invalid_request", "activation read accepts no parameters")
            activation = await self._run_control_read_store(read_deployment_activation, self._engine)
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "ready": True,
                    "activation": (
                        {
                            "image_digest": activation.image_digest,
                            "generation": activation.generation,
                            "activated_at": activation.activated_at.isoformat(),
                        }
                        if activation is not None
                        else None
                    ),
                },
            )
        if request.method == "writer.admission.activation.record.v2":
            if set(request.params) != {"image_digest", "generation"}:
                return self._error(request, "invalid_request", "activation record requires image_digest and generation")
            image_digest = request.params["image_digest"]
            generation = request.params["generation"]
            if (
                not isinstance(image_digest, str)
                or not image_digest.strip()
                or len(image_digest.strip()) > 255
                or not isinstance(generation, str)
                or not generation.strip()
                or len(generation.strip()) > 255
            ):
                return self._error(request, "invalid_request", "activation identity is invalid")
            writer_before = self._writer_stats.snapshot()
            if writer_before["accepting"]:
                existing = await self._run_control_read_store(read_deployment_activation, self._engine)
                if existing is not None and existing.image_digest == image_digest.strip() and existing.generation == generation.strip():
                    return CatalogRpcResponse(
                        id=request.id,
                        result={
                            "ready": True,
                            "activation": {
                                "image_digest": existing.image_digest,
                                "generation": existing.generation,
                                "activated_at": existing.activated_at.isoformat(),
                            },
                            "writer_admission": {
                                **writer_before,
                                "max_depth": self._writer_max_depth,
                            },
                        },
                    )
                return self._error(request, "conflict", "activation requires a closed writer or an exact existing receipt")
            if writer_before["depth"] != 0 or writer_before["active_label"] is not None:
                return self._error(request, "conflict", "activation requires a closed, idle writer")
            result = await self._run_store(
                self._record_deployment_activation,
                image_digest=image_digest.strip(),
                generation=generation.strip(),
                allow_closed=True,
            )
            if result.get("conflict"):
                return self._error(request, "conflict", str(result["conflict"]))
            opened = self._open_writer_admission()
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "ready": True,
                    "activation": result["activation"],
                    "writer_admission": {
                        **opened,
                        "max_depth": self._writer_max_depth,
                    },
                },
            )
        if request.params:
            return self._error(request, "invalid_request", "catalog metadata methods accept empty params")
        metadata = await self._run_control_read_store(read_catalog_meta, self._engine)
        if request.method == "ping.v2":
            writer = self._writer_stats.snapshot()
            activation = None
            if (
                metadata.deployment_activation_image_digest
                and metadata.deployment_activation_generation
                and metadata.deployment_activation_at is not None
            ):
                activation = {
                    "image_digest": metadata.deployment_activation_image_digest,
                    "generation": metadata.deployment_activation_generation,
                    "activated_at": metadata.deployment_activation_at.isoformat(),
                }
            result = {
                "catalog_id": str(metadata.catalog_id),
                "schema_generation": self._schema_generation,
                "schema_version": metadata.schema_version,
                "commit_seq": str(metadata.commit_seq),
                "pid": os.getpid(),
                "runtime_boot_id": self._runtime_boot_id,
                "ready": True,
                "writer_admission": {
                    "depth": writer["depth"],
                    "derived_depth": writer["derived_depth"],
                    "derived_rejected": writer["derived_rejected"],
                    "peak_depth": writer["peak_depth"],
                    "max_depth": self._writer_max_depth,
                    "accepting": writer["accepting"],
                    "active_label": writer["active_label"],
                    "active_age_ms": writer["active_age_ms"],
                    "rejected_busy": writer["rejected_busy"],
                    "expired_before_execution": writer["expired_before_execution"],
                },
            }
            if activation is not None:
                result["deployment_activation"] = activation
            # Keep the idle ping shape compatible with older health probes;
            # once a write has happened, expose the bounded per-label series
            # and cumulative execution counters for trusted operators.
            if writer["labels"]:
                result["writer_admission"]["labels"] = writer["labels"]
            if writer.get("write_chars_by_op"):
                result["writer_admission"]["write_chars_by_op"] = writer["write_chars_by_op"]
            return CatalogRpcResponse(id=request.id, result=result)
        if request.method == "schema.v2":
            return CatalogRpcResponse(
                id=request.id,
                result={
                    "catalog_id": str(metadata.catalog_id),
                    "schema_generation": self._schema_generation,
                    "schema_version": metadata.schema_version,
                    "minimum_reader_schema_version": CATALOG_SCHEMA_VERSION,
                    "maximum_reader_schema_version": CATALOG_SCHEMA_VERSION,
                    "commit_seq": str(metadata.commit_seq),
                },
            )
        return self._error(request, "unknown_method", f"unknown catalog method: {request.method}")

    async def _run_store(self, operation, *args, allow_closed: bool = False, lane: str = PRIMARY, **kwargs):
        if self._executor is None:
            raise CatalogDaemonError("catalog executor is not ready")
        admission = self._writer_stats.admit(
            self._writer_max_depth,
            allow_closed=allow_closed,
            lane=lane,
            derived_max_depth=self._writer_derived_max_depth,
        )
        if admission == "closed":
            raise CatalogWriterClosed("catalog writer admission is closed")
        if admission == "busy":
            raise CatalogWriterBusy("catalog writer queue is full")
        # Everything serialized here shares one thread, so a caller's latency is
        # mostly other callers' execution. Recording only total time would keep
        # the interesting half invisible: queue wait is what turns a healthy
        # host into a reported outage, and without a label nobody can say which
        # operation held the writer. This is the cheapest form that answers
        # "who blocked me, and for how long".
        label = getattr(operation, "__name__", "unknown")
        enqueued_at = time.perf_counter()
        deadline_ns = _REQUEST_DEADLINE_NS.get()
        try:
            result = await asyncio.wrap_future(
                self._executor.submit(
                    lane,
                    # The writer thread logs on behalf of this request, so it
                    # runs inside a copy of the caller's context (request id).
                    lambda ctx=contextvars.copy_context(): ctx.run(
                        self._run_store_timed, label, enqueued_at, deadline_ns, operation, args, kwargs
                    ),
                )
            )
        finally:
            self._writer_stats.record_dequeue(lane)
        return result

    def _run_store_timed(self, label, enqueued_at, deadline_ns, operation, args, kwargs):
        started_at = time.perf_counter()
        queue_wait_ms = (started_at - enqueued_at) * 1000.0
        self._writer_stats.mark_active(label, queue_wait_ms)
        chars_before = thread_write_chars()
        try:
            if deadline_ns is not None and time.monotonic_ns() > deadline_ns:
                self._writer_stats.record_expired_before_execution()
                raise CatalogWriterExpired("request expired in the catalog writer queue")
            return operation(*args, **kwargs)
        finally:
            exec_ms = (time.perf_counter() - started_at) * 1000.0
            self._writer_stats.record(label, queue_wait_ms, exec_ms)
            chars_after = thread_write_chars()
            if chars_before is not None and chars_after is not None:
                self._writer_stats.record_write_chars(label, chars_after - chars_before)
            if exec_ms >= self._writer_slow_ms:
                logger.warning(
                    "catalogd writer held for %.0fms by %s (queue wait %.0fms, depth %d)",
                    exec_ms,
                    label,
                    queue_wait_ms,
                    self._writer_stats.depth,
                    extra={
                        "event": "catalogd_writer_held",
                        "op": label,
                        "exec_ms": round(exec_ms),
                        "queue_wait_ms": round(queue_wait_ms),
                        "depth": self._writer_stats.depth,
                    },
                )

    async def _create_backup_snapshot(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        values: dict[str, Path] = {}
        for field in ("output_dir", "data_root"):
            value = request.params[field]
            if not isinstance(value, str) or not value or "\x00" in value or not Path(value).is_absolute():
                return self._error(request, "invalid_request", f"{field} must be an absolute path")
            values[field] = Path(value)
        from zerg.catalogd.backup import BackupProofError
        from zerg.catalogd.backup import create_catalog_snapshot
        from zerg.catalogd.backup import publish_restore_point

        assert self._engine is not None
        try:
            snapshot = await self._run_store(
                create_catalog_snapshot,
                engine=self._engine,
                output_dir=values["output_dir"],
            )
            result = await self._run_read_store(publish_restore_point, snapshot=snapshot, data_root=values["data_root"])
        except BackupProofError as exc:
            return self._error(request, "backup_incomplete", str(exc), retryable=False)
        catalog = result["catalog"]
        objects = result["objects"]
        return CatalogRpcResponse(
            id=request.id,
            result={
                "manifest_path": result["manifest_path"],
                "catalog_sha256": catalog["sha256"],
                "schema_version": catalog["schema_version"],
                "commit_seq": catalog["commit_seq"],
                "object_count": len(objects),
                "object_set_sha256": result["object_set_sha256"],
            },
        )

    async def _run_read_store(self, operation, *args, _read_deadline: ReadDeadline | None = None, **kwargs):
        if self._read_executor is None:
            raise CatalogDaemonError("catalog read executor is not ready")
        return await self._run_bounded_read_store(
            self._read_executor,
            "_read_depth",
            self._read_max_depth,
            operation,
            *args,
            _read_deadline=_read_deadline,
            **kwargs,
        )

    async def _run_control_read_store(self, operation, *args, **kwargs):
        if self._control_read_executor is None:
            raise CatalogDaemonError("catalog control read executor is not ready")
        return await self._run_bounded_read_store(
            self._control_read_executor,
            "_control_read_depth",
            CATALOG_CONTROL_READ_MAX_DEPTH,
            operation,
            *args,
            **kwargs,
        )

    async def _run_bounded_read_store(
        self,
        executor,
        depth_attribute,
        max_depth,
        operation,
        *args,
        _read_deadline: ReadDeadline | None = None,
        **kwargs,
    ):
        if getattr(self, depth_attribute) >= max_depth:
            raise CatalogReaderBusy("catalog read lane is full")
        deadline = _read_deadline if _read_deadline is not None else ReadDeadline(_REQUEST_DEADLINE_NS.get())

        def run():
            # The executor's queue is FIFO; a read that waited past every
            # caller's deadline is dropped here instead of run for nobody.
            if deadline.trip_if_expired():
                raise CatalogReadExpired("catalog read expired while queued")
            with bound_read_deadline(deadline):
                try:
                    return operation(*args, **kwargs)
                except sqlalchemy_exc.OperationalError as exc:
                    if deadline.tripped and "interrupted" in str(exc.orig):
                        raise CatalogReadExpired("catalog read interrupted at its deadline") from exc
                    raise

        loop = asyncio.get_running_loop()
        setattr(self, depth_attribute, getattr(self, depth_attribute) + 1)
        try:
            future = loop.run_in_executor(executor, contextvars.copy_context().run, run)
        except BaseException:
            setattr(self, depth_attribute, getattr(self, depth_attribute) - 1)
            raise

        # Shielding prevents caller cancellation from cancelling the asyncio
        # wrapper while its SQLite thread keeps running. The slot is released
        # only when that underlying work actually ends.
        future.add_done_callback(lambda completed: self._release_read_slot(depth_attribute, completed))
        return await asyncio.shield(future)

    def _release_read_slot(self, depth_attribute: str, _future: asyncio.Future) -> None:
        setattr(self, depth_attribute, max(0, getattr(self, depth_attribute) - 1))

    async def _coalesced_timeline_read(self, params: dict[str, object]) -> dict:
        """Share one in-flight snapshot across identical timeline readers.

        Concurrent copies of this disk-heavy query make every copy slower on
        the large dogfood catalog. Browser retries and SSE reconnects then turn
        one slow read into a self-sustaining timeout wave. Sharing only the
        in-flight task removes that amplification without caching a stale
        catalog snapshot.
        """

        assert self._store is not None
        key = tuple(sorted(params.items()))
        entry = self._timeline_reads.get(key)
        # A read already cut at its deadline (or finished) is not joined: a
        # late caller starts its own instead of inheriting the cut.
        if entry is not None and (entry[0].done() or not entry[1].extend(_REQUEST_DEADLINE_NS.get())):
            entry = None
        if entry is None:
            deadline = ReadDeadline(_REQUEST_DEADLINE_NS.get())
            task = asyncio.create_task(
                self._run_read_store(self._store.list_session_timeline, _read_deadline=deadline, **params),
                name="catalogd-timeline-read",
            )
            self._timeline_reads[key] = (task, deadline)

            def forget(completed: asyncio.Task[dict]) -> None:
                current = self._timeline_reads.get(key)
                if current is not None and current[0] is completed:
                    self._timeline_reads.pop(key, None)

            task.add_done_callback(forget)
        else:
            # The join above extended the shared deadline to this caller's.
            task = entry[0]
        return await asyncio.shield(task)

    async def _coalesced_session_detail_read(self, label: str, operation, *args, **kwargs) -> dict:
        """Share identical in-flight detail snapshots without caching them.

        The browser can request the workspace and events projection together.
        Both routes need the same session, storage, render, and sometimes raw
        manifests. Running every copy independently fills the intentionally
        queue-free interactive lane; sharing only work already in progress
        preserves fresh snapshots while preventing duplicate disk reads.
        """

        key = (label, args, tuple(sorted(kwargs.items())))
        entry = self._session_detail_reads.get(key)
        # A read already cut at its deadline (or finished) is not joined: a
        # late caller starts its own instead of inheriting the cut.
        if entry is not None and (entry[0].done() or not entry[1].extend(_REQUEST_DEADLINE_NS.get())):
            entry = None
        if entry is None:
            deadline = ReadDeadline(_REQUEST_DEADLINE_NS.get())
            task = asyncio.create_task(
                self._run_read_store(operation, *args, _read_deadline=deadline, **kwargs),
                name=f"catalogd-{label}-read",
            )
            self._session_detail_reads[key] = (task, deadline)

            def forget(completed: asyncio.Task[dict]) -> None:
                current = self._session_detail_reads.get(key)
                if current is not None and current[0] is completed:
                    self._session_detail_reads.pop(key, None)

            task.add_done_callback(forget)
        else:
            # The join above extended the shared deadline to this caller's.
            task = entry[0]
        return await asyncio.shield(task)

    async def _run_projector_read_store(self, operation, *args, **kwargs):
        if self._projector_read_executor is None:
            raise CatalogDaemonError("catalog projector read executor is not ready")
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(self._projector_read_executor, lambda: operation(*args, **kwargs))

    async def _reclaim_wal(self) -> None:
        """Give the WAL file's disk space back once it has outgrown its use.

        Idle writer: TRUNCATE on the maintenance thread. A busy writer (a first
        import keeps it busy for minutes): PASSIVE checkpoints copy frames but
        the log can only restart when a write begins with every frame copied
        and no reader on the WAL, which a continuous import never allows, so
        the catalog WAL reached 1.9 GB beside a 120 MB catalog on the canary
        (2026-12-08). Then TRUNCATE takes the writer's own turn, so it never
        contends for the write lock, and waits for readers only briefly. A
        `busy` result is an ordinary "not now", not a failure.
        """

        wal_path = self.database_path.with_name(self.database_path.name + "-wal")
        try:
            wal_bytes = wal_path.stat().st_size
        except OSError:
            return
        if wal_bytes < self._wal_reclaim_bytes:
            return
        try:
            if self._writer_stats.depth > 0:
                result = await self._run_maintenance_write(
                    self._store.checkpoint_truncate, busy_timeout_ms=CATALOG_WAL_RECLAIM_BUSY_TIMEOUT_MS
                )
                if result is None:
                    return
            else:
                result = await self._run_maintenance(self._store.checkpoint_truncate)
        except Exception:
            logger.exception("catalogd WAL reclaim failed")
            return
        if not result.get("busy"):
            logger.info("catalogd reclaimed WAL file from %d bytes", wal_bytes)

    def _open_writer_admission(self) -> dict:
        snapshot = self._writer_stats.open_admission()
        self._writer_admission_opened.set()
        return snapshot

    def _close_writer_admission(self) -> dict:
        self._writer_admission_opened.clear()
        return self._writer_stats.close_admission()

    async def _run_maintenance(self, operation, *args, **kwargs):
        if self._maintenance_executor is None:
            raise CatalogDaemonError("catalog maintenance executor is not ready")
        loop = asyncio.get_running_loop()
        label = f"maintenance:{getattr(operation, '__name__', 'unknown')}"

        def run():
            before = thread_write_chars()
            try:
                return operation(*args, **kwargs)
            finally:
                after = thread_write_chars()
                if before is not None and after is not None:
                    self._writer_stats.record_write_chars(label, after - before)

        return await loop.run_in_executor(self._maintenance_executor, run)

    async def _run_repair_scan(self, operation, *args, **kwargs):
        if self._repair_executor is None:
            raise CatalogDaemonError("catalog repair executor is not ready")
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(self._repair_executor, lambda: operation(*args, **kwargs))

    async def _repair_projector_states(self) -> None:
        """Repair the projector ledger once the socket is published.

        Startup held readiness for this: 2.1 s of scans under the write lock on
        a 39,300-session catalog. No served read needs it first -- coverage
        reports whatever the ledger says, and the derived workers claim a
        raised target whenever it lands -- so the scans run on a read snapshot
        off the writer thread, and the writer only re-checks and writes the
        rows they found. A failure waits for the next start, as a steady-state
        drift always has.

        On a cutover the scan also waits for writer admission to open. Its
        writes already had to (see _run_startup_write), and run earlier the
        scan (2.5 s of Python on a 41,672-session catalog) held this process's
        GIL while the deployer's readiness and served-read probe waited on
        catalog reads.
        """

        assert self._store is not None
        repair_started = time.perf_counter()
        try:
            await self._writer_admission_opened.wait()
            stage_started = time.perf_counter()
            plan = await self._run_repair_scan(self._store.scan_projector_repairs)
            scan_ms = (time.perf_counter() - stage_started) * 1000.0
            write_started = time.perf_counter()
            ensured = await self._run_startup_write(self._store.ensure_known_projector_states, plan)
            write_ms = (time.perf_counter() - write_started) * 1000.0
            _log_startup_stage(
                "ensure_projector_states",
                stage_started,
                scan_ms=f"{scan_ms:.2f}",
                write_ms=f"{write_ms:.2f}",
                **ensured,
            )
            await self._refresh_planner_statistics()
            _log_startup_stage("deferred_projector_repair", repair_started)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("catalogd deferred projector repair failed")

    async def _refresh_planner_statistics(self) -> None:
        """ANALYZE the tables whose statistics are due, one index per short write.

        Statistics describe table shape, which a restart does not change.
        Refreshing every table on every start held the single writer up to
        146 s per table on david010 during a night of 18 restarts
        (2026-11-16/17), so only tables whose last refresh is old run. Each
        index is read whole on a read snapshot first, then analyzed in its own
        derived-lane transaction, so a live write waits behind at most one
        cached count (warm_statistics_target).
        """

        assert self._store is not None
        stage_started = time.perf_counter()
        tables = await asyncio.to_thread(self._store.planner_statistics_tables)
        refreshed = await asyncio.to_thread(self._store.planner_statistics_refreshed)
        unanalyzed = await asyncio.to_thread(self._store.tables_with_unanalyzed_indexes)
        now = datetime.now(UTC)
        due = [
            table
            for table in tables
            if table in unanalyzed or table not in refreshed or now - refreshed[table] >= _PLANNER_STATISTICS_MAX_AGE
        ]
        slowest_ms = 0.0
        for table in due:
            table_started = time.perf_counter()
            for target in await asyncio.to_thread(self._store.statistics_targets, table):
                await asyncio.to_thread(self._store.warm_statistics_target, table, target)
                await self._run_startup_write(self._store.analyze_statistics_target, target)
            await self._run_startup_write(self._store.stamp_table_statistics, table)
            table_ms = (time.perf_counter() - table_started) * 1000.0
            slowest_ms = max(slowest_ms, table_ms)
            if table_ms >= _PLANNER_STATISTICS_SLOW_TABLE_MS:
                # Wall time, reads included; the writer-held line names only
                # the operation, this names the table.
                logger.warning("catalogd statistics refresh slow table=%s elapsed_ms=%.0f", table, table_ms)
        _log_startup_stage(
            "refresh_planner_statistics",
            stage_started,
            tables=len(due),
            skipped_recent=len(tables) - len(due),
            slowest_table_ms=f"{slowest_ms:.0f}",
        )

    async def _run_startup_write(self, operation, *args, **kwargs):
        # A pending deployment records its activation only on a closed, idle
        # writer, and a drain waits for in-flight writes, so the repair writes
        # only while admission is open: at runtime reopen on a cutover, at once
        # on a plain restart. A full queue is load to wait out, not a reason to
        # leave the ledger behind.
        #
        # Derived lane: startup repair and statistics can be recomputed and
        # never outrank a heartbeat or an ingest. On the primary lane they
        # queued ahead of live writes after every restart (2026-11-16/17).
        while True:
            try:
                return await self._run_store(operation, *args, lane=DERIVED, **kwargs)
            except CatalogWriterClosed:
                await asyncio.sleep(0.25)
            except CatalogWriterBusy:
                await asyncio.sleep(0.05)

    async def _run_maintenance_write(self, operation, *args, **kwargs):
        """A periodic write that yields to a busy queue instead of failing the tick.

        Derived lane: retention and expiry are housekeeping. Primary work
        (heartbeats, runtime events, ingest) runs first, so a maintenance pass
        can delay a live write by at most the one transaction already running.
        """
        try:
            return await self._run_store(operation, *args, lane=DERIVED, **kwargs)
        except (CatalogWriterBusy, CatalogWriterClosed):
            return None

    async def _wal_trim_loop(self) -> None:
        """Checkpoint the WAL in small steps between the slow maintenance ticks.

        autocheckpoint is off, so the 30 s maintenance tick used to flush the
        whole WAL at once: 5,000 frames (20 MB) of page writes plus an fsync.
        On a contended disk (the CI guest, cube's shared btrfs) that single
        checkpoint ran 1.7 to 7 s and the hot runtime write that overlapped it
        blew its 2 s catalog deadline. A PASSIVE checkpoint every few seconds
        moves a fifth of that each time, so no one fsync has much to flush.
        """

        assert self._store is not None
        interval = min(5.0, self._checkpoint_interval_seconds)
        while True:
            await asyncio.sleep(interval)
            try:
                await self._run_maintenance(self._store.checkpoint_passive)
                await self._reclaim_wal()
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.debug("catalogd WAL trim skipped", exc_info=True)

    async def _checkpoint_loop(self) -> None:
        assert self._store is not None
        while True:
            await asyncio.sleep(self._checkpoint_interval_seconds)
            try:
                # Only the checkpoint leaves the writer. `expire_due_interactions`
                # and `reap_stale_control_operations` take BEGIN IMMEDIATE, so
                # moving them would trade a queue we control for SQLite's write
                # lock and a busy_timeout we do not.
                # Time the checkpoint itself, on the worker thread: a timer
                # around the await also counted the queue wait.
                def timed_checkpoint() -> tuple[dict, float]:
                    started_at = time.perf_counter()
                    result = self._store.checkpoint_passive()
                    return result, (time.perf_counter() - started_at) * 1000.0

                checkpoint, elapsed_ms = await self._run_maintenance(timed_checkpoint)
                # The result used to be discarded, which made checkpoint
                # starvation and cost unobservable: a PASSIVE checkpoint yields
                # to readers, so `busy=1` with zero frames reclaimed is the
                # signature of a WAL that will grow without bound.
                if checkpoint.get("busy") or elapsed_ms >= self._writer_slow_ms:
                    logger.warning(
                        "catalogd checkpoint busy=%s log_frames=%s checkpointed=%s elapsed=%.0fms",
                        checkpoint.get("busy"),
                        checkpoint.get("log_frames"),
                        checkpoint.get("checkpointed_frames"),
                        elapsed_ms,
                    )
                else:
                    logger.debug(
                        "catalogd checkpoint log_frames=%s checkpointed=%s elapsed=%.0fms",
                        checkpoint.get("log_frames"),
                        checkpoint.get("checkpointed_frames"),
                        elapsed_ms,
                    )
                await self._reclaim_wal()
                # Attribution, not narration: one line naming who has been
                # holding the writer and how long callers waited for it. Without
                # this the tail is only ever a number nobody can act on.
                stats = self._writer_stats.snapshot()
                if stats["labels"]:
                    worst = max(stats["labels"].items(), key=lambda item: item[1]["exec_ms"]["p99"])
                    logger.info(
                        "catalogd writer depth=%d peak=%d rejected=%d expired=%d slowest=%s exec_p99=%.0fms queue_wait_p99=%.0fms",
                        stats["depth"],
                        stats["peak_depth"],
                        stats["rejected_busy"],
                        stats["expired_before_execution"],
                        worst[0],
                        worst[1]["exec_ms"]["p99"],
                        worst[1]["queue_wait_ms"]["p99"],
                    )
                # Deadline cleanup is catalog maintenance, not a side effect
                # of interactive reads. This yields one canonical terminal
                # fact without turning each timeline poll into a global write.
                # Each step is skipped, not fatal, when the writer is busy: a
                # full queue is the reason these are worth skipping, and the
                # next tick retries them.
                await self._run_maintenance_write(self._store.expire_due_interactions, now=datetime.now(UTC))
                # Same ownership rule as interactions: live control rows live in
                # catalogd, so lease expiry must run here, not via the API's
                # unconfigured live WriteSerializer.
                await self._run_maintenance_write(self._store.reap_stale_control_operations, now=datetime.now(UTC))
                # Heartbeat retention lives here, not in the heartbeat transaction.
                # A backlog (first run after the delete moved out) drains in bounded
                # batches so no single hold exceeds one batch.
                for _ in range(_HEARTBEAT_PRUNE_MAX_BATCHES):
                    pruned = await self._run_maintenance_write(self._store.prune_heartbeat_stamps)
                    if pruned is None or not pruned["backlog"]:
                        break
                    await asyncio.sleep(0)
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.exception("catalogd passive checkpoint failed")

    @staticmethod
    def _error(
        request: CatalogRpcRequest,
        code: str,
        message: str,
        *,
        retryable: bool = False,
        retry_after_ms: int | None = None,
        details: dict | None = None,
    ) -> CatalogRpcResponse:
        return CatalogRpcResponse(
            id=request.id,
            error=CatalogRpcError(
                code=code,
                message=message,
                retryable=retryable,
                retry_after_ms=(retry_after_ms if retry_after_ms is not None else 0) if retryable else None,
                details=details or {},
            ),
        )


def _warm_cutover_read_imports() -> None:
    try:
        import zerg.services.live_session_inputs  # noqa: F401
    except Exception:
        logger.exception("catalogd import warm-up failed")


def _log_startup_stage(stage: str, started: float, **dimensions) -> None:
    suffix = " ".join(f"{key}={value}" for key, value in sorted(dimensions.items()))
    logger.info(
        "catalogd startup stage=%s elapsed_ms=%.2f%s",
        stage,
        (time.perf_counter() - started) * 1000.0,
        f" {suffix}" if suffix else "",
    )
