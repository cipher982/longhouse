"""Persistent, lane-isolated process pools for immutable raw-object I/O."""

from __future__ import annotations

import asyncio
import logging
import multiprocessing
import multiprocessing.context
import os
from collections.abc import AsyncIterator
from collections.abc import Callable
from concurrent.futures import ProcessPoolExecutor
from concurrent.futures import ThreadPoolExecutor
from concurrent.futures.process import BrokenProcessPool
from contextlib import asynccontextmanager
from multiprocessing.connection import wait as wait_for_process_exit
from pathlib import Path
from time import monotonic
from typing import Any

from zerg.config import get_settings
from zerg.storage_v2.media_objects import DecodedMediaObject
from zerg.storage_v2.media_objects import MediaObjectSpec
from zerg.storage_v2.media_objects import SealedMediaObject
from zerg.storage_v2.media_objects import read_media_object
from zerg.storage_v2.media_objects import seal_media_object
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreCorruptError
from zerg.storage_v2.object_store import ObjectStoreValidationError
from zerg.storage_v2.raw_objects import MAX_COMPRESSED_BYTES
from zerg.storage_v2.raw_objects import DecodedRawObject
from zerg.storage_v2.raw_objects import RawObjectCorruptError
from zerg.storage_v2.raw_objects import RawObjectError
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import SealedRawObject
from zerg.storage_v2.raw_objects import read_raw_object_from_store
from zerg.storage_v2.raw_objects import seal_raw_object

# Write-lane queue deadlines. A live write fails fast: its lane has reserved
# capacity and a client must see a stalled live tip quickly. A repair (history
# import) write instead waits for a slot up to the Retry-After the host answers
# `storage_lane_busy` with (5 s), because a rejection pauses all of the Machine
# Agent's archive work for that long; queueing is never slower for it, and slot
# counts still bound memory and worker occupancy.
LIVE_WRITE_QUEUE_DEADLINE_SECONDS = 0.25
REPAIR_WRITE_QUEUE_DEADLINE_SECONDS = 5.0
# A lane whose worker is not running yet (lazy start, or reaped after
# LONGHOUSE_OBJECT_WORKER_IDLE_SECONDS) spends its first write spawning one
# while that write holds a slot: about 1.4 s on a quiet hosted tenant, 2.5 s on
# the canary, and 7-8 s per request on the loaded canary of 2026-12-09 18:26.
# Failing the live writes queued behind it after 0.25 s answered each with a
# 5 s Retry-After (2026-12-08: 4 of 6 bench live probes on every run). So until
# the lane's worker has answered once, a live write waits for it: 10 s covers
# the loaded spawn with margin, and waiting is never slower than a refusal,
# which costs the 5 s Retry-After plus the same wait again. A warm, full live
# lane still fails fast.
LIVE_COLD_START_QUEUE_DEADLINE_SECONDS = 10.0
# The writes that queued during the spawn still have to pass the lane's later
# queues (parse, seal admission) after the worker answers, so the lane stays
# warming this long after its first answer. Ending it at the answer refused
# 4 of 6 bench live probes on the canary (2026-12-09 22:49, Release 48419596435).
WORKER_WARMUP_SECONDS = 5.0


def write_queue_deadline(lane: str, requested: float | None = None, owner: "_OwnedProcessPool | None" = None) -> float:
    if requested is not None:
        return requested
    if lane == "repair":
        return REPAIR_WRITE_QUEUE_DEADLINE_SECONDS
    if owner is not None and owner.warming():
        return LIVE_COLD_START_QUEUE_DEADLINE_SECONDS
    return LIVE_WRITE_QUEUE_DEADLINE_SECONDS


class RawObjectWorkerError(RuntimeError):
    pass


class RawObjectWorkerBusy(RawObjectWorkerError):
    pass


def storage_v2_root() -> Path:
    override = os.getenv("LONGHOUSE_STORAGE_V2_ROOT")
    if override:
        return Path(override).expanduser()
    return get_settings().data_dir / "objects-v2"


def _env_non_negative_float(name: str, default: float) -> float:
    raw = os.getenv(name, "").strip()
    try:
        value = float(raw) if raw else default
    except ValueError:
        value = default
    return max(0.0, value)


def _env_bool(name: str, default: bool) -> bool:
    raw = os.getenv(name, "").strip().lower()
    if not raw:
        return default
    if raw in {"1", "true", "yes", "on"}:
        return True
    if raw in {"0", "false", "no", "off"}:
        return False
    return default


def _env_positive_int(name: str, default: int) -> int:
    raw = os.getenv(name, "").strip()
    try:
        value = int(raw) if raw else default
    except ValueError:
        value = default
    return max(1, value)


def _seal_in_worker(root: str, spec: RawObjectSpec) -> SealedRawObject:
    return seal_raw_object(Path(root), spec)


def _parse_envelope_in_worker(payload: dict[str, Any], tenant_id: str, machine_id: str, lane: str) -> tuple[RawObjectSpec, dict[str, Any]]:
    from zerg.services.shape_canary import observe_records
    from zerg.storage_v2.envelope_wire import parse_envelope

    spec, parsed = parse_envelope(payload, tenant_id=tenant_id, machine_id=machine_id, lane=lane)
    # Shape names only; see zerg/services/shape_canary.py. Never fails ingest.
    try:
        parsed["shape_canary"] = observe_records(spec.provider, spec.range_kind, spec.records)
    except Exception:  # noqa: BLE001
        parsed["shape_canary"] = None
    return spec, parsed


def _read_in_worker(root: str, object_path: str, expected_object_hash: str, tenant_id: str) -> DecodedRawObject:
    return read_raw_object_from_store(
        FilesystemImmutableObjectStore(Path(root), tenant_id=tenant_id),
        object_path,
        expected_object_hash=expected_object_hash,
        expected_tenant_id=tenant_id,
    )


def _read_many_in_worker(root: str, items: tuple[tuple[str, str, str], ...]) -> list[DecodedRawObject | RawObjectError]:
    """Read several raw objects in one round trip; each failure stays with its item."""

    results: list[DecodedRawObject | RawObjectError] = []
    for object_path, expected_object_hash, tenant_id in items:
        try:
            results.append(_read_in_worker(root, object_path, expected_object_hash, tenant_id))
        except RawObjectError as exc:
            results.append(exc)
    return results


def _read_compressed_in_worker(root: str, object_path: str, expected_object_hash: str, tenant_id: str) -> bytes:
    """Return the verified stored bytes of one raw object without decoding it.

    Replication moves objects verbatim. Decoding them into records here would
    cross the process boundary with the whole payload and allocate it a second
    time in the app process, which is what the fetch path exists to avoid.
    """

    store = FilesystemImmutableObjectStore(Path(root), tenant_id=tenant_id)
    try:
        return store.read_verified(
            tenant_id=tenant_id,
            key=object_path,
            sha256=expected_object_hash,
            max_bytes=MAX_COMPRESSED_BYTES,
        )
    except ObjectStoreValidationError as exc:
        raise RawObjectCorruptError(str(exc)) from exc
    except ObjectStoreCorruptError as exc:
        raise RawObjectCorruptError(str(exc)) from exc


def _seal_media_in_worker(root: str, spec: MediaObjectSpec) -> SealedMediaObject:
    return seal_media_object(Path(root), spec)


def _read_media_in_worker(root: str, object_path: str, expected_media_hash: str) -> DecodedMediaObject:
    return read_media_object(Path(root), object_path, expected_media_hash=expected_media_hash)


def _worker_ping() -> int:
    return os.getpid()


_WORKER_TERMINATION_TIMEOUT_SECONDS = 1.0
_WORKER_CLOSE_TIMEOUT_SECONDS = 3.0
logger = logging.getLogger(__name__)


def _configure_worker_logging() -> None:
    """Workers start with bare logging; give them serve's format and level."""
    from zerg.logging_config import configure_logging

    configure_logging(os.getenv("LOG_LEVEL", "INFO"))


# Modules every object worker runs code from. The fork server imports them
# once; each worker is then a fork of it with them already loaded.
WORKER_PRELOAD_MODULES = (
    "zerg.logging_config",
    "zerg.services.raw_object_workers",
    "zerg.services.render_object_workers",
    "zerg.services.shape_canary",
    "zerg.storage_v2.envelope_wire",
)
_worker_context: multiprocessing.context.BaseContext | None = None


def worker_context() -> multiprocessing.context.BaseContext:
    """The multiprocessing context object workers start from: a fork server.

    Workers used to be spawned. A spawned child is a fresh interpreter that
    re-imports serve's main module (``zerg.cli.main``) and the worker modules
    before it can answer: 1.6-2 s of CPU each on david010. Boot started six at
    once, 4-5 cores for 2 s inside the tenant's 6-CPU limit, while catalogd and
    searchd were starting and clients reconnecting; every idle reap paid it
    again on the next write. A fork server is one clean single-threaded
    interpreter, started on first use, that imports the worker modules once
    and forks each worker from itself: a few milliseconds per worker, and none
    of serve's threads or sockets reach a child, which is what spawn was for.
    """

    global _worker_context
    if _worker_context is None:
        context = multiprocessing.get_context("forkserver")
        context.set_forkserver_preload(list(WORKER_PRELOAD_MODULES))
        _worker_context = context
    return _worker_context


def _executor_processes(executor: ProcessPoolExecutor) -> tuple[tuple[int, multiprocessing.Process], ...]:
    """Capture only the child identities owned by this executor generation."""

    processes = getattr(executor, "_processes", None) or {}
    return tuple((int(pid), process) for pid, process in tuple(processes.items()) if process.pid == pid)


def _terminate_owned_executor(
    executor: ProcessPoolExecutor,
    processes: tuple[tuple[int, multiprocessing.Process], ...],
) -> bool:
    """Prove child exit before entering the executor's shutdown lock."""

    pending = {process.sentinel for _, process in processes}
    for _, process in processes:
        try:
            process.kill()
        except (AssertionError, OSError):
            pass

    deadline = monotonic() + _WORKER_TERMINATION_TIMEOUT_SECONDS
    while pending:
        exited = wait_for_process_exit(pending, timeout=max(0.0, deadline - monotonic()))
        if not exited:
            return False
        pending.difference_update(exited)

    # The manager can hold this lock while joining children. Calling shutdown
    # before killing a stopped child would deadlock a subsequent cleanup attempt.
    executor.shutdown(wait=False, cancel_futures=True)
    return True


def _future_completed_normally(future: asyncio.Future[Any]) -> bool:
    if not future.done() or future.cancelled():
        return False
    try:
        error = future.exception()
    except BaseException:
        return False
    return not isinstance(error, BrokenProcessPool)


class _OwnedProcessPool:
    """Own one executor generation and prove retired children are gone."""

    def __init__(self, workers: int) -> None:
        self.workers = workers
        self.executor = self._new_executor()
        self.retired: dict[ProcessPoolExecutor, tuple[tuple[int, multiprocessing.Process], ...]] = {}
        self._replace_lock = asyncio.Lock()
        self._cleanup_tasks: dict[ProcessPoolExecutor, asyncio.Task[bool]] = {}
        self._deferred_slots: dict[ProcessPoolExecutor, list[asyncio.Semaphore]] = {}
        # One dispatcher thread per pool: a wedged submit must not delay the
        # other lanes, and it must never be the event-loop thread (see submit).
        self._dispatcher = ThreadPoolExecutor(max_workers=1, thread_name_prefix="object-worker-submit")
        self._active_calls = 0
        self._last_used_monotonic = monotonic()
        # When the current executor generation's worker first answered a call
        # (None: not yet, so a call waits on its spawn, not on work).
        self._generation_answered_at: float | None = None
        self._closed = False

    def _new_executor(self) -> ProcessPoolExecutor:
        return ProcessPoolExecutor(
            max_workers=self.workers,
            mp_context=worker_context(),
            initializer=_configure_worker_logging,
        )

    def submit(self, executor: ProcessPoolExecutor, fn: Callable[..., Any], *args: Any) -> asyncio.Future[Any]:
        """Run ``fn(*args)`` on ``executor`` without blocking the event loop.

        ``ProcessPoolExecutor.submit`` takes the executor's shutdown lock, and
        when one child dies the stdlib's manager thread holds that same lock
        while it joins the survivors. A survivor that ignores SIGTERM (stopped,
        or stuck in uninterruptible I/O) keeps the lock, so a submit on the
        loop thread would stop every route on the host, and the SIGKILL in
        ``retire`` that frees the survivor runs on that same loop. The submit
        therefore runs on this pool's dispatcher thread. The returned future
        covers submit and result, so a caller's operation deadline bounds a
        wedged submit too; the caller abandons it like any stalled operation
        and ``retire`` kills the children, which releases the lock.
        """

        self._active_calls += 1
        self._last_used_monotonic = monotonic()
        return asyncio.ensure_future(self._submit_and_wait(executor, fn, args))

    def warming(self) -> bool:
        """True until WORKER_WARMUP_SECONDS after the current generation's worker first answered.

        Counted from the answer, not the first call: a fixed 5 s from the first
        call ran out during the loaded canary's 7-8 s spawns.
        """

        answered = self._generation_answered_at
        return answered is None or monotonic() - answered < WORKER_WARMUP_SECONDS

    def _replace_executor(self) -> None:
        self.executor = self._new_executor()
        self._generation_answered_at = None

    async def _submit_and_wait(self, executor: ProcessPoolExecutor, fn: Callable[..., Any], args: tuple[Any, ...]) -> Any:
        try:
            try:
                submitted = await asyncio.get_running_loop().run_in_executor(self._dispatcher, executor.submit, fn, *args)
            except BrokenProcessPool:
                raise
            except RuntimeError as exc:
                # Either another operation's cleanup already retired this
                # generation between the caller choosing it and the dispatcher
                # reaching it, or the pool is closed. Both read as a broken pool:
                # the caller retries on the current generation or fails typed.
                raise BrokenProcessPool(str(exc)) from exc
            try:
                result = await asyncio.wrap_future(submitted)
            except (BrokenProcessPool, asyncio.CancelledError):
                raise
            except BaseException:
                # The function failed in a running worker: it is up.
                self._mark_answered(executor)
                raise
            self._mark_answered(executor)
            return result
        finally:
            self._active_calls = max(0, self._active_calls - 1)
            self._last_used_monotonic = monotonic()

    def _mark_answered(self, executor: ProcessPoolExecutor) -> None:
        if executor is self.executor and self._generation_answered_at is None:
            self._generation_answered_at = monotonic()

    async def reap_if_idle(self, idle_timeout_seconds: float) -> bool:
        """Retire live worker children after ``idle_timeout_seconds`` of inactivity.

        Swaps in a fresh unstarted ``ProcessPoolExecutor`` (0 OS child processes)
        before tearing down the idle children so concurrent callers immediately
        land on the fresh generation.
        """
        if self._closed or idle_timeout_seconds <= 0:
            return False
        async with self._replace_lock:
            if self._closed or self._active_calls > 0:
                return False
            executor = self.executor
            if executor in self.retired:
                return False
            processes = _executor_processes(executor)
            if not processes:
                return False
            if monotonic() - self._last_used_monotonic < idle_timeout_seconds:
                return False
            self._replace_executor()
            self.retired[executor] = processes
        return await self.retire(executor)

    def live_worker_count(self) -> int:
        return len(_executor_processes(self.executor))

    def defer_slot(self, executor: ProcessPoolExecutor, slots: asyncio.Semaphore) -> None:
        """Retain child identities and the permit before any cancellable await.

        A deadline that fires while the dispatcher thread is still inside the
        submit that spawns this generation's first child can snapshot before
        that child exists. The stdlib's own broken-pool terminate reaps it once
        the known children are dead, so retire may report success a moment
        before that one child is gone.
        """

        if executor not in self.retired:
            self.retired[executor] = _executor_processes(executor)
        self._deferred_slots.setdefault(executor, []).append(slots)

    async def _cleanup(
        self,
        executor: ProcessPoolExecutor,
        processes: tuple[tuple[int, multiprocessing.Process], ...],
    ) -> bool:
        try:
            return await asyncio.to_thread(_terminate_owned_executor, executor, processes)
        except Exception:
            logger.exception("owned worker cleanup raised; retaining retired generation")
            return False

    async def retire(self, executor: ProcessPoolExecutor) -> bool:
        async with self._replace_lock:
            if executor not in self.retired:
                if self.executor is not executor:
                    return True
                self.retired[executor] = _executor_processes(executor)
            cleanup = self._cleanup_tasks.get(executor)
            if cleanup is None or cleanup.cancelled() or (cleanup.done() and not cleanup.result()):
                cleanup = asyncio.create_task(
                    self._cleanup(executor, self.retired[executor]),
                    name="terminate-owned-worker-pool",
                )
                self._cleanup_tasks[executor] = cleanup

        # Cancellation leaves both the physical work and its permits owned.
        # The next operation or close finishes this same generation's cleanup.
        succeeded = await asyncio.shield(cleanup)
        async with self._replace_lock:
            if succeeded:
                if executor in self.retired:
                    if self.executor is executor and not self._closed:
                        self._replace_executor()
                    self.retired.pop(executor)
                if self._cleanup_tasks.get(executor) is cleanup:
                    self._cleanup_tasks.pop(executor)
                for slots in self._deferred_slots.pop(executor, []):
                    slots.release()
            elif self._cleanup_tasks.get(executor) is cleanup:
                self._cleanup_tasks.pop(executor)
        if not succeeded:
            logger.warning("owned worker cleanup did not prove child exit; generation remains unavailable")
        return succeeded

    async def recover(self) -> bool:
        async with self._replace_lock:
            executors = tuple(self.retired)
        for executor in executors:
            if not await self.retire(executor):
                return False
        return True

    async def close(self) -> None:
        self._closed = True
        executors = {self.executor, *self.retired}
        try:
            results = await asyncio.wait_for(
                asyncio.gather(*(self.retire(executor) for executor in executors)),
                timeout=_WORKER_CLOSE_TIMEOUT_SECONDS,
            )
        except TimeoutError as exc:
            raise RuntimeError("owned worker cleanup exceeded its deadline") from exc
        finally:
            # Never wait: a submit wedged on a child that could not be stopped
            # would hold the join. The thread ends when that submit returns.
            self._dispatcher.shutdown(wait=False)
        if not all(results):
            raise RuntimeError("owned worker processes could not be stopped")


class RawObjectWorkerPool:
    """Bounded persistent workers with capacity reserved for live ingest."""

    def __init__(
        self,
        root: Path,
        *,
        live_workers: int = 1,
        repair_workers: int = 1,
        user_read_workers: int = 1,
        queue_multiplier: int = 2,
        lazy_start: bool = False,
        idle_timeout_seconds: float | None = None,
    ) -> None:
        if live_workers < 1 or repair_workers < 1 or user_read_workers < 1 or queue_multiplier < 1:
            raise ValueError("raw worker counts and queue multiplier must be positive")
        self.root = root.expanduser().resolve()
        self.live_workers = live_workers
        self.repair_workers = repair_workers
        self.user_read_workers = user_read_workers
        self.lazy_start = lazy_start
        self.idle_timeout_seconds = idle_timeout_seconds if (idle_timeout_seconds or 0.0) > 0.0 else None
        self._live_slots = asyncio.Semaphore(live_workers * queue_multiplier)
        self._repair_slots = asyncio.Semaphore(repair_workers * queue_multiplier)
        self._user_read_slots = asyncio.Semaphore(user_read_workers * queue_multiplier)
        self._live_admission_slots = asyncio.Semaphore(live_workers * queue_multiplier)
        self._repair_admission_slots = asyncio.Semaphore(repair_workers * queue_multiplier)
        self._live_pool = _OwnedProcessPool(live_workers)
        self._repair_pool = _OwnedProcessPool(repair_workers)
        self._user_read_pool = _OwnedProcessPool(user_read_workers)
        self._slot_drainers: set[asyncio.Task[None]] = set()
        self._user_reads: dict[tuple[str, str, str, str, float, float], asyncio.Task[DecodedRawObject]] = {}
        self._reaper_task: asyncio.Task[None] | None = None
        self._closed = False
        self._cleanup_complete = False

    def _pool_for_lane(self, lane: str) -> _OwnedProcessPool:
        if lane == "live":
            return self._live_pool
        if lane == "repair":
            return self._repair_pool
        if lane == "user":
            return self._user_read_pool
        raise ValueError("raw worker lane must be live, repair, or user")

    def _ensure_reaper(self) -> None:
        if self.idle_timeout_seconds is None or self._closed:
            return
        if self._reaper_task is not None and not self._reaper_task.done():
            return
        interval = min(15.0, max(0.05, self.idle_timeout_seconds / 2.0))

        async def _reap_loop() -> None:
            while not self._closed:
                await asyncio.sleep(interval)
                if self._closed or self.idle_timeout_seconds is None:
                    return
                for owner in (self._live_pool, self._repair_pool, self._user_read_pool):
                    try:
                        await owner.reap_if_idle(self.idle_timeout_seconds)
                    except asyncio.CancelledError:
                        raise
                    except Exception:
                        logger.exception("raw idle worker reap failed")

        self._reaper_task = asyncio.create_task(_reap_loop(), name="raw-object-worker-reaper")

    async def reap_idle_workers(self) -> int:
        if self.idle_timeout_seconds is None:
            return 0
        reaped = 0
        for owner in (self._live_pool, self._repair_pool, self._user_read_pool):
            if await owner.reap_if_idle(self.idle_timeout_seconds):
                reaped += 1
        return reaped

    async def start(self) -> None:
        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        self._ensure_reaper()
        if self.lazy_start:
            return
        await asyncio.gather(
            *(owner.submit(owner.executor, _worker_ping) for owner in (self._live_pool, self._repair_pool, self._user_read_pool))
        )

    async def _retire_broken_executor(
        self,
        lane: str,
        owner: _OwnedProcessPool,
        executor: ProcessPoolExecutor,
        slots: asyncio.Semaphore,
        *,
        queue_timeout_seconds: float,
    ) -> None:
        owner.defer_slot(executor, slots)
        if not await owner.retire(executor):
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} worker retry queue is full") from exc

    async def seal(
        self,
        spec: RawObjectSpec,
        *,
        lane: str,
        queue_timeout_seconds: float | None = None,
        operation_timeout_seconds: float = 10.0,
    ) -> SealedRawObject:
        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("raw worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        queue_timeout_seconds = write_queue_deadline(lane, queue_timeout_seconds, owner)
        if queue_timeout_seconds <= 0 or operation_timeout_seconds <= 0:
            raise ValueError("raw worker deadlines must be positive")
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} worker queue is full") from exc
        return await self._run_once_with_recovery(
            _seal_in_worker,
            (str(self.root), spec),
            what="object seal",
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            timeout_seconds=operation_timeout_seconds,
            slots=slots,
        )

    async def parse_envelope(
        self,
        payload: dict[str, Any],
        *,
        tenant_id: str,
        machine_id: str,
        lane: str,
        queue_timeout_seconds: float | None = None,
        operation_timeout_seconds: float = 10.0,
    ) -> tuple[RawObjectSpec, dict[str, Any]]:
        """Parse and verify an envelope in this lane's worker process.

        Parsing is about 14 ms of interpreter time per 1.7 MB envelope; on
        serve's event loop it competed with every request for one GIL. The
        result travels back pickled (about 1 ms). Contract errors raised by
        the parser (``ValueError``, ``PermissionError``) reach the caller
        unchanged.
        """

        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("raw worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        queue_timeout_seconds = write_queue_deadline(lane, queue_timeout_seconds, owner)
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} worker queue is full") from exc
        return await self._run_once_with_recovery(
            _parse_envelope_in_worker,
            (payload, tenant_id, machine_id, lane),
            what="envelope parse",
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            timeout_seconds=operation_timeout_seconds,
            slots=slots,
        )

    async def seal_media(
        self,
        spec: MediaObjectSpec,
        *,
        lane: str,
        queue_timeout_seconds: float | None = None,
        operation_timeout_seconds: float = 15.0,
    ) -> SealedMediaObject:
        """Seal media through the same bounded live/repair storage lanes."""

        if self._closed:
            raise RawObjectWorkerError("storage worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("media worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        queue_timeout_seconds = write_queue_deadline(lane, queue_timeout_seconds, owner)
        if queue_timeout_seconds <= 0 or operation_timeout_seconds <= 0:
            raise ValueError("media worker deadlines must be positive")
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"media {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"media {lane} worker queue is full") from exc
        release_slot = True
        try:
            for attempt in range(2):
                owner = self._pool_for_lane(lane)
                executor = owner.executor
                try:
                    future = owner.submit(
                        executor,
                        _seal_media_in_worker,
                        str(self.root),
                        spec,
                    )
                    async with asyncio.timeout(operation_timeout_seconds):
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        lane,
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RawObjectWorkerError(f"media {lane} worker pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RawObjectWorkerError(f"media {lane} object seal exceeded its deadline") from exc
                except asyncio.CancelledError:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise
            raise AssertionError("unreachable")
        finally:
            if release_slot:
                slots.release()

    @asynccontextmanager
    async def admission(
        self,
        lane: str,
        *,
        queue_timeout_seconds: float | None = None,
    ) -> AsyncIterator[None]:
        """Reserve bounded request capacity before JSON/base64 decoding."""

        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("raw worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        queue_timeout_seconds = write_queue_deadline(lane, queue_timeout_seconds, owner)
        if queue_timeout_seconds <= 0:
            raise ValueError("raw worker queue deadline must be positive")
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_admission_slots if lane == "live" else self._repair_admission_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} admission queue is full") from exc
        try:
            yield
        finally:
            slots.release()

    async def _run_once_with_recovery(
        self,
        fn: Callable[..., Any],
        args: tuple[Any, ...],
        *,
        what: str,
        lane: str,
        queue_timeout_seconds: float,
        timeout_seconds: float,
        slots: asyncio.Semaphore,
    ) -> Any:
        release_slot = True
        try:
            for attempt in range(2):
                owner = self._pool_for_lane(lane)
                executor = owner.executor
                try:
                    future = owner.submit(executor, fn, *args)
                    async with asyncio.timeout(timeout_seconds):
                        # A timeout or caller cancellation must not free queue
                        # capacity while the process is still working.
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        lane,
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RawObjectWorkerError(f"raw {lane} worker pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RawObjectWorkerError(f"raw {lane} {what} exceeded its deadline") from exc
                except asyncio.CancelledError:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise
            raise AssertionError("unreachable")
        finally:
            if release_slot:
                slots.release()

    async def read(
        self,
        object_path: str,
        expected_object_hash: str,
        tenant_id: str,
        *,
        lane: str = "user",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 3.0,
    ) -> DecodedRawObject:
        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"user", "live", "repair"}:
            raise ValueError("raw read lane must be user, live, or repair")
        key = (lane, object_path, expected_object_hash, tenant_id, queue_timeout_seconds, operation_timeout_seconds)
        task = self._user_reads.get(key)
        if task is None:
            task = asyncio.create_task(
                self._read_with_recovery(
                    object_path,
                    expected_object_hash,
                    tenant_id,
                    lane=lane,
                    queue_timeout_seconds=queue_timeout_seconds,
                    operation_timeout_seconds=operation_timeout_seconds,
                ),
                name=f"raw-{lane}-object-read",
            )
            self._user_reads[key] = task

            def forget(completed: asyncio.Task[DecodedRawObject]) -> None:
                if self._user_reads.get(key) is completed:
                    self._user_reads.pop(key, None)
                if not completed.cancelled():
                    completed.exception()

            task.add_done_callback(forget)
        return await asyncio.shield(task)

    async def read_many(
        self,
        items: list[tuple[str, str, str]],
        *,
        lane: str = "user",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 10.0,
    ) -> list[DecodedRawObject | RawObjectError]:
        """Read ``(object_path, object_hash, tenant_id)`` triples in one worker round trip.

        Each element is the decoded object or the error reading that one
        object, in input order. Callers bound the batch (count and bytes) so
        one call stays within the operation deadline and its memory bound.
        The deadline is a single read's (10 s), not less: a batch of up to 64
        objects / 8 MiB that overran it would restart the pool and fail the
        whole archive export.
        """

        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"user", "live", "repair"}:
            raise ValueError("raw read lane must be user, live, or repair")
        if not items:
            return []
        owner = self._pool_for_lane(lane)
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        slots = self._user_read_slots if lane == "user" else self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} read queue is full") from exc
        return await self._run_once_with_recovery(
            _read_many_in_worker,
            (str(self.root), tuple(items)),
            what="read",
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            timeout_seconds=operation_timeout_seconds,
            slots=slots,
        )

    async def _read_with_recovery(
        self,
        object_path: str,
        expected_object_hash: str,
        tenant_id: str,
        *,
        lane: str,
        queue_timeout_seconds: float,
        operation_timeout_seconds: float,
    ) -> DecodedRawObject:
        owner = self._pool_for_lane(lane)
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"raw {lane} workers are unavailable while child cleanup is pending")
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                slots = self._user_read_slots if lane == "user" else self._live_slots if lane == "live" else self._repair_slots
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"raw {lane} read queue is full") from exc
        release_slot = True
        try:
            for attempt in range(2):
                executor = owner.executor
                try:
                    future = owner.submit(
                        executor,
                        _read_in_worker,
                        str(self.root),
                        object_path,
                        expected_object_hash,
                        tenant_id,
                    )
                    async with asyncio.timeout(operation_timeout_seconds):
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        lane,
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RawObjectWorkerError("raw user reader pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RawObjectWorkerError(f"raw {lane} read exceeded its deadline") from exc
                except asyncio.CancelledError:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise
            raise AssertionError("unreachable")
        finally:
            if release_slot:
                slots.release()

    async def read_media(
        self,
        object_path: str,
        expected_media_hash: str,
        *,
        lane: str = "user",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 3.0,
    ) -> DecodedMediaObject:
        """Read and hash-verify media on the selected worker lane."""

        if self._closed:
            raise RawObjectWorkerError("storage worker pool is closed")
        if lane not in {"user", "live", "repair"}:
            raise ValueError("media read lane must be user, live, or repair")
        owner = self._pool_for_lane(lane)
        if not await owner.recover():
            raise RawObjectWorkerBusy(f"media {lane} workers are unavailable while child cleanup is pending")
        slots = self._user_read_slots if lane == "user" else self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy(f"media {lane} read queue is full") from exc
        release_slot = True
        try:
            for attempt in range(2):
                executor = owner.executor
                try:
                    future = owner.submit(
                        executor,
                        _read_media_in_worker,
                        str(self.root),
                        object_path,
                        expected_media_hash,
                    )
                    async with asyncio.timeout(operation_timeout_seconds):
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        lane,
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RawObjectWorkerError("media user reader pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RawObjectWorkerError(f"media {lane} read exceeded its deadline") from exc
                except asyncio.CancelledError:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise
            raise AssertionError("unreachable")
        finally:
            if release_slot:
                slots.release()

    async def read_verified_compressed(
        self,
        object_path: str,
        expected_object_hash: str,
        tenant_id: str,
        *,
        lane: str = "background",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 10.0,
    ) -> bytes:
        """Read and hash-verify one stored object without decoding it.

        Defaults to the background lane so replication cannot fill the
        user-read queue: that lane is one worker wide and serves session
        detail and export, so a replica sweep must never turn an ordinary raw
        read into a 503.
        """

        if self._closed:
            raise RawObjectWorkerError("raw worker pool is closed")
        if lane not in {"background", "user"}:
            raise ValueError("compressed read lane must be background or user")
        background = lane == "background"
        owner = self._repair_pool if background else self._user_read_pool
        if not await owner.recover():
            raise RawObjectWorkerBusy("raw object readers are unavailable while child cleanup is pending")
        slots = self._repair_slots if background else self._user_read_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RawObjectWorkerBusy("raw object read queue is full") from exc
        release_slot = True
        try:
            for attempt in range(2):
                executor = owner.executor
                try:
                    future = owner.submit(
                        executor,
                        _read_compressed_in_worker,
                        str(self.root),
                        object_path,
                        expected_object_hash,
                        tenant_id,
                    )
                    async with asyncio.timeout(operation_timeout_seconds):
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        "repair" if background else "user",
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RawObjectWorkerError("raw object reader pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RawObjectWorkerError("raw object read exceeded its deadline") from exc
                except asyncio.CancelledError:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise
            raise AssertionError("unreachable")
        finally:
            if release_slot:
                slots.release()

    def _schedule_abandoned(
        self,
        future: asyncio.Future[Any],
        owner: _OwnedProcessPool,
        executor: ProcessPoolExecutor,
        slots: asyncio.Semaphore,
    ) -> None:
        if _future_completed_normally(future):
            slots.release()
            return
        owner.defer_slot(executor, slots)
        future.add_done_callback(lambda completed: completed.exception() if not completed.cancelled() else None)

        async def drain() -> None:
            try:
                if not await owner.retire(executor):
                    logger.warning("raw abandoned worker cleanup remains unavailable")
            except asyncio.CancelledError:
                raise
            except BaseException:
                logger.exception("raw abandoned worker cleanup failed")

        task = asyncio.create_task(drain())
        self._slot_drainers.add(task)
        task.add_done_callback(self._slot_drainers.discard)

    async def close(self) -> None:
        if self._cleanup_complete:
            return
        self._closed = True
        if self._reaper_task is not None:
            if not self._reaper_task.done():
                self._reaper_task.cancel()
            await asyncio.gather(self._reaper_task, return_exceptions=True)
            self._reaper_task = None
        for task in tuple(self._user_reads.values()):
            task.cancel()
        if self._user_reads:
            try:
                await asyncio.wait_for(
                    asyncio.gather(*tuple(self._user_reads.values()), return_exceptions=True),
                    timeout=_WORKER_CLOSE_TIMEOUT_SECONDS,
                )
            except TimeoutError:
                pass
        for task in tuple(self._slot_drainers):
            task.cancel()
        if self._slot_drainers:
            await asyncio.gather(*tuple(self._slot_drainers), return_exceptions=True)
        results = await asyncio.gather(
            self._live_pool.close(),
            self._repair_pool.close(),
            self._user_read_pool.close(),
            return_exceptions=True,
        )
        for result in results:
            if isinstance(result, BaseException):
                raise result
        self._cleanup_complete = True


_pool: RawObjectWorkerPool | None = None


def get_raw_object_worker_pool() -> RawObjectWorkerPool:
    global _pool
    if _pool is None or _pool._closed:
        _pool = RawObjectWorkerPool(
            storage_v2_root(),
            live_workers=_env_positive_int("LONGHOUSE_STORAGE_RAW_LIVE_WORKERS", 1),
            repair_workers=_env_positive_int("LONGHOUSE_STORAGE_RAW_REPAIR_WORKERS", 2),
            user_read_workers=_env_positive_int("LONGHOUSE_STORAGE_RAW_READ_WORKERS", 1),
            queue_multiplier=_env_positive_int("LONGHOUSE_STORAGE_RAW_QUEUE_MULTIPLIER", 2),
            lazy_start=_env_bool("LONGHOUSE_OBJECT_WORKERS_LAZY_START", False),
            idle_timeout_seconds=_env_non_negative_float("LONGHOUSE_OBJECT_WORKER_IDLE_SECONDS", 0.0),
        )
    return _pool


async def close_raw_object_worker_pool() -> None:
    global _pool
    if _pool is not None:
        await _pool.close()
        _pool = None


__all__ = [
    "RawObjectWorkerBusy",
    "RawObjectWorkerError",
    "RawObjectWorkerPool",
    "close_raw_object_worker_pool",
    "get_raw_object_worker_pool",
    "storage_v2_root",
]
