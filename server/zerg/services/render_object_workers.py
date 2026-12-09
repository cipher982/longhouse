"""Persistent lane-isolated workers for immutable render objects."""

from __future__ import annotations

import asyncio
import logging
import os
from collections import OrderedDict
from collections.abc import AsyncIterator
from concurrent.futures import ProcessPoolExecutor
from concurrent.futures.process import BrokenProcessPool
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

from zerg.services.raw_object_workers import _WORKER_CLOSE_TIMEOUT_SECONDS
from zerg.services.raw_object_workers import _env_bool
from zerg.services.raw_object_workers import _env_non_negative_float
from zerg.services.raw_object_workers import _future_completed_normally
from zerg.services.raw_object_workers import _OwnedProcessPool
from zerg.services.raw_object_workers import storage_v2_root
from zerg.services.raw_object_workers import write_queue_deadline
from zerg.storage_v2.render_objects import DecodedRenderObject
from zerg.storage_v2.render_objects import RenderObjectError
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import SealedRenderObject
from zerg.storage_v2.render_objects import read_render_object
from zerg.storage_v2.render_objects import seal_render_object

# A seal's deadline runs from submit, so it includes the time the job waits in
# the lane's process queue behind the jobs already there (up to queue_multiplier
# per worker, plus background reads on the repair lane), and a miss retires the
# worker, failing every job queued in it. Live keeps 3 s so a stalled live tip
# shows quickly. At 3 s on the repair lane, a history import on a busy disk
# missed it 52 times in one 2.15 GB run (2026-12-08, import bench, two repair
# workers): each miss answered 503 and paused all of the Machine Agent's
# archive work for 5 s. The raw seal of the same envelope already has 10 s.
LIVE_SEAL_DEADLINE_SECONDS = 3.0
REPAIR_SEAL_DEADLINE_SECONDS = 10.0


class DecodedRenderObjectCache:
    """Verified render objects a session read already decoded, by content hash.

    A render object never changes once sealed: its path names its hash and a
    read verifies the bytes against it. Session reads re-read the same tail
    objects on every open, minute tail refresh and delta (a 200-event tail is
    ~120 objects, 30 ms of decode plus several worker round trips on the one
    user-read worker), so the decoded objects are kept in this process,
    bounded by their uncompressed size. Callers gate every read on the catalog
    manifest first, so a cached object is only served for a session that still
    lists it. Objects are frozen dataclasses; readers copy what they serve.
    """

    def __init__(self, max_bytes: int) -> None:
        self.max_bytes = max_bytes
        self._entries: OrderedDict[tuple[str, str], tuple[DecodedRenderObject, int]] = OrderedDict()
        self._bytes = 0

    def get(self, object_path: str, object_hash: str) -> DecodedRenderObject | None:
        entry = self._entries.get((object_path, object_hash))
        if entry is None:
            return None
        self._entries.move_to_end((object_path, object_hash))
        return entry[0]

    def put(self, object_path: str, object_hash: str, decoded: DecodedRenderObject, size: int) -> None:
        key = (object_path, object_hash)
        # Every entry costs something, so the bound holds for a descriptor without a size.
        size = max(size, 1024)
        if size > self.max_bytes or key in self._entries or decoded.object_hash != object_hash:
            return
        self._entries[key] = (decoded, size)
        self._bytes += size
        while self._bytes > self.max_bytes:
            _key, (_decoded, evicted) = self._entries.popitem(last=False)
            self._bytes -= evicted

    def __len__(self) -> int:
        return len(self._entries)


class RenderObjectWorkerError(RuntimeError):
    pass


class RenderObjectWorkerBusy(RenderObjectWorkerError):
    pass


logger = logging.getLogger(__name__)


def _seal_in_worker(root: str, spec: RenderObjectSpec) -> SealedRenderObject:
    return seal_render_object(Path(root), spec)


def _read_in_worker(root: str, object_path: str, expected_object_hash: str) -> DecodedRenderObject:
    return read_render_object(Path(root), object_path, expected_object_hash=expected_object_hash)


def _read_many_in_worker(root: str, items: tuple[tuple[str, str], ...]) -> list[DecodedRenderObject | RenderObjectError]:
    """Read several objects in one round trip; each failure stays with its item.

    A caller may read ahead of what it ends up using, so an object it never
    reaches must not fail the objects it does: the error is returned in place
    and raised only by the caller that consumes it.
    """

    root_path = Path(root)
    results: list[DecodedRenderObject | RenderObjectError] = []
    for object_path, expected_object_hash in items:
        try:
            results.append(read_render_object(root_path, object_path, expected_object_hash=expected_object_hash))
        except RenderObjectError as exc:
            results.append(exc)
    return results


def _worker_ping() -> int:
    return os.getpid()


def _env_positive_int(name: str, default: int) -> int:
    raw = os.getenv(name, "").strip()
    try:
        value = int(raw) if raw else default
    except ValueError:
        value = default
    return max(1, value)


class RenderObjectWorkerPool:
    def __init__(
        self,
        root: Path,
        *,
        live_workers: int = 1,
        repair_workers: int = 1,
        user_read_workers: int = 1,
        queue_multiplier: int = 2,
        decoded_cache_bytes: int = 16 * 1024 * 1024,
        lazy_start: bool = False,
        idle_timeout_seconds: float | None = None,
    ) -> None:
        if live_workers < 1 or repair_workers < 1 or user_read_workers < 1 or queue_multiplier < 1:
            raise ValueError("render worker counts and queue multiplier must be positive")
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
        self._user_reads: dict[tuple[str, str, str, float, float], asyncio.Task[DecodedRenderObject]] = {}
        self.decoded_cache = DecodedRenderObjectCache(decoded_cache_bytes)
        self._reaper_task: asyncio.Task[None] | None = None
        self._closed = False
        self._cleanup_complete = False

    def _pool_for_lane(self, lane: str) -> _OwnedProcessPool:
        if lane == "live":
            return self._live_pool
        if lane in {"repair", "background"}:
            return self._repair_pool
        if lane == "user":
            return self._user_read_pool
        raise ValueError("render worker lane must be user, background, live, or repair")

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
                        logger.exception("render idle worker reap failed")

        self._reaper_task = asyncio.create_task(_reap_loop(), name="render-object-worker-reaper")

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
            raise RenderObjectWorkerError("render worker pool is closed")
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
            raise RenderObjectWorkerBusy(f"render {lane} workers are unavailable while child cleanup is pending")
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RenderObjectWorkerBusy(f"render {lane} worker retry queue is full") from exc

    @asynccontextmanager
    async def admission(self, lane: str, *, queue_timeout_seconds: float = 0.25) -> AsyncIterator[None]:
        if self._closed:
            raise RenderObjectWorkerError("render worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("render worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        if not await owner.recover():
            raise RenderObjectWorkerBusy(f"render {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_admission_slots if lane == "live" else self._repair_admission_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RenderObjectWorkerBusy(f"render {lane} admission queue is full") from exc
        try:
            yield
        finally:
            slots.release()

    async def seal(
        self,
        spec: RenderObjectSpec,
        *,
        lane: str,
        queue_timeout_seconds: float | None = None,
        operation_timeout_seconds: float | None = None,
    ) -> SealedRenderObject:
        if self._closed:
            raise RenderObjectWorkerError("render worker pool is closed")
        if lane not in {"live", "repair"}:
            raise ValueError("render worker lane must be live or repair")
        owner = self._pool_for_lane(lane)
        if operation_timeout_seconds is None:
            # The deadline runs from submit, so on a lane whose worker has not
            # answered yet it includes the spawn. 3 s killed a worker still
            # spawning on the loaded canary (2026-12-09 18:26, `storage_worker_unavailable`)
            # and made the next write spawn another; a cold lane gets the repair seal's 10 s.
            cold = owner.warming()
            operation_timeout_seconds = REPAIR_SEAL_DEADLINE_SECONDS if lane == "repair" or cold else LIVE_SEAL_DEADLINE_SECONDS
        queue_timeout_seconds = write_queue_deadline(lane, queue_timeout_seconds, owner)
        if not await owner.recover():
            raise RenderObjectWorkerBusy(f"render {lane} workers are unavailable while child cleanup is pending")
        slots = self._live_slots if lane == "live" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RenderObjectWorkerBusy(f"render {lane} worker queue is full") from exc
        return await self._seal_with_recovery(
            spec,
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            timeout_seconds=operation_timeout_seconds,
            slots=slots,
        )

    async def _seal_with_recovery(
        self,
        spec: RenderObjectSpec,
        *,
        lane: str,
        queue_timeout_seconds: float,
        timeout_seconds: float,
        slots: asyncio.Semaphore,
    ) -> SealedRenderObject:
        release_slot = True
        try:
            for attempt in range(2):
                owner = self._pool_for_lane(lane)
                executor = owner.executor
                try:
                    future = owner.submit(executor, _seal_in_worker, str(self.root), spec)
                    async with asyncio.timeout(timeout_seconds):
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
                        raise RenderObjectWorkerError(f"render {lane} worker pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RenderObjectWorkerError(f"render {lane} object seal exceeded its deadline") from exc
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
        *,
        lane: str = "user",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 3.0,
    ) -> DecodedRenderObject:
        if self._closed:
            raise RenderObjectWorkerError("render worker pool is closed")
        if lane not in {"user", "background"}:
            raise ValueError("render read lane must be user or background")
        if lane == "user":
            key = (lane, object_path, expected_object_hash, queue_timeout_seconds, operation_timeout_seconds)
            task = self._user_reads.get(key)
            if task is None:
                task = asyncio.create_task(
                    self._read_with_recovery(
                        _read_in_worker,
                        (str(self.root), object_path, expected_object_hash),
                        lane=lane,
                        queue_timeout_seconds=queue_timeout_seconds,
                        operation_timeout_seconds=operation_timeout_seconds,
                    ),
                    name="render-user-object-read",
                )
                self._user_reads[key] = task

                def forget(completed: asyncio.Task[DecodedRenderObject]) -> None:
                    if self._user_reads.get(key) is completed:
                        self._user_reads.pop(key, None)
                    if not completed.cancelled():
                        completed.exception()

                task.add_done_callback(forget)
            return await asyncio.shield(task)
        return await self._read_with_recovery(
            _read_in_worker,
            (str(self.root), object_path, expected_object_hash),
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            operation_timeout_seconds=operation_timeout_seconds,
        )

    async def read_many(
        self,
        items: list[tuple[str, str]],
        *,
        lane: str = "user",
        queue_timeout_seconds: float = 0.25,
        operation_timeout_seconds: float = 3.0,
    ) -> list[DecodedRenderObject | RenderObjectError]:
        """Read ``(object_path, object_hash)`` pairs in one worker round trip.

        Each element is the decoded object or the error reading that one object,
        in input order. A page of small objects otherwise pays one process round
        trip per object, which costs as much as decoding it. Callers bound the
        batch (count and bytes) so one call stays within the operation deadline.
        """

        if self._closed:
            raise RenderObjectWorkerError("render worker pool is closed")
        if lane not in {"user", "background"}:
            raise ValueError("render read lane must be user or background")
        if not items:
            return []
        return await self._read_with_recovery(
            _read_many_in_worker,
            (str(self.root), tuple(items)),
            lane=lane,
            queue_timeout_seconds=queue_timeout_seconds,
            operation_timeout_seconds=operation_timeout_seconds,
        )

    async def _read_with_recovery(
        self,
        fn: Any,
        args: tuple[Any, ...],
        *,
        lane: str,
        queue_timeout_seconds: float,
        operation_timeout_seconds: float,
    ) -> Any:
        owner = self._pool_for_lane(lane)
        if not await owner.recover():
            raise RenderObjectWorkerBusy(f"render {lane} workers are unavailable while child cleanup is pending")
        slots = self._user_read_slots if lane == "user" else self._repair_slots
        try:
            async with asyncio.timeout(queue_timeout_seconds):
                await slots.acquire()
        except TimeoutError as exc:
            raise RenderObjectWorkerBusy(f"render {lane} read queue is full") from exc
        release_slot = True
        try:
            for attempt in range(2):
                executor = owner.executor
                try:
                    future = owner.submit(executor, fn, *args)
                    async with asyncio.timeout(operation_timeout_seconds):
                        return await asyncio.shield(future)
                except BrokenProcessPool as exc:
                    release_slot = False
                    await self._retire_broken_executor(
                        "user" if lane == "user" else "repair",
                        owner,
                        executor,
                        slots,
                        queue_timeout_seconds=queue_timeout_seconds,
                    )
                    release_slot = True
                    if attempt:
                        raise RenderObjectWorkerError(f"render {lane} reader pool crashed twice") from exc
                except TimeoutError as exc:
                    release_slot = False
                    self._schedule_abandoned(future, owner, executor, slots)
                    raise RenderObjectWorkerError(f"render {lane} read exceeded its deadline") from exc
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
                    logger.warning("render abandoned worker cleanup remains unavailable")
            except asyncio.CancelledError:
                raise
            except BaseException:
                logger.exception("render abandoned worker cleanup failed")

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


_pool: RenderObjectWorkerPool | None = None


def get_render_object_worker_pool() -> RenderObjectWorkerPool:
    global _pool
    if _pool is None or _pool._closed:
        _pool = RenderObjectWorkerPool(
            storage_v2_root(),
            live_workers=_env_positive_int("LONGHOUSE_STORAGE_RENDER_LIVE_WORKERS", 1),
            repair_workers=_env_positive_int("LONGHOUSE_STORAGE_RENDER_REPAIR_WORKERS", 2),
            user_read_workers=_env_positive_int("LONGHOUSE_STORAGE_RENDER_READ_WORKERS", 4),
            queue_multiplier=_env_positive_int("LONGHOUSE_STORAGE_RENDER_QUEUE_MULTIPLIER", 2),
            lazy_start=_env_bool("LONGHOUSE_OBJECT_WORKERS_LAZY_START", False),
            idle_timeout_seconds=_env_non_negative_float("LONGHOUSE_OBJECT_WORKER_IDLE_SECONDS", 0.0),
        )
    return _pool


async def close_render_object_worker_pool() -> None:
    global _pool
    if _pool is not None:
        await _pool.close()
        _pool = None


__all__ = [
    "RenderObjectWorkerBusy",
    "RenderObjectWorkerError",
    "RenderObjectWorkerPool",
    "close_render_object_worker_pool",
    "get_render_object_worker_pool",
]
