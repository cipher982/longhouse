"""Narrow Unix-socket daemon that exclusively owns catalog schema work."""

from __future__ import annotations

import asyncio
import dataclasses
import fcntl
import json
import logging
import os
import re
import stat
import threading
import time
import uuid
from bisect import bisect_left
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from contextvars import ContextVar
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from typing import ClassVar

from sqlalchemy import exc as sqlalchemy_exc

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
from zerg.catalogd.store import SOURCE_RESUME_MAX_SOURCES
from zerg.catalogd.store import STORAGE_SESSION_READ_SCOPES
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store import adopt_orphan_subagents_once
from zerg.catalogd.store import prepare_heartbeat_evidence
from zerg.catalogd.store import release_human_roots_from_worker_flag_once
from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import HISTORY
from zerg.catalogd.writer_lanes import INTERACTIVE
from zerg.catalogd.writer_lanes import PRIMARY
from zerg.catalogd.writer_lanes import WriterLanes
from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS
from zerg.storage_v2.fields import bounded_text
from zerg.storage_v2.fields import canonical_text
from zerg.storage_v2.fields import parse_session_facts
from zerg.storage_v2.render_objects import SEMANTIC_PROJECTION_VERSION
from zerg.storage_v2.render_objects import TITLE_SOURCE_MAX_BYTES
from zerg.storage_v2.turn_state import validate_turn_tail

logger = logging.getLogger(__name__)
_DEVICE_TOUCH_WAIT_SECONDS = 0.2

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

# Log any single write that holds the shared writer longer than this. Set near
# the hosted hot-API p95 budget (250 ms, speed-of-light-database.md) so the log
# names operations that can push a caller past it, rather than narrating normal
# work.
CATALOG_WRITER_SLOW_MS_DEFAULT = 250.0
# How long a WAL reclaim on the writer's turn waits for readers before giving
# the turn back as "busy"; every write waits this long at worst.
CATALOG_WAL_RECLAIM_BUSY_TIMEOUT_MS = 250
CATALOG_WRITER_MAX_DEPTH_DEFAULT = 128
# Derived work (render shadow records, host render commits, projector
# bookkeeping) is admitted against this cap, never against the primary one.
CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT = 8
TITLE_HEALTH_CACHE_SECONDS = 120.0

# Rolling window per label. Bounded so a long-lived daemon cannot grow memory,
# large enough that a percentile over it means something.
_WRITER_HISTOGRAM_WINDOW = 256
# Recent executions across all labels, used to price the queue for Retry-After.
_WRITER_RECENT_EXEC_WINDOW = 64
_HEARTBEAT_PRUNE_MAX_BATCHES = 20
# Startup refreshes planner statistics only when the last refresh is older.
_PLANNER_STATISTICS_MAX_AGE = timedelta(hours=24)
_PLANNER_STATISTICS_SLOW_TABLE_MS = 500.0
_WRITER_RETRY_AFTER_MIN_MS = 1_000
_WRITER_RETRY_AFTER_MAX_MS = 15_000

_REQUEST_DEADLINE_NS: ContextVar[int | None] = ContextVar("catalogd_request_deadline_ns", default=None)


class CatalogWriterStats:
    """Queue wait and execution time for the single catalogd writer.

    catalogd previously recorded nothing at all, so a write that waited a second
    behind bulk ingest was indistinguishable from an unreachable host -- which
    is exactly how one was misdiagnosed as the other. Percentiles are exact over
    a bounded deque rather than estimated, because the interesting signal here is
    the tail and there are few enough samples for sorting to be free. The
    per-label total_exec_ms value is a monotonic lifetime cost counter; the
    host analyzer segments it at process/container incarnations.
    """

    def __init__(self) -> None:
        self._queue_wait: dict[str, deque[float]] = {}
        self._exec: dict[str, deque[float]] = {}
        self._counts: dict[str, int] = {}
        self._exec_total_ms: dict[str, float] = {}
        self._recent_exec_ms: deque[float] = deque(maxlen=_WRITER_RECENT_EXEC_WINDOW)
        self._depth = 0
        self._derived_depth = 0
        self._derived_rejected = 0
        self._history_depth = 0
        self._history_rejected = 0
        self._peak_depth = 0
        self._active_label: str | None = None
        self._active_since: float | None = None
        self._rejected_busy = 0
        self._expired_before_execution = 0
        self._accepting = os.getenv("LONGHOUSE_DEPLOYMENT_PENDING", "").strip() != "1"
        # Lifetime histograms across all labels, on the server's log-spaced
        # bounds: the rolling deques above cannot be merged across minutes,
        # these can (writer.stats.v2 -> the server's speed ledger).
        self._queue_wait_buckets = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
        self._exec_buckets = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
        self._queue_wait_sum_s = 0.0
        self._exec_sum_s = 0.0
        # The same exec histogram per label (labels are store function names,
        # a bounded set), so the speed page can rank writes by time held over
        # any window instead of the last 256 samples above.
        self._label_exec_buckets: dict[str, list[int]] = {}
        self._label_exec_sum_s: dict[str, float] = {}
        self._lock = threading.Lock()

    def admit(
        self,
        max_depth: int,
        *,
        allow_closed: bool = False,
        lane: str = PRIMARY,
        derived_max_depth: int = CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT,
    ) -> str:
        """Atomically fence admission and account for an accepted writer.

        Primary work is bounded by `max_depth` counting primary work only, so
        derived work can never fill the queue a heartbeat needs. Derived work
        has its own small cap and is also refused while the primary queue is
        half full: it backs off whenever source or control writes are waiting.
        """
        with self._lock:
            if not self._accepting and not allow_closed:
                return "closed"
            primary_depth = self._depth - self._derived_depth
            if lane == DERIVED:
                if self._derived_depth >= derived_max_depth or primary_depth * 2 >= max_depth:
                    self._rejected_busy += 1
                    self._derived_rejected += 1
                    return "busy"
                self._derived_depth += 1
            elif lane == HISTORY:
                # Backfill ingest may hold at most half the primary queue, and
                # is refused while live primary work fills the other half, so
                # an import can never crowd out a live session's commit.
                if self._history_depth >= max(1, max_depth // 2) or (primary_depth - self._history_depth) * 2 >= max_depth:
                    self._rejected_busy += 1
                    self._history_rejected += 1
                    return "busy"
                self._history_depth += 1
            elif primary_depth >= max_depth:
                self._rejected_busy += 1
                return "busy"
            self._depth += 1
            self._peak_depth = max(self._peak_depth, self._depth)
            return "accepted"

    def suggested_retry_after_ms(self) -> int:
        """How long a rejected caller should wait: the queue ahead of it at the recent mean execution time.

        Floored at one second (callers retry in whole seconds) and capped so a burst of
        slow operations cannot park an agent for minutes.
        """
        with self._lock:
            recent = self._recent_exec_ms
            mean_ms = (sum(recent) / len(recent)) if recent else 0.0
            estimate = int(self._depth * mean_ms)
        return max(_WRITER_RETRY_AFTER_MIN_MS, min(_WRITER_RETRY_AFTER_MAX_MS, estimate))

    def close_admission(self) -> dict:
        with self._lock:
            self._accepting = False
            return self._snapshot_unlocked()

    def open_admission(self) -> dict:
        with self._lock:
            self._accepting = True
            return self._snapshot_unlocked()

    def _snapshot_unlocked(self) -> dict:
        labels = {
            label: {
                "n": self._counts.get(label, 0),
                "total_exec_ms": round(self._exec_total_ms.get(label, 0.0), 2),
                "queue_wait_ms": self._percentiles(self._queue_wait.get(label)),
                "exec_ms": self._percentiles(self._exec.get(label)),
            }
            for label in sorted(self._counts)
        }
        active_age_ms = round((time.perf_counter() - self._active_since) * 1000.0, 2) if self._active_since else 0.0
        return {
            "depth": self._depth,
            "derived_depth": self._derived_depth,
            "derived_rejected": self._derived_rejected,
            "history_depth": self._history_depth,
            "history_rejected": self._history_rejected,
            "peak_depth": self._peak_depth,
            "active_label": self._active_label,
            "active_age_ms": active_age_ms,
            "rejected_busy": self._rejected_busy,
            "expired_before_execution": self._expired_before_execution,
            "accepting": self._accepting,
            "labels": labels,
        }

    @property
    def depth(self) -> int:
        with self._lock:
            return self._depth

    def record_enqueue(self) -> None:
        with self._lock:
            self._depth += 1
            self._peak_depth = max(self._peak_depth, self._depth)

    def record_dequeue(self, lane: str = PRIMARY) -> None:
        with self._lock:
            self._depth = max(0, self._depth - 1)
            if lane == DERIVED:
                self._derived_depth = max(0, self._derived_depth - 1)
            elif lane == HISTORY:
                self._history_depth = max(0, self._history_depth - 1)

    @property
    def primary_depth(self) -> int:
        with self._lock:
            return self._depth - self._derived_depth

    def record_rejected_busy(self) -> None:
        with self._lock:
            self._rejected_busy += 1

    def record_expired_before_execution(self) -> None:
        with self._lock:
            self._expired_before_execution += 1

    def mark_active(self, label: str, _queue_wait_ms: float) -> None:
        with self._lock:
            self._active_label = label
            self._active_since = time.perf_counter()

    def record(self, label: str, queue_wait_ms: float, exec_ms: float) -> None:
        with self._lock:
            self._queue_wait.setdefault(label, deque(maxlen=_WRITER_HISTOGRAM_WINDOW)).append(queue_wait_ms)
            self._exec.setdefault(label, deque(maxlen=_WRITER_HISTOGRAM_WINDOW)).append(exec_ms)
            self._counts[label] = self._counts.get(label, 0) + 1
            self._exec_total_ms[label] = self._exec_total_ms.get(label, 0.0) + exec_ms
            self._recent_exec_ms.append(exec_ms)
            queue_wait_s = queue_wait_ms / 1000.0
            exec_s = exec_ms / 1000.0
            exec_bucket = bisect_left(LATENCY_BUCKETS_SECONDS, exec_s)
            self._queue_wait_buckets[bisect_left(LATENCY_BUCKETS_SECONDS, queue_wait_s)] += 1
            self._exec_buckets[exec_bucket] += 1
            self._queue_wait_sum_s += queue_wait_s
            self._exec_sum_s += exec_s
            label_buckets = self._label_exec_buckets.get(label)
            if label_buckets is None:
                label_buckets = self._label_exec_buckets[label] = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
            label_buckets[exec_bucket] += 1
            self._label_exec_sum_s[label] = self._label_exec_sum_s.get(label, 0.0) + exec_s
            self._active_label = None
            self._active_since = None

    @staticmethod
    def _percentiles(samples) -> dict[str, float]:
        if not samples:
            return {"p50": 0.0, "p95": 0.0, "p99": 0.0, "max": 0.0}
        ordered = sorted(samples)

        def at(q: int) -> float:
            return round(ordered[min(len(ordered) - 1, int(len(ordered) * q / 100))], 2)

        return {"p50": at(50), "p95": at(95), "p99": at(99), "max": round(ordered[-1], 2)}

    def snapshot(self) -> dict:
        with self._lock:
            return self._snapshot_unlocked()

    def histograms(self) -> dict:
        """Per-bucket (not cumulative) counts; the last count is the overflow above the top bound."""
        bounds = list(LATENCY_BUCKETS_SECONDS)
        with self._lock:
            return {
                "queue_wait": {"bounds": bounds, "counts": list(self._queue_wait_buckets), "sum": round(self._queue_wait_sum_s, 6)},
                "exec": {"bounds": bounds, "counts": list(self._exec_buckets), "sum": round(self._exec_sum_s, 6)},
                "exec_by_label": {
                    label: {"counts": list(counts), "sum": round(self._label_exec_sum_s.get(label, 0.0), 6)}
                    for label, counts in self._label_exec_buckets.items()
                },
            }


def _input_link_candidates(raw_candidates: object) -> list[dict[str, object]]:
    """Validated user-event candidates for linking delivered sends (see session_input_links)."""

    if not isinstance(raw_candidates, list) or len(raw_candidates) > 1_000:
        raise ValueError("candidates must be a bounded list")
    candidates: list[dict[str, object]] = []
    for item in raw_candidates:
        if not isinstance(item, dict) or not {"event_id", "timestamp", "text"} <= set(item) <= {
            "event_id",
            "timestamp",
            "text",
            "input_id",
        }:
            raise ValueError("each candidate needs event_id, timestamp, and text, and may name its input_id")
        if not isinstance(item["event_id"], str) or not item["event_id"]:
            raise ValueError("candidate event_id must be a non-empty string")
        if not isinstance(item["text"], str):
            raise ValueError("candidate text must be a string")
        input_id = item.get("input_id")
        if input_id is not None and (not isinstance(input_id, str) or not input_id):
            raise ValueError("candidate input_id must be a non-empty string")
        candidates.append(
            {
                "event_id": item["event_id"],
                "timestamp": _parse_datetime(item["timestamp"], "timestamp"),
                "text": item["text"],
                **({"input_id": input_id} if input_id else {}),
            }
        )
    return candidates


class CatalogDaemonError(RuntimeError):
    pass


class CatalogWriterBusy(CatalogDaemonError):
    pass


class CatalogWriterClosed(CatalogDaemonError):
    pass


class CatalogReaderBusy(CatalogDaemonError):
    pass


class CatalogReadExpired(CatalogDaemonError):
    """Every caller of a read gave up before it finished (or before it started)."""


class CatalogWriterExpired(CatalogDaemonError):
    pass


# One id is 64 hex characters plus JSON framing, so a full page is about
# 1.4 MB, well inside the 8 MiB frame. Every session on the dogfood catalog
# (largest 14.7k objects) fits in one page.
RENDER_OBJECT_ID_PAGE_LIMIT = 20_000
RENDER_OBJECT_READ_LIMIT = 1_000


@dataclasses.dataclass(frozen=True)
class _Route:
    handler: str
    params: frozenset[str] | None = None
    invalid_message: str | None = None
    kwargs: tuple[tuple[str, Any], ...] = ()


class CatalogDaemon:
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
                    try:
                        response = await self._dispatch(message)
                    finally:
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

    # Methods _dispatch answers itself after the table (writer admission and
    # catalog metadata).
    _INLINE_METHODS = frozenset(
        {
            "writer.admission.close.v2",
            "writer.admission.open.v2",
            "writer.admission.activation.read.v2",
            "writer.admission.activation.record.v2",
            "ping.v2",
            "schema.v2",
        }
    )

    # RPC method -> handler. A route that declares ``params`` has its exact
    # key set checked here, before the handler runs, with the handler's
    # historical message; ``None`` means the handler validates its own keys.
    _METHODS: ClassVar[dict[str, _Route]] = {
        "auth.device.validate.v2": _Route("_authenticate_device", frozenset({"token_hash"}), "auth.device.validate.v2 requires token_hash"),
        "auth.device.resolve.v2": _Route(
            "_resolve_device",
            frozenset({"token_hash", "touch_interval_seconds", "touch_last_used"}),
            "auth.device.resolve.v2 requires token_hash, touch_last_used, and touch_interval_seconds",
        ),
        "auth.device.create.v2": _Route(
            "_create_device",
            frozenset({"device_id", "owner_id", "token_hash", "token_id"}),
            "auth.device.create.v2 requires owner_id, token_id, device_id, and token_hash",
        ),
        "auth.device.list.v2": _Route(
            "_list_devices", frozenset({"include_revoked", "owner_id"}), "auth.device.list.v2 requires owner_id and include_revoked"
        ),
        "auth.device.revoke.v2": _Route(
            "_revoke_device", frozenset({"owner_id", "token_id"}), "auth.device.revoke.v2 requires owner_id and token_id"
        ),
        "auth.user.get.v2": _Route(
            "_get_user", frozenset({"touch_last_login", "user_id"}), "auth.user.get.v2 requires user_id and touch_last_login"
        ),
        "auth.owner.get.v2": _Route("_get_active_owner", frozenset(), "auth.owner.get.v2 accepts no parameters"),
        "auth.single_tenant.ensure.v2": _Route(
            "_ensure_single_tenant_owner",
            frozenset({"email", "provider", "provider_user_id"}),
            "auth.single_tenant.ensure.v2 has invalid parameters",
        ),
        "auth.user.get_cp.v2": _Route(
            "_get_cp_user",
            frozenset({"avatar_url", "cp_user_id", "display_name", "email", "email_verified"}),
            "auth.user.get_cp.v2 requires cp_user_id, email, email_verified, display_name, and avatar_url",
        ),
        "auth.user.resolve_cp.v2": _Route(
            "_resolve_cp_user",
            frozenset({"avatar_url", "cp_user_id", "display_name", "email", "email_verified"}),
            "auth.user.resolve_cp.v2 requires cp_user_id, email, email_verified, display_name, and avatar_url",
        ),
        "auth.user.resolve_local.v2": _Route(
            "_resolve_local_user",
            frozenset(
                {"adopt_existing", "email", "max_users", "promote_role", "provider", "provider_user_id", "require_email_match", "role"}
            ),
            "auth.user.resolve_local.v2 has invalid parameters",
        ),
        "auth.user.update.v2": _Route(
            "_update_user",
            frozenset({"avatar_url", "display_name", "prefs", "update_mask", "user_id"}),
            "auth.user.update.v2 has invalid parameters",
        ),
        "auth.refresh.create.v2": _Route(
            "_create_refresh",
            frozenset({"absolute_expires_at", "created_at", "family_id", "idle_expires_at", "parent_id", "token_hash", "user_id"}),
            "auth.refresh.create.v2 has invalid parameters",
        ),
        "auth.refresh.rotate.v2": _Route(
            "_rotate_refresh",
            frozenset({"idle_expires_at", "next_token_hash", "now", "reuse_grace_seconds", "token_hash"}),
            "auth.refresh.rotate.v2 has invalid parameters",
        ),
        "auth.refresh.revoke_family.v2": _Route("_revoke_refresh_family"),
        "machine.heartbeat.apply.v2": _Route("_apply_machine_heartbeat"),
        "notification.presence.upsert.v2": _Route(
            "_upsert_notification_presence",
            frozenset({"client_id", "client_type", "observed_at", "owner_id", "route", "session_id", "visible"}),
            "notification.presence.upsert.v2 has invalid parameters",
        ),
        "notification.presence.visible.read.v2": _Route(
            "_read_visible_notification_presence",
            frozenset({"owner_id", "threshold"}),
            "notification.presence.visible.read.v2 has invalid parameters",
        ),
        "machine.presence.policy.v2": _Route(
            "_read_machine_presence_policy", frozenset({"owner_id"}), "machine.presence.policy.v2 requires owner_id"
        ),
        "machine.presence.upsert.v2": _Route(
            "_upsert_machine_presence",
            frozenset({"device_id", "idle_seconds", "measured_at", "owner_id", "received_at", "source", "state"}),
            "machine.presence.upsert.v2 has invalid parameters",
        ),
        "notification.apns.device.upsert.v2": _Route(
            "_upsert_apns_device",
            frozenset({"app_build_id", "device_token", "observed_at", "owner_id", "platform", "push_environment", "registration_id"}),
            "notification.apns.device.upsert.v2 has invalid parameters",
        ),
        "notification.apns.live_activity.upsert.v2": _Route(
            "_upsert_apns_live_activity",
            frozenset(
                {
                    "activity_id",
                    "app_build_id",
                    "observed_at",
                    "owner_id",
                    "push_environment",
                    "push_token",
                    "registration_id",
                    "session_id",
                }
            ),
            "notification.apns.live_activity.upsert.v2 has invalid parameters",
        ),
        "notification.apns.live_activity.end.v2": _Route(
            "_end_apns_live_activity",
            frozenset({"activity_id", "ended_at", "owner_id"}),
            "notification.apns.live_activity.end.v2 has invalid parameters",
        ),
        "directed_input.create.v2": _Route(
            "_create_directed_input",
            frozenset({"client_request_id", "created_at", "owner_id", "reply_to_id", "source_session_id", "target_session_id", "text"}),
            "directed_input.create.v2 has invalid parameters",
        ),
        "directed_input.link_receipt.v2": _Route(
            "_link_directed_input_receipt",
            frozenset({"directed_input_id", "input_receipt_id", "observed_at", "owner_id"}),
            "directed_input.link_receipt.v2 has invalid parameters",
        ),
        "directed_input.list.v2": _Route(
            "_list_directed_inputs",
            frozenset({"after_id", "direction", "limit", "owner_id", "session_id"}),
            "directed_input.list.v2 has invalid parameters",
        ),
        "directed_input.read.v2": _Route(
            "_read_directed_input", frozenset({"directed_input_id", "owner_id"}), "directed_input.read.v2 has invalid parameters"
        ),
        "session.runtime.apply.v2": _Route(
            "_apply_session_runtime", frozenset({"events"}), "session.runtime.apply.v2 has invalid parameters"
        ),
        "control.command_result.apply.v2": _Route(
            "_apply_control_command_result",
            frozenset({"device_id", "message", "owner_id"}),
            "control.command_result.apply.v2 has invalid parameters",
        ),
        "control.grant.read.v2": _Route(
            "_read_control_grant",
            frozenset({"capability", "device_id", "provider", "session_id"}),
            "control.grant.read.v2 has invalid parameters",
        ),
        "control.command.prepare.v2": _Route(
            "_prepare_control_command",
            frozenset(
                {
                    "capability",
                    "command_id",
                    "command_type",
                    "device_id",
                    "operation_id",
                    "owner_id",
                    "provider",
                    "request_payload",
                    "session_id",
                    "timeout_secs",
                }
            ),
            "control.command.prepare.v2 has invalid parameters",
        ),
        "control.operation.finish.v2": _Route(
            "_finish_control_operation",
            frozenset({"error", "operation_id", "result", "status"}),
            "control.operation.finish.v2 has invalid parameters",
        ),
        "session.console.create.v2": _Route("_create_console_session"),
        "session.branch.create.v2": _Route("_create_branch_session"),
        "session.continuation.create.v2": _Route("_create_continuation_session"),
        "session.continuation.lookup.v2": _Route("_lookup_continuation_session"),
        "session.continuation.fallback_brief.v2": _Route("_fallback_continuation_to_brief"),
        "session.console.turn.enqueue.v2": _Route("_enqueue_console_turn"),
        "session.console.turn.current.v2": _Route("_read_current_console_turn"),
        "session.console.turn.starting_for_device.v2": _Route(
            "_list_starting_console_turns_for_device",
            frozenset({"device_id", "owner_id"}),
            "session.console.turn.starting_for_device.v2 requires owner_id and device_id",
        ),
        "session.console.turn.update.v2": _Route("_update_console_turn"),
        "session.launch.local.create.v2": _Route(
            "_create_local_launch", frozenset({"launch"}), "session.launch.local.create.v2 requires launch"
        ),
        "session.launch.local.resume.v2": _Route(
            "_resume_local_launch", frozenset({"resume"}), "session.launch.local.resume.v2 requires resume"
        ),
        "session.launch.local.finish.v2": _Route(
            "_finish_local_launch", frozenset({"outcome"}), "session.launch.local.finish.v2 requires outcome"
        ),
        "catalogd.session.reclassify_origin.v2": _Route(
            "_reclassify_session_origin",
            None,
            "catalogd.session.reclassify_origin.v2 has invalid parameters",
        ),
        "catalogd.device.automation.set.v2": _Route(
            "_set_device_automation",
            frozenset({"automation", "device_id", "observed_at", "owner_id"}),
            "catalogd.device.automation.set.v2 has invalid parameters",
        ),
        "catalogd.session.reconcile_visibility.v2": _Route(
            "_reconcile_session_visibility",
            frozenset({"observed_at", "session_id", "system_hidden"}),
            "catalogd.session.reconcile_visibility.v2 has invalid parameters",
        ),
        "catalogd.session.reconcile_visibility_all.v2": _Route(
            "_reconcile_all_session_visibility",
            frozenset({"apply", "observed_at"}),
            "catalogd.session.reconcile_visibility_all.v2 has invalid parameters",
        ),
        "session.repair.codex_launch_visibility.v2": _Route(
            "_repair_codex_launch_visibility",
            frozenset({"dry_run", "expected_fingerprint", "session_id"}),
            "session.repair.codex_launch_visibility.v2 has invalid parameters",
        ),
        "interaction.register.v2": _Route(
            "_register_interaction", frozenset({"interaction"}), "interaction.register.v2 requires interaction"
        ),
        "interaction.list.v2": _Route(
            "_list_interactions", frozenset({"limit", "session_id", "status"}), "interaction.list.v2 has invalid parameters"
        ),
        "interaction.resolve.v2": _Route(
            "_resolve_interaction",
            frozenset({"interaction_id", "resolved_at", "response_payload", "response_text", "session_id", "status"}),
            "interaction.resolve.v2 has invalid parameters",
        ),
        "interaction.expire_due.v2": _Route("_expire_due_interactions"),
        "interaction.repair.expire.v2": _Route(
            "_repair_expire_interaction",
            frozenset(
                {"dry_run", "expected_reply_transport", "expected_source", "expected_updated_at", "interaction_id", "now", "session_id"}
            ),
            "interaction.repair.expire.v2 has invalid parameters",
        ),
        "interaction.decision.read.v2": _Route(
            "_read_interaction_decision",
            frozenset({"interaction_id", "request_key", "session_id"}),
            "interaction.decision.read.v2 has invalid parameters",
        ),
        "session.input.queued.list.v2": _Route(
            "_list_queued_input_sessions", frozenset({"limit"}), "session.input.queued.list.v2 requires limit"
        ),
        "session.input.sweep_stale.v2": _Route(
            "_sweep_stale_delivering_inputs", frozenset({"limit"}), "session.input.sweep_stale.v2 requires limit"
        ),
        "session.input.claim.v2": _Route(
            "_claim_queued_input", frozenset({"delivery_request_id", "session_id"}), "session.input.claim.v2 has invalid parameters"
        ),
        "session.input.activity.read.v2": _Route(
            "_read_session_input_activity",
            frozenset({"owner_id", "session_id"}),
            "session.input.activity.read.v2 requires session_id and owner_id",
        ),
        "session.input.finish.v2": _Route(
            "_finish_queued_input",
            frozenset({"delivery_request_id", "durable_event_id", "error", "receipt_id", "status"}),
            "session.input.finish.v2 has invalid parameters",
        ),
        "session.input.attachment.create.v2": _Route(
            "_create_input_attachment",
            frozenset({"allow_unbound", "attachment"}),
            "session.input.attachment.create.v2 requires attachment and allow_unbound",
        ),
        "session.input.attachment.delete.v2": _Route(
            "_delete_input_attachments",
            frozenset({"input_receipt_id", "owner_id", "session_id"}),
            "session.input.attachment.delete.v2 has invalid parameters",
        ),
        "session.input.attachment.list.v2": _Route(
            "_list_input_attachments",
            frozenset({"input_receipt_id", "owner_id", "session_id"}),
            "session.input.attachment.list.v2 has invalid parameters",
        ),
        "session.input.attachment.read.v2": _Route(
            "_read_input_attachment",
            frozenset({"attachment_id", "input_receipt_id", "owner_id", "session_id"}),
            "session.input.attachment.read.v2 has invalid parameters",
        ),
        "session.input.receipt.upsert.v2": _Route(
            "_upsert_input_receipt", frozenset({"receipt"}), "session.input.receipt.upsert.v2 requires receipt"
        ),
        "session.input.receipt.read.v2": _Route(
            "_read_input_receipt",
            frozenset({"client_request_id", "owner_id", "session_id"}),
            "session.input.receipt.read.v2 has invalid parameters",
        ),
        "session.input.recent.list.v2": _Route("_list_recent_input_receipts"),
        "session.input.receipts.list.v2": _Route("_list_session_input_receipts"),
        "session.input.export.list.v2": _Route(
            "_export_session_inputs",
            frozenset({"owner_id", "session_id", "after", "limit"}),
            "session.input.export.list.v2 has invalid parameters",
        ),
        "session.provider_facts.list.v2": _Route("_list_session_provider_facts"),
        "session.provider_facts.insert.v2": _Route("_insert_session_provider_facts"),
        "storage.session.rebuild_inputs.v2": _Route(
            "_read_render_rebuild_inputs", frozenset({"session_id"}), "storage.session.rebuild_inputs.v2 requires session_id"
        ),
        "storage.session.render_target.v2": _Route(
            "_read_render_ingest_target", frozenset({"session_id"}), "storage.session.render_target.v2 requires session_id"
        ),
        "render.shadow.candidates.v2": _Route(
            "_list_render_shadow_candidates", frozenset({"limit", "revision"}), "render.shadow.candidates.v2 requires limit and revision"
        ),
        "render.shadow.record.v2": _Route("_record_render_shadow", frozenset({"results"}), "render.shadow.record.v2 requires results"),
        "render.shadow.summary.v2": _Route("_render_shadow_summary", frozenset(), "render.shadow.summary.v2 accepts no parameters"),
        "storage.render.host_commit.v2": _Route(
            "_commit_host_render_objects",
            frozenset({"session_id", "generation_id", "parser_revision", "ordering_revision", "objects", "promote"}),
            "storage.render.host_commit.v2 has invalid parameters",
        ),
        "session.input.link_events.v2": _Route("_link_input_receipts_to_events"),
        "session.input.cancel.v2": _Route(
            "_cancel_input_receipt", frozenset({"receipt_id", "session_id"}), "session.input.cancel.v2 has invalid parameters"
        ),
        "session.input.steer.withdraw.v2": _Route(
            "_withdraw_refused_steer_receipt",
            frozenset({"delivery_request_id", "receipt_id", "session_id"}),
            "session.input.steer.withdraw.v2 has invalid parameters",
        ),
        "session.timeline.list.v2": _Route("_list_session_timeline"),
        "session.titles.search.v2": _Route("_search_session_titles"),
        "session.read.v2": _Route("_read_session"),
        "session.shadow_state.read.v2": _Route(
            "_read_shadow_session_state",
            frozenset({"owner_id", "session_id"}),
            "session.shadow_state.read.v2 requires session_id and owner_id",
        ),
        "session.shadow_state.read.batch.v2": _Route(
            "_read_shadow_sessions_state",
            frozenset({"owner_id", "session_ids"}),
            "session.shadow_state.read.batch.v2 requires session_ids and owner_id",
        ),
        "session.shadow_state.health.v2": _Route(
            "_read_shadow_session_state_health", frozenset({"owner_id"}), "session.shadow_state.health.v2 requires owner_id"
        ),
        "session.read.batch.v2": _Route("_read_sessions"),
        "session.preferences.update.v2": _Route("_update_session_preferences"),
        "session.active.list.v2": _Route(
            "_list_active_sessions", frozenset({"days_back", "limit", "observed_at"}), "session.active.list.v2 has invalid parameters"
        ),
        "deployment.read_consistency.v2": _Route(
            "_read_cutover_consistency", frozenset({"observed_at"}), "deployment.read_consistency.v2 requires observed_at"
        ),
        "session.prefix.resolve.v2": _Route(
            "_resolve_session_prefix", frozenset({"owner_id", "prefix"}), "session.prefix.resolve.v2 requires prefix and owner_id"
        ),
        "session.alias.resolve.v2": _Route(
            "_resolve_session_alias",
            frozenset({"owner_id", "provider_session_id"}),
            "session.alias.resolve.v2 requires provider_session_id and owner_id",
        ),
        "session.subagents.list.v2": _Route("_list_session_subagents"),
        "machine.enrollment.list.v2": _Route(
            "_list_machine_enrollments",
            frozenset({"include_tokenless", "owner_id"}),
            "machine.enrollment.list.v2 requires owner_id and include_tokenless",
        ),
        "machine.health.list.v2": _Route(
            "_list_machine_heartbeats",
            frozenset({"device_id", "include_tokenless", "limit", "owner_id", "recent_after"}),
            "machine.health.list.v2 has invalid parameters",
        ),
        "machine.activity.summary.v2": _Route(
            "_summarize_machine_activity",
            frozenset({"days_back", "owner_id", "utc_offset_minutes"}),
            "machine.activity.summary.v2 has invalid parameters",
        ),
        "session.provider_versions.summary.v2": _Route(
            "_summarize_provider_versions",
            frozenset({"days_back", "owner_id"}),
            "session.provider_versions.summary.v2 has invalid parameters",
        ),
        "machine.workspace.list.v2": _Route(
            "_list_machine_workspaces",
            frozenset({"days_back", "device_id", "limit", "owner_id"}),
            "machine.workspace.list.v2 has invalid parameters",
        ),
        "machine.models.list.v2": _Route(
            "_list_machine_models",
            frozenset({"device_id", "limit", "owner_id"}),
            "machine.models.list.v2 has invalid parameters",
        ),
        "session.provider_recency.list.v2": _Route(
            "_list_provider_recency",
            frozenset({"days_back", "owner_id"}),
            "session.provider_recency.list.v2 has invalid parameters",
        ),
        "backup.snapshot.create.v2": _Route(
            "_create_backup_snapshot", frozenset({"data_root", "output_dir"}), "backup.snapshot.create.v2 has invalid parameters"
        ),
        "storage.source_epoch.open.v2": _Route(
            "_open_source_epoch",
            frozenset(
                {
                    "machine_id",
                    "opaque_source_id",
                    "opened_at",
                    "predecessor_source_epoch",
                    "provider",
                    "range_kind",
                    "source_epoch",
                    "tenant_id",
                }
            ),
            "storage.source_epoch.open.v2 has invalid parameters",
        ),
        "storage.raw_object.commit.v2": _Route("_commit_raw_object"),
        "storage.source_epoch.manifest.v2": _Route(
            "_read_source_epoch_manifest",
            frozenset({"after_position", "limit", "source_epoch"}),
            "storage.source_epoch.manifest.v2 has invalid parameters",
        ),
        "storage.source_resume.read.v2": _Route(
            "_read_source_resume",
            frozenset({"machine_id", "sources", "tenant_id"}),
            "storage.source_resume.read.v2 has invalid parameters",
        ),
        "storage.source_epoch.precheck.v2": _Route(
            "_precheck_source_epoch",
            frozenset(
                {"machine_id", "opaque_source_id", "predecessor_source_epoch", "provider", "session_id", "source_epoch", "tenant_id"}
            ),
            "storage.source_epoch.precheck.v2 has invalid parameters",
        ),
        "storage.raw_object.exists.batch.v2": _Route(
            "_raw_objects_exist_batch", frozenset({"envelope_ids"}), "storage.raw_object.exists.batch.v2 requires envelope_ids"
        ),
        "storage.session.read.v2": _Route("_read_storage_session"),
        "storage.session.projector.read.v2": _Route(
            "_read_storage_session_for_projector", frozenset({"session_id"}), "storage.session.projector.read.v2 requires session_id"
        ),
        "storage.session.canary.lookup.v2": _Route(
            "_lookup_storage_canary_session",
            frozenset({"max_age_seconds", "observed_at"}),
            "storage.session.canary.lookup.v2 requires observed_at and max_age_seconds",
        ),
        "storage.session.title.candidates.v2": _Route("_list_storage_title_candidates"),
        "storage.session.title.complete.v2": _Route("_complete_storage_title"),
        "storage.session.title.fail.v2": _Route(
            "_fail_storage_title", frozenset({"failed_at", "reason", "session_id"}), "title failure has invalid parameters"
        ),
        "storage.session.title.dependency.reconcile.v2": _Route(
            "_reconcile_storage_title_dependency",
            frozenset({"credential_binding", "credential_generation", "model", "observed_at", "provider"}),
            "title dependency reconcile has invalid parameters",
        ),
        "storage.session.title.dependency.acquire.v2": _Route(
            "_acquire_storage_title_dependency",
            frozenset(
                {
                    "credential_binding",
                    "credential_generation",
                    "lease_seconds",
                    "model",
                    "observed_at",
                    "probe_token",
                    "provider",
                    "session_id",
                }
            ),
            "title dependency acquire has invalid parameters",
        ),
        "storage.session.title.dependency.fail.v2": _Route(
            "_fail_storage_title_dependency",
            frozenset(
                {
                    "credential_binding",
                    "credential_generation",
                    "failed_at",
                    "failure_class",
                    "model",
                    "probe_token",
                    "provider",
                    "reason",
                    "session_id",
                }
            ),
            "title dependency failure has invalid parameters",
        ),
        "storage.session.title.dependency.recover.v2": _Route(
            "_recover_storage_title_dependency",
            frozenset({"credential_binding", "credential_generation", "incident_id", "model", "probe_token", "provider", "recovered_at"}),
            "title dependency recovery has invalid parameters",
        ),
        "storage.session.title.dependency.health.v2": _Route(
            "_read_storage_title_dependency_health", frozenset(), "title dependency health takes no parameters"
        ),
        "storage.render.unserved.health.v2": _Route(
            "_read_unserved_render_health", frozenset(), "unserved render health takes no parameters"
        ),
        "storage.session.delete.v2": _Route(
            "_delete_storage_session",
            frozenset({"deleted_at", "deletion_id", "reason", "session_id"}),
            "storage.session.delete.v2 has invalid parameters",
        ),
        "storage.session.relinked_legacy.reconcile.v2": _Route(
            "_reconcile_relinked_legacy_session",
            frozenset({"observed_at", "session_id"}),
            "storage.session.relinked_legacy.reconcile.v2 has invalid parameters",
        ),
        "storage.session.legacy_twin.retire.v2": _Route(
            "_retire_legacy_twin_session",
            frozenset({"observed_at", "session_id", "twin_session_id", "window_seconds"}),
            "storage.session.legacy_twin.retire.v2 has invalid parameters",
        ),
        "storage.session.render_generation.restore.v2": _Route(
            "_restore_storage_render_generation",
            frozenset({"generation_id", "observed_at", "session_id"}),
            "storage.session.render_generation.restore.v2 has invalid parameters",
        ),
        "storage.session.timeline.list.v2": _Route(
            "_list_storage_sessions",
            frozenset({"before_last_activity_at", "before_session_id", "include_test", "limit", "owner_id", "project", "provider"}),
            "storage.session.timeline.list.v2 has invalid parameters",
        ),
        "storage.health.v2": _Route("_read_storage_health"),
        "tenant.funnel.facts.read.v2": _Route("_read_tenant_funnel_facts"),
        "storage.telemetry.summary.v2": _Route(
            "_read_storage_telemetry_summary", frozenset(), "storage.telemetry.summary.v2 takes no parameters"
        ),
        "storage.session.raw_manifest.v2": _Route(
            "_read_storage_session_raw_manifest",
            frozenset({"after_source_key", "limit", "owner_id", "session_id"}),
            "storage.session.raw_manifest.v2 has invalid parameters",
        ),
        "storage.session.raw_neighborhood.v2": _Route(
            "_read_storage_session_raw_neighborhood",
            frozenset({"envelope_id", "owner_id", "session_id"}),
            "storage.session.raw_neighborhood.v2 has invalid parameters",
        ),
        "storage.session.projector.raw_manifest.v2": _Route(
            "_read_storage_session_raw_manifest",
            frozenset({"after_source_key", "limit", "owner_id", "session_id"}),
            "storage.session.projector.raw_manifest.v2 has invalid parameters",
            (("projector", True),),
        ),
        "storage.session.render_manifest.v2": _Route("_read_storage_session_render_manifest"),
        "storage.session.turn_index.v2": _Route(
            "_read_storage_session_turn_index",
            frozenset({"owner_id", "session_id"}),
            "storage.session.turn_index.v2 has invalid parameters",
        ),
        "storage.session.render_objects.list.v2": _Route(
            "_list_storage_session_render_objects",
            frozenset({"after_object_id", "generation_id", "limit", "session_id", "snapshot_revision"}),
            "storage.session.render_objects.list.v2 has invalid parameters",
        ),
        "storage.session.render_objects.ids.v2": _Route(
            "_list_storage_session_render_object_ids",
            frozenset({"after_object_id", "generation_id", "limit", "session_id", "snapshot_revision"}),
            "storage.session.render_objects.ids.v2 has invalid parameters",
        ),
        "storage.session.render_objects.read.v2": _Route(
            "_read_storage_session_render_objects",
            frozenset({"generation_id", "object_ids", "session_id", "snapshot_revision"}),
            "storage.session.render_objects.read.v2 has invalid parameters",
        ),
        "storage.session.purge_manifest.v2": _Route(
            "_read_session_purge_manifest",
            frozenset({"after_key", "after_kind", "limit", "session_id"}),
            "storage.session.purge_manifest.v2 has invalid parameters",
        ),
        "storage.session.owned.list.v2": _Route(
            "_list_owned_sessions",
            frozenset({"after_session_id", "limit", "owner_id"}),
            "storage.session.owned.list.v2 has invalid parameters",
        ),
        "storage.session.semantic_projection.repair.v2": _Route(
            "_repair_storage_semantic_projection",
            frozenset({"generation_id", "objects", "observed_at", "owner_id", "session_id"}),
            "storage.session.semantic_projection.repair.v2 has invalid parameters",
        ),
        "storage.cursor.activity.repair.v2": _Route(
            "_repair_cursor_activity",
            frozenset(
                {
                    "dry_run",
                    "expected_last_activity_at",
                    "expected_started_at",
                    "now",
                    "session_id",
                    "source_last_activity_at",
                    "source_started_at",
                }
            ),
            "storage.cursor.activity.repair.v2 has invalid parameters",
        ),
        "storage.media.commit.v2": _Route("_commit_media_object"),
        "storage.media.read.v2": _Route(
            "_read_media_object",
            frozenset({"limit", "media_hash", "owner_id", "session_id"}),
            "storage.media.read.v2 has invalid parameters",
        ),
        "storage.media.exists.batch.v2": _Route(
            "_media_objects_exist_batch",
            frozenset({"media_hashes", "owner_id"}),
            "storage.media.exists.batch.v2 requires media_hashes and owner_id",
        ),
        "projector.state.advance.v2": _Route(
            "_advance_projector_state",
            frozenset({"desired_revision", "observed_at", "projector", "session_id"}),
            "projector.state.advance.v2 has invalid parameters",
        ),
        "projector.state.claim.v2": _Route(
            "_claim_projector_lag",
            frozenset({"claim_token", "lease_seconds", "limit", "now", "projector", "worker_id"}),
            "projector.state.claim.v2 has invalid parameters",
        ),
        "projector.state.complete.v2": _Route(
            "_complete_projector_claim",
            frozenset({"claim_token", "completed_at", "completed_revision", "projector", "session_id"}),
            "projector.state.complete.v2 has invalid parameters",
        ),
        "projector.state.fail.v2": _Route(
            "_fail_projector_claim",
            frozenset({"claim_token", "error_code", "error_message", "failed_at", "projector", "retry_at", "session_id"}),
            "projector.state.fail.v2 has invalid parameters",
        ),
        "projector.state.list_lag.v2": _Route(
            "_list_projector_lag",
            frozenset({"after_session_id", "limit", "projector"}),
            "projector.state.list_lag.v2 has invalid parameters",
        ),
        "projector.coverage.read.v2": _Route(
            "_read_projector_coverage", frozenset({"projector"}), "projector.coverage.read.v2 has invalid parameters"
        ),
        "projector.state.requeue.v2": _Route(
            "_requeue_projector_states",
            frozenset({"observed_at", "projector", "session_ids"}),
            "projector.state.requeue.v2 has invalid parameters",
        ),
        "projector.store.bind.v2": _Route(
            "_bind_projector_store",
            frozenset({"observed_at", "projector", "schema_generation", "store_id"}),
            "projector.store.bind.v2 has invalid parameters",
        ),
        "migration.run.summary.v2": _Route("_summarize_migration_run", frozenset({"run_id"}), "migration.run.summary.v2 requires run_id"),
    }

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
            writer = (
                self._writer_stats.close_admission()
                if request.method == "writer.admission.close.v2"
                else self._writer_stats.open_admission()
            )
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
            opened = self._writer_stats.open_admission()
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

    async def _authenticate_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        token_hash = request.params["token_hash"]
        if not isinstance(token_hash, str) or len(token_hash) != 64 or any(character not in "0123456789abcdef" for character in token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        assert self._store is not None
        result = await self._run_control_read_store(
            self._store.authenticate_device,
            token_hash=token_hash,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _get_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        user_id = request.params["user_id"]
        touch = request.params["touch_last_login"]
        if type(user_id) is not int or user_id <= 0:
            return self._error(request, "invalid_request", "user_id must be a positive integer")
        if type(touch) is not bool:
            return self._error(request, "invalid_request", "touch_last_login must be a boolean")
        assert self._store is not None
        # Resolve on the read pool always; take the writer only when a stamp is
        # actually owed. Routing on the flag meant an authenticated read held
        # the single writer for a write that never happened.
        result = await self._run_control_read_store(self._store.get_user, user_id=user_id, touch_last_login=touch)
        if result.pop("touch_due", False):
            stamped = await self._run_store(self._store.touch_user_login, user_id=user_id)
            result["changed"] = stamped["changed"]
            result["commit_seq"] = stamped["commit_seq"]
            if "user" in stamped:
                result["user"] = stamped["user"]
        return CatalogRpcResponse(id=request.id, result=result)

    async def _get_active_owner(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_control_read_store(self._store.get_active_owner),
        )

    async def _ensure_single_tenant_owner(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_string(params["email"], maximum=320) or not _is_string(params["provider"], maximum=64):
            return self._error(request, "invalid_request", "email and provider must be non-empty bounded strings")
        if params["provider_user_id"] is not None and not _is_string(params["provider_user_id"], maximum=255):
            return self._error(request, "invalid_request", "provider_user_id must be a non-empty string or null")
        assert self._store is not None
        result = await self._run_store(self._store.ensure_single_tenant_owner, allow_closed=True, **params)
        if conflict := result.get("conflict"):
            return self._error(
                request,
                "conflict",
                "single-tenant catalog invariant failed",
                details={"reason": conflict},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        token_hash = request.params["token_hash"]
        touch = request.params["touch_last_used"]
        interval = request.params["touch_interval_seconds"]
        if not _is_hash(token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        if type(touch) is not bool:
            return self._error(request, "invalid_request", "touch_last_used must be a boolean")
        if type(interval) is not int or not 0 <= interval <= 86_400:
            return self._error(request, "invalid_request", "touch_interval_seconds must be an integer from 0 through 86400")
        assert self._store is not None
        result = await self._run_control_read_store(
            self._store.resolve_device,
            token_hash=token_hash,
            touch_last_used=touch,
            touch_interval_seconds=interval,
        )
        token_id = result.pop("device_token_id", None)
        if result.pop("touch_due", False) and token_id is not None:
            # The stamp renews the token's idle expiry. Authenticating must never
            # fail or stall because the single writer is busy (bulk ingest holds
            # it for seconds): wait briefly for the stamp, and if the writer is
            # not free let it finish in the background.
            task = asyncio.create_task(self._stamp_device_token(token_id, interval))
            self._device_touch_tasks.add(task)
            task.add_done_callback(self._device_touch_tasks.discard)
            done, _pending = await asyncio.wait({task}, timeout=_DEVICE_TOUCH_WAIT_SECONDS)
            stamped = task.result() if task in done else None
            if stamped is not None:
                result["changed"] = stamped["changed"]
                result["commit_seq"] = stamped["commit_seq"]
                if stamped.get("last_used_at") is not None and isinstance(result.get("token"), dict):
                    result["token"]["last_used_at"] = stamped["last_used_at"]
        return CatalogRpcResponse(id=request.id, result=result)

    async def _stamp_device_token(self, token_id: str, interval: int) -> dict[str, Any] | None:
        try:
            return await self._run_store(self._store.touch_device_token, token_id=token_id, touch_interval_seconds=interval)
        except Exception:  # noqa: BLE001
            logger.debug("device token last_used stamp skipped", exc_info=True)
            return None

    async def _get_cp_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["cp_user_id"]) is not int or params["cp_user_id"] <= 0:
            return self._error(request, "invalid_request", "cp_user_id must be a positive integer")
        if not _is_string(params["email"], maximum=320):
            return self._error(request, "invalid_request", "email must contain 1 to 320 characters")
        if type(params["email_verified"]) is not bool:
            return self._error(request, "invalid_request", "email_verified must be a boolean")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        assert self._store is not None
        result = await self._run_control_read_store(self._store.get_cp_user, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_cp_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["cp_user_id"]) is not int or params["cp_user_id"] <= 0:
            return self._error(request, "invalid_request", "cp_user_id must be a positive integer")
        if not _is_string(params["email"], maximum=320):
            return self._error(request, "invalid_request", "email must contain 1 to 320 characters")
        if type(params["email_verified"]) is not bool:
            return self._error(request, "invalid_request", "email_verified must be a boolean")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        assert self._store is not None
        result = await self._run_store(self._store.resolve_cp_user, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "control-plane identity conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_local_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not _is_string(params["email"], maximum=320) or not _is_string(params["provider"], maximum=64):
            return self._error(request, "invalid_request", "email and provider must be non-empty bounded strings")
        if params["provider_user_id"] is not None and not _is_string(params["provider_user_id"], maximum=255):
            return self._error(request, "invalid_request", "provider_user_id must be a non-empty string or null")
        if params["role"] not in {"USER", "ADMIN"}:
            return self._error(request, "invalid_request", "role must be USER or ADMIN")
        for field in ("adopt_existing", "require_email_match", "promote_role"):
            if type(params[field]) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if params["max_users"] is not None and (type(params["max_users"]) is not int or params["max_users"] <= 0):
            return self._error(request, "invalid_request", "max_users must be a positive integer or null")
        assert self._store is not None
        result = await self._run_store(self._store.resolve_local_user, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "local identity conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _update_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["user_id"]) is not int or params["user_id"] <= 0:
            return self._error(request, "invalid_request", "user_id must be a positive integer")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        if params["prefs"] is not None and not isinstance(params["prefs"], dict):
            return self._error(request, "invalid_request", "prefs must be an object or null")
        mask = params["update_mask"]
        if (
            not isinstance(mask, list)
            or any(not isinstance(item, str) for item in mask)
            or len(mask) != len(set(mask))
            or not set(mask) <= {"display_name", "avatar_url", "prefs"}
        ):
            return self._error(request, "invalid_request", "update_mask must contain unique profile field names")
        assert self._store is not None
        result = await self._run_store(self._store.update_user, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_refresh(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["user_id"]) is not int or params["user_id"] <= 0 or not _is_hash(params["token_hash"]):
            return self._error(request, "invalid_request", "user_id or token_hash is invalid")
        if not _is_string(params["family_id"], maximum=64):
            return self._error(request, "invalid_request", "family_id must contain 1 to 64 characters")
        if params["parent_id"] is not None and (type(params["parent_id"]) is not int or params["parent_id"] <= 0):
            return self._error(request, "invalid_request", "parent_id must be a positive integer or null")
        try:
            for field in ("created_at", "absolute_expires_at", "idle_expires_at"):
                params[field] = _parse_datetime(params[field], field)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if not params["created_at"] < params["idle_expires_at"] <= params["absolute_expires_at"]:
            return self._error(request, "invalid_request", "refresh expiry ordering is invalid")
        assert self._store is not None
        result = await self._run_store(self._store.create_refresh_session, **params)
        if not_found := result.get("not_found"):
            return self._error(
                request,
                "conflict",
                "refresh session owner does not exist",
                details={"reason": f"{not_found}_not_found"},
            )
        if result.get("created") is False and result.get("exact_replay") is False:
            return self._error(
                request,
                "conflict",
                "token_hash already exists with different attributes",
                details={"reason": "token_hash_collision"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _rotate_refresh(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_hash(params["token_hash"]) or not _is_hash(params["next_token_hash"]):
            return self._error(request, "invalid_request", "refresh token hashes must be lowercase hexadecimal SHA-256 values")
        if params["token_hash"] == params["next_token_hash"]:
            return self._error(request, "invalid_request", "next_token_hash must differ from token_hash")
        if type(params["reuse_grace_seconds"]) is not int or not 0 <= params["reuse_grace_seconds"] <= 300:
            return self._error(request, "invalid_request", "reuse_grace_seconds must be an integer from 0 through 300")
        try:
            params["now"] = _parse_datetime(params["now"], "now")
            params["idle_expires_at"] = _parse_datetime(params["idle_expires_at"], "idle_expires_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if params["idle_expires_at"] <= params["now"]:
            return self._error(request, "invalid_request", "idle_expires_at must be after now")
        assert self._store is not None
        result = await self._run_store(self._store.rotate_refresh_session, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "refresh rotation conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _revoke_refresh_family(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"token_hash", "now"} or not _is_hash(request.params.get("token_hash")):
            return self._error(request, "invalid_request", "auth.refresh.revoke_family.v2 requires token_hash and now")
        try:
            now = _parse_datetime(request.params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.revoke_refresh_family, token_hash=request.params["token_hash"], now=now)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _revoke_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        token_id = request.params["token_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(token_id, str) or not token_id or len(token_id) > 255:
            return self._error(request, "invalid_request", "token_id must be a non-empty string")
        assert self._store is not None
        result = await self._run_store(
            self._store.revoke_device,
            owner_id=owner_id,
            token_id=token_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        token_id = request.params["token_id"]
        device_id = request.params["device_id"]
        token_hash = request.params["token_hash"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            parsed_token_id = uuid.UUID(token_id) if isinstance(token_id, str) else None
        except ValueError:
            parsed_token_id = None
        if parsed_token_id is None or str(parsed_token_id) != token_id:
            return self._error(request, "invalid_request", "token_id must be a canonical UUID")
        if not isinstance(device_id, str) or not device_id or len(device_id) > 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if not isinstance(token_hash, str) or len(token_hash) != 64 or any(character not in "0123456789abcdef" for character in token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.create_device,
            owner_id=owner_id,
            token_id=token_id,
            device_id=device_id,
            token_hash=token_hash,
        )
        if result.get("exact_replay") is False and result.get("token_id") == token_id and result.get("created") is False:
            return self._error(request, "conflict", "token_id already exists with different attributes")
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "device token limit reached")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_devices(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        include_revoked = request.params["include_revoked"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_revoked) is not bool:
            return self._error(request, "invalid_request", "include_revoked must be a boolean")
        assert self._store is not None
        result = await self._run_store(
            self._store.list_devices,
            owner_id=owner_id,
            include_revoked=include_revoked,
        )
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "device token list exceeds the catalog bound")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_machine_heartbeat(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"heartbeat", "managed_leases", "managed_leases_present", "owner_id"}
        if not required <= set(request.params) or set(request.params) - required - {"machine_evidence"}:
            return self._error(request, "invalid_request", "machine.heartbeat.apply.v2 has invalid parameters")
        heartbeat = request.params["heartbeat"]
        # Evidence is optional bulk data the reducer consumes; its content is
        # validated inside the reducer so a bad payload costs evidence, never
        # liveness.
        evidence = request.params.get("machine_evidence")
        leases = request.params["managed_leases"]
        snapshot_present = request.params["managed_leases_present"]
        owner_id = request.params["owner_id"]
        if not isinstance(heartbeat, dict):
            return self._error(request, "invalid_request", "heartbeat must be an object")
        # Evidence is bulk data the reducer consumes; its content is validated
        # inside the reducer so a bad payload costs evidence, never liveness.
        if evidence is not None and not isinstance(evidence, dict):
            return self._error(request, "invalid_request", "machine_evidence must be an object or null")
        if not isinstance(leases, list) or len(leases) > 512:
            return self._error(request, "invalid_request", "managed_leases must contain at most 512 rows")
        if type(snapshot_present) is not bool:
            return self._error(request, "invalid_request", "managed_leases_present must be a boolean")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer or null")
        try:
            parsed_heartbeat = _validate_heartbeat_stamp(heartbeat)
            parsed_leases = [_validate_managed_lease(row) for row in leases]
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Validating evidence is CPU work with no catalog state; doing it here
        # keeps it out of the single writer's hold.
        prepared_evidence = await asyncio.to_thread(prepare_heartbeat_evidence, evidence)
        result = await self._run_store(
            self._store.apply_machine_heartbeat,
            heartbeat=parsed_heartbeat,
            machine_evidence=evidence,
            prepared_evidence=prepared_evidence,
            managed_leases=parsed_leases,
            managed_leases_present=snapshot_present,
            owner_id=owner_id,
        )
        if result.get("idempotency_conflict") is True:
            return self._error(
                request,
                "conflict",
                "heartbeat idempotency identity was reused with different content",
                details={"reason": "idempotency_conflict"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_notification_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["client_id"], str) or not 8 <= len(params["client_id"]) <= 128:
            return self._error(request, "invalid_request", "client_id must contain 8 to 128 characters")
        if params["client_type"] != "web":
            return self._error(request, "invalid_request", "client_type is not recognized")
        if type(params["visible"]) is not bool:
            return self._error(request, "invalid_request", "visible must be a boolean")
        for field, maximum in (("route", 512), ("session_id", 80)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or at most {maximum} characters")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_notification_presence, **params)
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "presence identity was reused with different content")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reclassify_session_origin(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        allowed = {"observed_at", "origin_kind", "session_id", "subagent_parent_session_id", "subagent_run_id"}
        required = {"observed_at", "origin_kind", "session_id"}
        if not required.issubset(params) or not set(params).issubset(allowed):
            return self._error(request, "invalid_request", "catalogd.session.reclassify_origin.v2 has invalid parameters")
        if not isinstance(params["session_id"], str) or not params["session_id"]:
            return self._error(request, "invalid_request", "session_id must be a non-empty string")
        if params["origin_kind"] not in ("hatch_automation", "test_or_canary"):
            return self._error(request, "invalid_request", "origin_kind must be hatch_automation or test_or_canary")
        parent_sid = params.get("subagent_parent_session_id")
        if parent_sid is not None:
            try:
                params["subagent_parent_session_id"] = str(_canonical_uuid(parent_sid, "subagent_parent_session_id"))
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        run_id = params.get("subagent_run_id")
        if run_id is not None and (not isinstance(run_id, str) or len(run_id) > 255):
            return self._error(request, "invalid_request", "subagent_run_id must be a bounded string")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reclassify_session_origin, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _set_device_automation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not params["device_id"].strip():
            return self._error(request, "invalid_request", "device_id must be a non-empty string")
        if type(params["automation"]) is not bool:
            return self._error(request, "invalid_request", "automation must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.set_device_automation, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_session_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not isinstance(params["session_id"], str) or not params["session_id"]:
            return self._error(request, "invalid_request", "session_id must be a non-empty string")
        if type(params["system_hidden"]) is not bool:
            return self._error(request, "invalid_request", "system_hidden must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_session_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_all_session_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["apply"]) is not bool:
            return self._error(request, "invalid_request", "apply must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_all_session_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_visible_notification_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            threshold = _parse_datetime(request.params["threshold"], "threshold")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.recent_visible_web_presence,
            owner_id=owner_id,
            threshold=threshold,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_machine_presence_policy(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_machine_presence_policy, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_machine_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["state"] not in {"active", "idle_5m", "idle_10m", "locked", "unknown"}:
            return self._error(request, "invalid_request", "machine presence state is invalid")
        idle_seconds = params["idle_seconds"]
        if idle_seconds is not None and (type(idle_seconds) is not int or not 0 <= idle_seconds <= 86_400):
            return self._error(request, "invalid_request", "idle_seconds is invalid")
        try:
            params["device_id"] = bounded_text(params["device_id"], "device_id", 255)
            params["source"] = bounded_text(params["source"], "source", 64)
            params["measured_at"] = _parse_datetime(params["measured_at"], "measured_at")
            params["received_at"] = _parse_datetime(params["received_at"], "received_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_machine_presence, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_apns_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["platform"] not in {"ios", "ios_widget"} or params["push_environment"] not in {
            "sandbox",
            "production",
        }:
            return self._error(request, "invalid_request", "APNs platform or environment is invalid")
        try:
            params["registration_id"] = str(_canonical_uuid(params["registration_id"], "registration_id"))
            params["device_token"] = bounded_text(params["device_token"], "device_token", 255)
            if params["app_build_id"] is not None:
                params["app_build_id"] = bounded_text(params["app_build_id"], "app_build_id", 255)
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_apns_device, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_apns_live_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["push_environment"] not in {"sandbox", "production"}:
            return self._error(request, "invalid_request", "APNs environment is invalid")
        try:
            params["registration_id"] = str(_canonical_uuid(params["registration_id"], "registration_id"))
            params["session_id"] = str(_canonical_uuid(params["session_id"], "session_id"))
            params["activity_id"] = bounded_text(params["activity_id"], "activity_id", 255)
            params["push_token"] = bounded_text(params["push_token"], "push_token", 255)
            if params["app_build_id"] is not None:
                params["app_build_id"] = bounded_text(params["app_build_id"], "app_build_id", 255)
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_apns_live_activity, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _end_apns_live_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            activity_id = bounded_text(request.params["activity_id"], "activity_id", 255)
            ended_at = _parse_datetime(request.params["ended_at"], "ended_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.end_apns_live_activity,
            owner_id=owner_id,
            activity_id=activity_id,
            ended_at=ended_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_directed_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["reply_to_id"] is not None and (type(params["reply_to_id"]) is not int or params["reply_to_id"] <= 0):
            return self._error(request, "invalid_request", "reply_to_id must be a positive integer or null")
        try:
            params["source_session_id"] = str(_canonical_uuid(params["source_session_id"], "source_session_id"))
            params["target_session_id"] = str(_canonical_uuid(params["target_session_id"], "target_session_id"))
            params["text"] = bounded_text(params["text"], "text", 4_000)
            params["client_request_id"] = bounded_text(params["client_request_id"], "client_request_id", 64)
            params["created_at"] = _parse_datetime(params["created_at"], "created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.create_directed_input, lane=INTERACTIVE, **params)
        if result.get("idempotency_conflict"):
            return self._error(request, "conflict", "client_request_id was reused with different content")
        if reason := result.get("invalid"):
            return self._error(request, "invalid_request", "directed input is invalid", details={"reason": reason})
        if missing := result.get("not_found"):
            return self._error(request, "not_found", f"{missing} not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _link_directed_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(params["directed_input_id"]) is not int or params["directed_input_id"] <= 0:
            return self._error(request, "invalid_request", "directed_input_id must be a positive integer")
        try:
            params["input_receipt_id"] = str(_canonical_uuid(params["input_receipt_id"], "input_receipt_id"))
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.link_directed_input_receipt, lane=INTERACTIVE, **params)
        if missing := result.get("not_found"):
            return self._error(request, "not_found", f"{missing} not found for owner")
        if result.get("conflict"):
            return self._error(request, "conflict", "directed input already references another receipt")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_directed_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["direction"] not in {"inbound", "outbound", "all"}:
            return self._error(request, "invalid_request", "direction must be inbound, outbound, or all")
        if type(params["after_id"]) is not int or params["after_id"] < 0:
            return self._error(request, "invalid_request", "after_id must be a non-negative integer")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be between 1 and 200")
        try:
            params["session_id"] = str(_canonical_uuid(params["session_id"], "session_id"))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.list_directed_inputs, **params)
        if not result.get("found"):
            return self._error(request, "not_found", "session not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_directed_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        directed_input_id = request.params["directed_input_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(directed_input_id) is not int or directed_input_id <= 0:
            return self._error(request, "invalid_request", "directed_input_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_directed_input,
            owner_id=owner_id,
            directed_input_id=directed_input_id,
        )
        if not result.get("found"):
            return self._error(request, "not_found", "directed input not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_session_runtime(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        from pydantic import ValidationError

        from zerg.services.session_runtime import CATALOG_RUNTIME_APPLY_LIMIT
        from zerg.services.session_runtime import RuntimeEventIngest

        raw_events = request.params["events"]
        if not isinstance(raw_events, list) or not 1 <= len(raw_events) <= CATALOG_RUNTIME_APPLY_LIMIT:
            return self._error(
                request,
                "invalid_request",
                f"events must contain 1 through {CATALOG_RUNTIME_APPLY_LIMIT} rows",
            )

        try:
            events = [RuntimeEventIngest.model_validate(item) for item in raw_events]
        except ValidationError as exc:
            return self._error(
                request,
                "invalid_request",
                "runtime event validation failed",
                details={"error_count": len(exc.errors())},
            )
        assert self._store is not None
        result = await self._run_store(self._store.apply_session_runtime, events=events)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_control_command_result(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        device_id = request.params["device_id"]
        message = request.params["message"]
        if type(owner_id) is not int or owner_id < 0:
            return self._error(request, "invalid_request", "owner_id must be a non-negative integer")
        if not _is_string(device_id, maximum=255):
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        try:
            normalized_message = _validate_control_command_result(message)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.apply_control_command_result,
            owner_id=owner_id,
            device_id=device_id,
            message=normalized_message,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_control_grant(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        session_id = params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        for field, maximum in (("device_id", 255), ("provider", 64)):
            if not _is_string(params[field], maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must contain 1 to {maximum} characters")
        if params["capability"] not in {"send", "interrupt", "terminate"}:
            return self._error(request, "invalid_request", "capability is not recognized")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_control_grant, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _prepare_control_command(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        for field in ("operation_id", "session_id"):
            value = params[field]
            try:
                parsed = uuid.UUID(value) if isinstance(value, str) else None
            except ValueError:
                parsed = None
            if parsed is None or str(parsed) != value:
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field, maximum in (("device_id", 255), ("provider", 64), ("command_type", 64), ("command_id", 96)):
            if not _is_string(params[field], maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must contain 1 to {maximum} characters")
        if params["capability"] not in {"send", "interrupt", "terminate"}:
            return self._error(request, "invalid_request", "capability is not recognized")
        if not isinstance(params["request_payload"], dict):
            return self._error(request, "invalid_request", "request_payload must be an object")
        if type(params["timeout_secs"]) is not int or not 1 <= params["timeout_secs"] <= 300:
            return self._error(request, "invalid_request", "timeout_secs must be an integer from 1 through 300")
        assert self._store is not None
        result = await self._run_store(self._store.prepare_control_command, lane=INTERACTIVE, **params)
        if result.get("reason") == "idempotency_conflict":
            return self._error(request, "conflict", "command_id was reused with different attributes")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_control_operation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        operation_id = request.params["operation_id"]
        try:
            parsed = uuid.UUID(operation_id) if isinstance(operation_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != operation_id:
            return self._error(request, "invalid_request", "operation_id must be a canonical UUID")
        status = request.params["status"]
        if status not in {"succeeded", "failed", "timed_out"}:
            return self._error(request, "invalid_request", "status is not terminal")
        result_payload = request.params["result"]
        error_payload = request.params["error"]
        if result_payload is not None and not isinstance(result_payload, dict):
            return self._error(request, "invalid_request", "result must be an object or null")
        if error_payload is not None and not isinstance(error_payload, dict):
            return self._error(request, "invalid_request", "error must be an object or null")
        assert self._store is not None
        result = await self._run_store(
            self._store.finish_control_operation,
            operation_id=operation_id,
            status=status,
            result=result_payload,
            error=error_payload,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_console_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session"} or not isinstance(request.params["session"], dict):
            return self._error(request, "invalid_request", "session.console.create.v2 requires session")
        data = dict(request.params["session"])
        required = {"session_id", "thread_id", "owner_id", "provider", "device_id", "cwd", "started_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console session is missing required fields")
        try:
            uuid.UUID(str(data["session_id"]))
            uuid.UUID(str(data["thread_id"]))
            data["started_at"] = _parse_datetime(data["started_at"], "console session.started_at")
        except ValueError:
            return self._error(request, "invalid_request", "console session ids must be UUIDs")
        if type(data["owner_id"]) is not int or data["owner_id"] <= 0:
            return self._error(request, "invalid_request", "console session owner_id must be positive")
        for field in ("provider", "device_id", "cwd"):
            if not _is_string(data[field], maximum=1024):
                return self._error(request, "invalid_request", f"console session {field} is invalid")
        assert self._store is not None
        result = await self._run_store(self._store.create_console_session, data=data)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_branch_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"branch"} or not isinstance(request.params["branch"], dict):
            return self._error(request, "invalid_request", "session.branch.create.v2 requires branch")
        data = dict(request.params["branch"])
        required = {
            "parent_session_id",
            "session_id",
            "thread_id",
            "owner_id",
            "message",
            "client_request_id",
            "created_at",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "branch is missing required fields")
        try:
            for field in ("parent_session_id", "session_id", "thread_id"):
                uuid.UUID(str(data[field]))
            data["created_at"] = _parse_datetime(data["created_at"], "branch.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.create_branch_session, data=data))

    async def _create_continuation_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"continuation"} or not isinstance(request.params["continuation"], dict):
            return self._error(request, "invalid_request", "session.continuation.create.v2 requires continuation")
        data = dict(request.params["continuation"])
        required = {
            "parent_session_id",
            "session_id",
            "thread_id",
            "owner_id",
            "target_device_id",
            "target_cwd",
            "message",
            "client_request_id",
            "created_at",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "continuation is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "continuation owner_id must be an integer")
        if not _is_string(data.get("message"), maximum=200_000):
            return self._error(request, "invalid_request", "continuation message is invalid")
        if not _is_string(data.get("client_request_id"), maximum=255):
            return self._error(request, "invalid_request", "continuation client_request_id is invalid")
        for field in ("target_device_id", "target_cwd"):
            if not _is_string(data[field], maximum=1024):
                return self._error(request, "invalid_request", f"continuation {field} is invalid")
        mechanism = str(data.get("mechanism") or "handoff_brief")
        if mechanism not in {"native_fork", "handoff_brief"}:
            return self._error(request, "invalid_request", "continuation mechanism must be native_fork or handoff_brief")
        for field in ("parent_session_id", "session_id", "thread_id"):
            if not _is_canonical_uuid(data[field]):
                return self._error(request, "invalid_request", f"continuation {field} must be a canonical UUID")
        try:
            data["created_at"] = _parse_datetime(data["created_at"], "continuation.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.create_continuation_session, data=data))

    async def _lookup_continuation_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"lookup"} or not isinstance(request.params["lookup"], dict):
            return self._error(request, "invalid_request", "session.continuation.lookup.v2 requires lookup")
        data = dict(request.params["lookup"])
        required = {"parent_session_id", "owner_id", "client_request_id", "target_device_id", "message"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "lookup is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "lookup.owner_id must be an integer")
        if not _is_canonical_uuid(data["parent_session_id"]):
            return self._error(request, "invalid_request", "lookup.parent_session_id must be a canonical UUID")
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.lookup_continuation_by_request_id, data=data))

    async def _fallback_continuation_to_brief(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"fallback"} or not isinstance(request.params["fallback"], dict):
            return self._error(request, "invalid_request", "session.continuation.fallback_brief.v2 requires fallback")
        data = dict(request.params["fallback"])
        required = {"session_id", "owner_id", "message", "provider_prompt_prefix", "client_request_id", "created_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "fallback is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "fallback.owner_id must be an integer")
        if not _is_canonical_uuid(data["session_id"]):
            return self._error(request, "invalid_request", "fallback.session_id must be a canonical UUID")
        try:
            data["created_at"] = _parse_datetime(data["created_at"], "fallback.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.fallback_continuation_to_brief, data=data))

    async def _enqueue_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"turn"} or not isinstance(request.params["turn"], dict):
            return self._error(request, "invalid_request", "session.console.turn.enqueue.v2 requires turn")
        data = dict(request.params["turn"])
        required = {"session_id", "owner_id", "message", "client_request_id", "created_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console turn is missing required fields")
        if "model" in data and data["model"] is not None and (not isinstance(data["model"], str) or len(data["model"]) > 255):
            return self._error(request, "invalid_request", "console turn model must be a string of at most 255 characters or null")
        if data.get("intent", "auto") not in {"auto", "follow_up"}:
            return self._error(request, "invalid_request", "console turn intent must be auto or follow_up")
        try:
            uuid.UUID(str(data["session_id"]))
            data["created_at"] = _parse_datetime(data["created_at"], "console turn.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id, result=await self._run_store(self._store.enqueue_console_turn, lane=INTERACTIVE, data=data)
        )

    async def _read_current_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not request.params.get("session_id") or request.params.get("owner_id") is None:
            return self._error(request, "invalid_request", "session.console.turn.current.v2 requires session_id and owner_id")
        try:
            uuid.UUID(str(request.params["session_id"]))
            owner_id = int(request.params["owner_id"])
        except (TypeError, ValueError):
            return self._error(request, "invalid_request", "console turn current identity is invalid")
        if owner_id <= 0:
            return self._error(request, "invalid_request", "console turn current owner_id must be positive")
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_store(
                self._store.read_current_console_turn,
                session_id=str(request.params["session_id"]),
                owner_id=owner_id,
            ),
        )

    async def _list_starting_console_turns_for_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            owner_id = int(request.params["owner_id"])
        except (TypeError, ValueError):
            return self._error(request, "invalid_request", "console turn owner_id is invalid")
        device_id = request.params["device_id"]
        if owner_id <= 0 or not _is_string(device_id, maximum=255):
            return self._error(request, "invalid_request", "console turn device identity is invalid")
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_store(
                self._store.list_starting_console_turns_for_device,
                owner_id=owner_id,
                device_id=str(device_id),
            ),
        )

    async def _update_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"turn"} or not isinstance(request.params["turn"], dict):
            return self._error(request, "invalid_request", "session.console.turn.update.v2 requires turn")
        data = dict(request.params["turn"])
        required = {
            "run_id",
            "state",
            "updated_at",
            "owner_id",
            "session_id",
            "thread_id",
            "provider",
            "device_id",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console turn update is missing required fields")
        try:
            data["owner_id"] = int(data["owner_id"])
            if data.get("turn_id") is not None:
                uuid.UUID(str(data["turn_id"]))
            uuid.UUID(str(data["session_id"]))
            uuid.UUID(str(data["thread_id"]))
            uuid.UUID(str(data["run_id"]))
            data["updated_at"] = _parse_datetime(data["updated_at"], "console turn.updated_at")
        except (TypeError, ValueError) as exc:
            return self._error(request, "invalid_request", str(exc))
        if data["owner_id"] <= 0:
            return self._error(request, "invalid_request", "console turn owner_id must be positive")
        for field, maximum in (("provider", 64), ("device_id", 255)):
            if not _is_string(data[field], maximum=maximum):
                return self._error(request, "invalid_request", f"console turn {field} is invalid")
        if data["state"] not in {"starting", "active", "completed", "failed", "cancelled"}:
            return self._error(request, "invalid_request", "console turn state is invalid")
        if data.get("expected_state") is not None and data["expected_state"] not in {
            "starting",
            "active",
            "draining",
        }:
            return self._error(request, "invalid_request", "console turn expected_state is invalid")
        if data.get("error_code") is not None and (
            not isinstance(data["error_code"], str) or not data["error_code"].strip() or len(data["error_code"]) > 64
        ):
            return self._error(request, "invalid_request", "console turn error_code is invalid")
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.update_console_turn, data=data))

    async def _create_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            launch = _validate_local_launch_rpc(request.params["launch"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.create_local_launch, launch=launch)
        conflict = str(result.get("conflict") or "").strip()
        if conflict:
            message = str(result.get("message") or conflict).strip()
            return self._error(request, "conflict", message, details={"reason": conflict})
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "local launch identity was reused with different attributes")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resume_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            resume = _validate_local_resume_rpc(request.params["resume"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.resume_local_launch, resume=resume)
        conflict = str(result.get("conflict") or "").strip()
        if conflict:
            message = str(result.get("message") or conflict).strip()
            return self._error(request, "conflict", message, details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            outcome = _validate_local_launch_outcome_rpc(request.params["outcome"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.finish_local_launch, outcome=outcome)
        if result.get("found") is not True:
            return self._error(request, "not_found", "local launch was not found")
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "local launch outcome conflicts with durable launch state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _register_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            interaction = _validate_interaction_registration(request.params["interaction"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.register_interaction, interaction=interaction)
        if result.get("found_session") is not True:
            return self._error(
                request,
                "conflict",
                "interaction session was not found",
                details={"reason": "session_not_found"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_interactions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        status_value = request.params["status"]
        limit = request.params["limit"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if status_value is not None and status_value not in {"pending", "resolved", "rejected", "failed", "expired"}:
            return self._error(request, "invalid_request", "status is not recognized")
        if type(limit) is not int or not 1 <= limit <= 20:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 20")
        assert self._store is not None
        await self._run_store(self._store.expire_due_interactions, now=datetime.now(UTC), session_id=session_id)
        result = await self._run_store(
            self._store.list_interactions,
            session_id=session_id,
            status=status_value,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "session_id and interaction_id must be canonical UUIDs")
        if params["status"] not in {"resolved", "rejected", "failed", "expired"}:
            return self._error(request, "invalid_request", "status must be terminal")
        if not isinstance(params["response_payload"], dict):
            return self._error(request, "invalid_request", "response_payload must be an object")
        if len(str(params["response_payload"]).encode("utf-8")) > 512 * 1024:
            return self._error(request, "invalid_request", "response_payload is too large")
        if params["response_text"] is not None and (
            not isinstance(params["response_text"], str) or len(params["response_text"].encode("utf-8")) > 64 * 1024
        ):
            return self._error(request, "invalid_request", "response_text must be null or at most 64 KiB")
        try:
            params["resolved_at"] = _parse_datetime(params["resolved_at"], "resolved_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.resolve_interaction, lane=INTERACTIVE, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _expire_due_interactions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if "now" not in request.params or set(request.params) - {"now", "session_id", "dry_run"}:
            return self._error(request, "invalid_request", "interaction.expire_due.v2 requires now and optional session_id, dry_run")
        session_id = request.params.get("session_id")
        dry_run = request.params.get("dry_run", False)
        if session_id is not None and not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(dry_run) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        try:
            now = _parse_datetime(request.params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.expire_due_interactions, now=now, session_id=session_id, dry_run=dry_run)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_cursor_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID and dry_run a boolean")
        try:
            for field in ("expected_started_at", "source_started_at", "expected_last_activity_at", "source_last_activity_at", "now"):
                params[field] = _parse_datetime(params[field], field)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.repair_cursor_activity, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_expire_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "session_id and interaction_id must be canonical UUIDs")
        for field in ("expected_source", "expected_reply_transport"):
            if not _is_string(params[field], maximum=64):
                return self._error(request, "invalid_request", f"{field} must be a non-empty string")
        if type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        try:
            params["expected_updated_at"] = _parse_datetime(params["expected_updated_at"], "expected_updated_at")
            params["now"] = _parse_datetime(params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.repair_expire_interaction, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_codex_launch_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        fingerprint = params["expected_fingerprint"]
        if params["dry_run"]:
            if fingerprint is not None:
                return self._error(request, "invalid_request", "dry-run must not include expected_fingerprint")
        elif not isinstance(fingerprint, str) or re.fullmatch(r"[0-9a-f]{64}", fingerprint) is None:
            return self._error(request, "invalid_request", "apply requires the fingerprint from dry-run")
        assert self._store is not None
        result = await self._run_store(self._store.repair_codex_launch_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_interaction_decision(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if (params["interaction_id"] is None) == (params["request_key"] is None):
            return self._error(request, "invalid_request", "provide exactly one interaction_id or request_key")
        if params["interaction_id"] is not None and not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "interaction_id must be a canonical UUID")
        if params["request_key"] is not None and not _is_string(params["request_key"], maximum=255):
            return self._error(request, "invalid_request", "request_key must contain 1 to 255 characters")
        assert self._store is not None
        await self._run_store(self._store.expire_due_interactions, now=datetime.now(UTC), session_id=params["session_id"])
        result = await self._run_read_store(self._store.read_interaction_decision, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_queued_input_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        # Recovery polling is background maintenance. Keep it off the scarce
        # interactive lane so a stuck recovery pass cannot reject user reads.
        result = await self._run_projector_read_store(self._store.list_queued_input_sessions, limit=limit)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _sweep_stale_delivering_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 500:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 500")
        assert self._store is not None
        result = await self._run_store(self._store.sweep_stale_delivering_inputs, limit=limit)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _claim_queued_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        delivery_request_id = request.params["delivery_request_id"]
        if not _is_string(delivery_request_id, maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.claim_queued_input,
            session_id=session_id,
            delivery_request_id=delivery_request_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session_input_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        session_id = request.params["session_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_session_activity,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_queued_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        receipt_id = request.params["receipt_id"]
        try:
            parsed = uuid.UUID(receipt_id) if isinstance(receipt_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != receipt_id:
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        delivery_request_id = request.params["delivery_request_id"]
        if not _is_string(delivery_request_id, maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        status = request.params["status"]
        # "queued" returns a claimed receipt to the queue after a transient
        # transport failure, so a disconnected machine makes delivery late
        # rather than losing the input.
        if status not in {"delivered", "failed", "queued"}:
            return self._error(request, "invalid_request", "status must be delivered, failed, or queued")
        error = request.params["error"]
        if error is not None and (not isinstance(error, str) or not error or len(error) > 500):
            return self._error(request, "invalid_request", "error must be null or contain 1 to 500 characters")
        # The transcript event the Machine Agent says a delivered send became.
        durable_event_id = request.params["durable_event_id"]
        if durable_event_id is not None and (status != "delivered" or not _is_string(durable_event_id, maximum=128)):
            return self._error(
                request, "invalid_request", "durable_event_id must be null or, for a delivered send, contain 1 to 128 characters"
            )
        assert self._store is not None
        result = await self._run_store(
            self._store.finish_queued_input,
            receipt_id=receipt_id,
            delivery_request_id=delivery_request_id,
            status=status,
            error=error,
            durable_event_id=durable_event_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            receipt = _validate_input_receipt(request.params["receipt"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_input_receipt, lane=INTERACTIVE, receipt=receipt)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_input_attachment(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        allow_unbound = request.params["allow_unbound"]
        if type(allow_unbound) is not bool:
            return self._error(request, "invalid_request", "allow_unbound must be a boolean")
        try:
            attachment = _validate_input_attachment(request.params["attachment"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.create_input_attachment,
            attachment=attachment,
            allow_unbound=allow_unbound,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _delete_input_attachments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_store(
            self._store.delete_input_attachments,
            owner_id=owner_id,
            session_id=request.params["session_id"],
            input_receipt_id=request.params["input_receipt_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_input_attachments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if type(request.params["owner_id"]) is not int or request.params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_input_attachments, **request.params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_input_attachment(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if type(request.params["owner_id"]) is not int or request.params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id", "attachment_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_input_attachment, **request.params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        session_id = request.params["session_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        client_request_id = request.params["client_request_id"]
        if not _is_string(client_request_id, maximum=255):
            return self._error(request, "invalid_request", "client_request_id must contain 1 to 255 characters")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_input_receipt,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id=client_request_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_recent_input_receipts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.recent.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_recent_input_receipts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_input_receipts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.receipts.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_input_receipts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _export_session_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 500:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 500")
        after = params["after"]
        if after is not None:
            if not (isinstance(after, list) and len(after) == 2 and all(_is_string(value, maximum=255) for value in after)):
                return self._error(request, "invalid_request", "after must be null or [created_at, id]")
            try:
                datetime.fromisoformat(after[0])
            except ValueError:
                return self._error(request, "invalid_request", "after[0] must be an ISO timestamp")
        assert self._store is not None
        result = await self._run_read_store(self._store.export_session_inputs, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_provider_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.provider_facts.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_provider_facts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_render_rebuild_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_render_rebuild_inputs, session_id=request.params["session_id"])
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_render_ingest_target(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_render_ingest_target, session_id=request.params["session_id"])
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_render_shadow_candidates(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be between 1 and 100")
        revision = request.params["revision"]
        if revision is not None and (not isinstance(revision, str) or not 0 < len(revision) <= 128):
            return self._error(request, "invalid_request", "revision must be null or a short string")
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.list_render_shadow_candidates, limit=limit, revision=revision)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _record_render_shadow(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        from zerg.catalogd.store_mixins.render_shadow import SHADOW_OUTCOMES

        results = request.params["results"]
        required = {"envelope_id", "session_id", "provider", "source_epoch", "range_start", "outcome", "normalizer_revision"}
        if (
            not isinstance(results, list)
            or len(results) > 5_000
            or not all(
                isinstance(item, dict)
                and required <= set(item)
                and item["outcome"] in SHADOW_OUTCOMES
                and all(isinstance(item[key], str) for key in required - {"range_start"})
                and type(item["range_start"]) is int
                and (item.get("elapsed_us") is None or type(item["elapsed_us"]) is int)
                and (item.get("detail") is None or isinstance(item["detail"], str))
                for item in results
            )
        ):
            return self._error(request, "invalid_request", "render.shadow.record.v2 results are invalid")
        assert self._store is not None
        result = await self._run_store(self._store.record_render_shadow, lane=DERIVED, results=tuple(results))
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_host_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """Render objects the Runtime Host built from raw, into a host generation."""
        params = request.params
        try:
            session_id = str(_canonical_uuid(params["session_id"], "session_id"))
            generation_id = str(_canonical_uuid(params["generation_id"], "generation_id"))
            parser_revision = canonical_text(params["parser_revision"], field="parser_revision", maximum_bytes=128)
            ordering_revision = canonical_text(params["ordering_revision"], field="ordering_revision", maximum_bytes=128)
            if type(params["promote"]) is not bool:
                raise ValueError("promote must be a boolean")
            items = params["objects"]
            if not isinstance(items, list) or len(items) > 1_000:
                raise ValueError("objects must hold at most 1000 render manifests")
            objects = []
            for item in items:
                if not isinstance(item, dict) or not _is_hash(item.get("source_envelope_id")):
                    raise ValueError("each object needs a source_envelope_id")
                manifest = {key: value for key, value in item.items() if key != "source_envelope_id"}
                manifest.update(generation_id=generation_id, parser_revision=parser_revision, ordering_revision=ordering_revision)
                validated = _validate_render_manifest(manifest, render_state="ready")
                assert validated is not None
                if validated.get("render_source") is None:
                    raise ValueError("a host commit object names its render_source")
                validated["source_envelope_id"] = item["source_envelope_id"]
                objects.append(validated)
        except (KeyError, ValueError) as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.commit_host_render_objects,
            lane=DERIVED,
            session_id=session_id,
            generation_id=generation_id,
            parser_revision=parser_revision,
            ordering_revision=ordering_revision,
            objects=tuple(objects),
            promote=params["promote"],
        )
        if result.get("session_deleted"):
            return self._error(request, "session_deleted", "session has a durable deletion fence")
        if result.get("not_found"):
            return self._error(request, "not_found", "session was not found")
        if result.get("conflict"):
            return self._error(request, "conflict", str(result.get("reason") or "host render commit conflicts with the catalog"))
        return CatalogRpcResponse(id=request.id, result=result)

    async def _render_shadow_summary(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.render_shadow_summary)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _insert_session_provider_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """Facts for an envelope the catalog already holds: an exact replay or a backfill."""
        expected = {"session_id", "source_epoch", "provider_facts"}
        if set(request.params) != expected or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.provider_facts.insert.v2 has invalid parameters")
        if not _is_canonical_uuid(request.params.get("source_epoch")):
            return self._error(request, "invalid_request", "session.provider_facts.insert.v2 requires a canonical source_epoch")
        raw_facts = request.params["provider_facts"]
        # Provider facts stay strict here. A capture witness is the laptop's
        # record of what it read: one the commit path dropped (too large) must
        # not turn a later exact replay of the same bytes into a rejection that
        # blocks the source, so a bad one is dropped and named.
        capture = (
            [item for item in raw_facts if isinstance(item, dict) and str(item.get("kind", "")).startswith("capture.")]
            if isinstance(raw_facts, list)
            else []
        )
        provider = [item for item in raw_facts if item not in capture] if isinstance(raw_facts, list) else raw_facts
        try:
            facts = _validate_provider_facts(provider)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        kept_capture, dropped_capture = _partition_provider_facts(capture)
        if dropped_capture:
            logger.warning(
                "session.provider_facts.insert.v2 dropped %d capture fact(s) for session %s: %s",
                len(dropped_capture),
                request.params.get("session_id"),
                "; ".join(dropped_capture[:3]),
            )
        facts = (*facts, *kept_capture)
        assert self._store is not None
        result = await self._run_store(
            self._store.insert_session_provider_facts,
            session_id=request.params["session_id"],
            source_epoch=request.params["source_epoch"],
            provider_facts=facts,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _link_input_receipts_to_events(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {"session_id", "candidates", "observed_at"}
        if set(request.params) != expected or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.link_events.v2 has invalid parameters")
        try:
            candidates = _input_link_candidates(request.params.get("candidates"))
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.link_input_receipts_to_events,
            session_id=request.params["session_id"],
            candidates=candidates,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _cancel_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if not _is_canonical_uuid(request.params["receipt_id"]):
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_store(
            self._store.cancel_input_receipt,
            session_id=request.params["session_id"],
            receipt_id=request.params["receipt_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _withdraw_refused_steer_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if not _is_canonical_uuid(request.params["receipt_id"]):
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        if not _is_string(request.params["delivery_request_id"], maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.withdraw_refused_steer_receipt,
            session_id=request.params["session_id"],
            receipt_id=request.params["receipt_id"],
            delivery_request_id=request.params["delivery_request_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _search_session_titles(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        # Older callers omitted the optional machine scope. Treat that shape
        # as an unscoped search while accepting the explicit nullable field.
        params.setdefault("device_id", None)
        expected = {
            "owner_id",
            "query",
            "project",
            "provider",
            "environment",
            "device_id",
            "include_test",
            "include_automation",
            "days_back",
            "limit",
        }
        if set(params) != expected:
            return self._error(request, "invalid_request", "session.titles.search.v2 has invalid parameters")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["query"], str):
            return self._error(request, "invalid_request", "query must be a string")
        for field, maximum in (("project", 255), ("provider", 64), ("environment", 32), ("device_id", 255)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or not value or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or contain 1 to {maximum} characters")
        for field in ("include_test", "include_automation"):
            if type(params[field]) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if params["days_back"] is not None and (type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 3_650):
            return self._error(request, "invalid_request", "days_back must be null or an integer from 1 through 3650")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 200")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_timeline,
            project=params["project"],
            provider=params["provider"],
            environment=params["environment"],
            include_test=params["include_test"],
            hide_autonomous=True,
            include_automation=params["include_automation"],
            device_id=params["device_id"],
            days_back=params["days_back"],
            limit=params["limit"],
            offset=0,
            owner_id=params["owner_id"],
            title_query=params["query"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_timeline(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {
            "project",
            "provider",
            "environment",
            "include_test",
            "hide_autonomous",
            "include_automation",
            "include_hidden",
            "device_id",
            "days_back",
            "limit",
            "offset",
        }
        params = dict(request.params)
        params.setdefault("include_hidden", False)
        canonical_expected = expected | {"owner_id", "include_state_heads"}
        session_ids = params.pop("session_ids", None)
        if set(params) not in (expected, canonical_expected):
            return self._error(request, "invalid_request", "session.timeline.list.v2 has invalid parameters")
        if session_ids is not None:
            if set(params) != canonical_expected:
                return self._error(request, "invalid_request", "session_ids requires an owner-scoped canonical read")
            if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 200:
                return self._error(request, "invalid_request", "session_ids must list 1 to 200 session ids")
            for value in session_ids:
                try:
                    canonical = str(uuid.UUID(value)) if isinstance(value, str) else None
                except ValueError:
                    canonical = None
                if canonical != value:
                    return self._error(request, "invalid_request", "session_ids must be canonical UUIDs")
        for field, maximum in (("project", 255), ("provider", 64), ("environment", 32), ("device_id", 255)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or not value or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or contain 1 to {maximum} characters")
        for field in ("include_test", "hide_autonomous", "include_automation", "include_hidden"):
            if type(params.get(field, False)) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 3_650:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 3650")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 200")
        if type(params["offset"]) is not int or not 0 <= params["offset"] <= 1_000_000:
            return self._error(request, "invalid_request", "offset must be an integer from 0 through 1000000")
        if set(params) == canonical_expected:
            if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
                return self._error(request, "invalid_request", "owner_id must be a positive integer")
            if params["include_state_heads"] is not True:
                return self._error(request, "invalid_request", "include_state_heads must be true")
        assert self._store is not None
        # Timeline is a read-only snapshot. Keep it on the read executor so a
        # projector claim/commit cannot queue the launch visibility path behind
        # the catalog writer.
        if session_ids is not None:
            # Kept as a tuple so the coalescing key stays hashable.
            params["session_ids"] = tuple(sorted(set(session_ids)))
        result = await self._coalesced_timeline_read(params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_id"}, {"session_id", "owner_id"}):
            return self._error(request, "invalid_request", "session.read.v2 requires session_id and optional owner_id")
        session_id = request.params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        owner_id = request.params.get("owner_id")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        result = await self._coalesced_session_detail_read(
            "session.read.v2",
            self._store.read_session,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_session_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        owner_id = request.params["owner_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "session.shadow_state.read.v2",
            self._store.read_shadow_session_state,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_session_state_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_shadow_session_state_health, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_sessions_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_ids = request.params["session_ids"]
        owner_id = request.params["owner_id"]
        if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 20:
            return self._error(request, "invalid_request", "session_ids must contain 1 to 20 UUIDs")
        if len(set(session_ids)) != len(session_ids) or any(not _is_canonical_uuid(value) for value in session_ids):
            return self._error(request, "invalid_request", "session_ids must be unique canonical UUIDs")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_shadow_sessions_state,
            session_ids=session_ids,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_ids"}, {"session_ids", "owner_id"}):
            return self._error(request, "invalid_request", "session.read.batch.v2 has invalid parameters")
        session_ids = request.params["session_ids"]
        if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 20:
            return self._error(request, "invalid_request", "session_ids must contain 1 to 20 UUIDs")
        if len(set(session_ids)) != len(session_ids) or any(not _is_canonical_uuid(value) for value in session_ids):
            return self._error(request, "invalid_request", "session_ids must be unique canonical UUIDs")
        owner_id = request.params.get("owner_id")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_sessions, session_ids=session_ids, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _update_session_preferences(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"session_id", "owner_id", "observed_at"}
        optional = {
            "done",
            "done_through",
            "notification_muted",
            "user_hidden_from_timeline",
            "last_read_at",
            "last_user_input_at",
        }
        if not required <= set(request.params) <= (required | optional):
            return self._error(request, "invalid_request", "session.preferences.update.v2 has invalid parameters")
        params = {key: None for key in optional}
        params.update(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["done"] is not None and type(params["done"]) is not bool:
            return self._error(request, "invalid_request", "done must be a boolean or null")
        if params["done_through"] is not None and params["done"] is not True:
            return self._error(request, "invalid_request", "done_through requires done=true")
        if params["notification_muted"] is not None and type(params["notification_muted"]) is not bool:
            return self._error(request, "invalid_request", "notification_muted must be a boolean or null")
        if params["user_hidden_from_timeline"] is not None and type(params["user_hidden_from_timeline"]) is not bool:
            return self._error(request, "invalid_request", "user_hidden_from_timeline must be a boolean or null")
        if all(
            params[field] is None
            for field in ("done", "notification_muted", "user_hidden_from_timeline", "last_read_at", "last_user_input_at")
        ):
            return self._error(request, "invalid_request", "at least one preference must be provided")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
            if params["done_through"] is not None:
                params["done_through"] = _parse_datetime(params["done_through"], "done_through")
            if params["last_read_at"] is not None:
                params["last_read_at"] = _parse_datetime(params["last_read_at"], "last_read_at")
            if params["last_user_input_at"] is not None:
                params["last_user_input_at"] = _parse_datetime(params["last_user_input_at"], "last_user_input_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.update_session_preferences, lane=INTERACTIVE, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_active_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        days_back = request.params["days_back"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        if type(days_back) is not int or not 1 <= days_back <= 90:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 90")
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_active_session_ids,
            limit=limit,
            days_back=days_back,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_cutover_consistency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # A cutover is control traffic: it must not queue behind the timeline
        # replays of every reconnecting client, nor behind projector work.
        result = await self._run_control_read_store(self._store.read_cutover_consistency, observed_at=observed_at)
        return CatalogRpcResponse(
            id=request.id,
            result={**result, "schema_generation": self._schema_generation, "ready": True},
        )

    async def _resolve_session_prefix(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        prefix = request.params["prefix"]
        owner_id = request.params["owner_id"]
        if (
            not isinstance(prefix, str)
            or not 1 <= len(prefix) <= 36
            or prefix != prefix.strip().lower()
            or any(character not in "0123456789abcdef-" for character in prefix)
        ):
            return self._error(request, "invalid_request", "prefix must be 1 to 36 lowercase UUID characters")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.resolve_session_prefix, prefix=prefix, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_session_alias(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        provider_session_id = request.params["provider_session_id"]
        owner_id = request.params["owner_id"]
        # Provider-native ids are UUIDs for Claude but provider-shaped strings
        # elsewhere (Codex rollouts, OpenCode), so bound rather than parse.
        if (
            not isinstance(provider_session_id, str)
            or not 1 <= len(provider_session_id) <= 256
            or provider_session_id != provider_session_id.strip()
        ):
            return self._error(request, "invalid_request", "provider_session_id must be a trimmed string of 1 to 256 characters")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.resolve_session_alias,
            provider_session_id=provider_session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_subagents(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) - {"session_id", "owner_id", "limit"} or not {"session_id", "owner_id"} <= set(request.params):
            return self._error(request, "invalid_request", "session.subagents.list.v2 requires session_id and owner_id")
        try:
            session_id = str(_canonical_uuid(request.params["session_id"], "session_id"))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not isinstance(owner_id, str) or not owner_id.strip() or len(owner_id.encode("utf-8")) > 64:
            return self._error(request, "invalid_request", "owner_id must be a non-empty bounded string")
        limit = request.params.get("limit", 200)
        if type(limit) is not int or not 1 <= limit <= 500:
            return self._error(request, "invalid_request", "limit must be between 1 and 500")
        assert self._store is not None
        # The page reads this beside every transcript read, and two tabs (or a
        # tab and its own retry) ask for the same list at once.
        result = await self._coalesced_session_detail_read(
            "session.subagents.list.v2",
            self._store.list_session_subagents,
            session_id=session_id,
            owner_id=owner_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_enrollments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        include_tokenless = request.params["include_tokenless"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_tokenless) is not bool:
            return self._error(request, "invalid_request", "include_tokenless must be a boolean")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_enrollments, owner_id=owner_id, include_tokenless=include_tokenless)
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "machine enrollment list exceeds the catalog bound")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_heartbeats(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        device_id = request.params["device_id"]
        recent_after = request.params["recent_after"]
        limit = request.params["limit"]
        include_tokenless = request.params["include_tokenless"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_tokenless) is not bool:
            return self._error(request, "invalid_request", "include_tokenless must be a boolean")
        if device_id is not None and (not isinstance(device_id, str) or not 1 <= len(device_id) <= 255 or device_id != device_id.strip()):
            return self._error(request, "invalid_request", "device_id must be null or a bounded trimmed string")
        if recent_after is not None:
            try:
                recent_after = _parse_datetime(recent_after, "recent_after")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_machine_heartbeats,
            owner_id=owner_id,
            device_id=device_id,
            recent_after=recent_after,
            limit=limit,
            include_tokenless=include_tokenless,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_machine_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        utc_offset_minutes = request.params["utc_offset_minutes"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 30:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 30")
        if type(utc_offset_minutes) is not int or not -840 <= utc_offset_minutes <= 840:
            return self._error(request, "invalid_request", "utc_offset_minutes must be an integer from -840 through 840")
        assert self._store is not None
        # The default timeline visibility: the same sessions a person sees on
        # the Timeline, so machine counts never disagree with it.
        result = await self._run_read_store(
            self._store.list_session_timeline,
            project=None,
            provider=None,
            environment=None,
            include_test=False,
            hide_autonomous=True,
            include_automation=False,
            include_hidden=False,
            device_id=None,
            days_back=days_back,
            limit=1,
            offset=0,
            owner_id=owner_id,
            machine_activity=True,
            utc_offset_minutes=utc_offset_minutes,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_provider_versions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 90:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 90")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.summarize_provider_versions,
            owner_id=owner_id,
            days_back=days_back,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_models(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not 1 <= len(params["device_id"]) <= 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 50:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 50")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_models, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_provider_recency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 180:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 180")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_provider_recency, owner_id=owner_id, days_back=days_back)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_workspaces(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not 1 <= len(params["device_id"]) <= 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 50:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 50")
        if type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 180:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 180")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_workspaces, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _open_source_epoch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            _validate_storage_identity_fields(params)
            params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
            predecessor = params["predecessor_source_epoch"]
            params["predecessor_source_epoch"] = (
                _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
            )
            params["opened_at"] = _parse_datetime(params["opened_at"], "opened_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.open_source_epoch, **params)
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source epoch identity or replacement boundary conflicts with catalog state",
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_raw_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {
            "protocol_version",
            "tenant_id",
            "owner_id",
            "session_id",
            "machine_id",
            "provider",
            "opaque_source_id",
            "source_epoch",
            "predecessor_source_epoch",
            "epoch_opened_at",
            "range_kind",
            "range_start",
            "range_end",
            "record_hashes",
            "envelope_id",
            "object_hash",
            "payload_hash",
            "compressed_hash",
            "object_path",
            "uncompressed_size",
            "compressed_size",
            "provenance_kind",
            "render_state",
            "media_refs",
            "projectors",
            "render_manifest",
            "session_facts",
            "sealed_at",
        }
        # Optional so pre-rotation callers (legacy replay, direct commits) stay
        # valid; absent means the envelope carried no conversation_reset records
        # and no provider facts. `input_link_candidates` asks the commit to link
        # delivered sends to this envelope's user events in the same
        # transaction, instead of a second writer round trip after it.
        # `ingest_lane` is "repair" for a machine's backfill and "live" otherwise;
        # it only picks the writer lane and never reaches the store.
        optional = {"conversation_resets", "provider_facts", "input_link_candidates", "ingest_lane"}
        provided = set(request.params)
        if provided - expected - optional or expected - provided:
            return self._error(request, "invalid_request", "storage.raw_object.commit.v2 has invalid parameters")
        params = dict(request.params)
        writer_lane = HISTORY if params.pop("ingest_lane", "live") == "repair" else PRIMARY
        params.setdefault("conversation_resets", [])
        params.setdefault("provider_facts", [])
        try:
            _validate_raw_object_commit(params)
            if "input_link_candidates" in params:
                params["input_link_candidates"] = tuple(_input_link_candidates(params["input_link_candidates"]))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        params["provider_facts"], dropped_facts = _partition_provider_facts(
            params["provider_facts"], range_start=params["range_start"], range_end=params["range_end"]
        )
        if dropped_facts:
            logger.warning(
                "storage.raw_object.commit.v2 dropped %d malformed provider fact(s) for session %s: %s",
                len(dropped_facts),
                params.get("session_id"),
                "; ".join(dropped_facts[:5]),
            )
        assert self._store is not None
        result = await self._run_store(self._store.commit_raw_object, lane=writer_lane, **params)
        if isinstance(result, dict):
            result["provider_facts_dropped"] = len(dropped_facts)
        if result.get("identity_mismatch") is True:
            return self._error(request, "invalid_request", "envelope_id does not match the frozen v2 identity")
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion tombstone",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        if result.get("source_epoch_missing") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source epoch is not registered",
                details={"reason": "source_epoch_missing"},
            )
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source range overlaps or conflicts with the registered epoch",
                details=result.get("conflict_details") or {},
            )
        if result.get("media_unavailable") is True:
            return self._error(
                request,
                "media_unavailable",
                "available media bytes must be durable before their transcript envelope",
                details={"media_hashes": result.get("media_hashes", [])},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_source_epoch_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            source_epoch = _canonical_uuid(request.params["source_epoch"], "source_epoch")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_position = request.params["after_position"]
        limit = request.params["limit"]
        if after_position is not None and (type(after_position) is not int or not 0 <= after_position < 1 << 64):
            return self._error(request, "invalid_request", "after_position must be a non-negative integer or null")
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # This manifest is recovery/control evidence used to reconcile a
        # retained local source after an ingest conflict. It must remain
        # available while timeline/detail traffic occupies the interactive
        # readers, otherwise the shipper cannot make the source healthy again.
        result = await self._run_control_read_store(
            self._store.read_source_epoch_manifest,
            source_epoch=source_epoch,
            after_position=after_position,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_source_resume(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            tenant_id = canonical_text(request.params["tenant_id"], field="tenant_id", maximum_bytes=255)
            machine_id = canonical_text(request.params["machine_id"], field="machine_id", maximum_bytes=255)
            raw_sources = request.params["sources"]
            if not isinstance(raw_sources, list) or not 1 <= len(raw_sources) <= SOURCE_RESUME_MAX_SOURCES:
                raise ValueError(f"sources must be a list of 1 to {SOURCE_RESUME_MAX_SOURCES} items")
            sources = []
            for item in raw_sources:
                if not isinstance(item, dict) or set(item) != {"provider", "opaque_source_id", "range_kind"}:
                    raise ValueError("each source needs provider, opaque_source_id and range_kind")
                provider = item["provider"]
                if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
                    raise ValueError("provider must be canonical lowercase ASCII")
                if item["range_kind"] not in {"byte_offset", "record_ordinal"}:
                    raise ValueError("range_kind must be byte_offset or record_ordinal")
                sources.append(
                    {
                        "provider": provider,
                        "opaque_source_id": canonical_text(item["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096),
                        "range_kind": item["range_kind"],
                    }
                )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Recovery/control evidence for a machine that lost its state: it must stay
        # answerable while interactive readers are saturated.
        result = await self._run_control_read_store(
            self._store.read_source_resume,
            tenant_id=tenant_id,
            machine_id=machine_id,
            sources=sources,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _precheck_source_epoch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            params["tenant_id"] = canonical_text(params["tenant_id"], field="tenant_id", maximum_bytes=255)
            params["machine_id"] = canonical_text(params["machine_id"], field="machine_id", maximum_bytes=255)
            params["opaque_source_id"] = canonical_text(params["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096)
            provider = params["provider"]
            if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
                raise ValueError("provider must be canonical lowercase ASCII")
            params["session_id"] = _canonical_uuid(params["session_id"], "session_id")
            params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
            predecessor = params["predecessor_source_epoch"]
            params["predecessor_source_epoch"] = (
                _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
            )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Control read lane: a refused envelope must stay cheap even while timeline readers are saturated.
        result = await self._run_control_read_store(self._store.precheck_source_epoch_admission, **params)
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source range overlaps or conflicts with the registered epoch",
                details=result.get("conflict_details") or {},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _raw_objects_exist_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            envelope_ids = _validate_hash_batch(request.params["envelope_ids"], field="envelope_ids")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.raw_objects_exist_batch, envelope_ids=envelope_ids)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_id"}, {"session_id", "scope"}):
            return self._error(request, "invalid_request", "storage.session.read.v2 requires session_id")
        scope = request.params.get("scope", "page")
        if scope not in STORAGE_SESSION_READ_SCOPES:
            return self._error(request, "invalid_request", "scope must be page, header or session")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Session detail is a read snapshot and must not queue behind claims or ingest commits.
        result = await self._coalesced_session_detail_read(
            "storage.session.read.v2",
            self._store.read_storage_session,
            session_id=session_id,
            scope=scope,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_for_projector(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # The projector reads the session row and its revision, never provenance.
        result = await self._run_projector_read_store(self._store.read_storage_session, session_id=session_id, scope="session")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _lookup_storage_canary_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        max_age_seconds = request.params["max_age_seconds"]
        if type(max_age_seconds) is not int or not 1 <= max_age_seconds <= 3_600:
            return self._error(
                request,
                "invalid_request",
                "max_age_seconds must be an integer from 1 through 3600",
            )
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.lookup_storage_canary_session,
            observed_at=observed_at,
            max_age_seconds=max_age_seconds,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_title_candidates(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"limit"} or type(request.params["limit"]) is not int or not 1 <= request.params["limit"] <= 100:
            return self._error(request, "invalid_request", "title candidates require limit from 1 through 100")
        assert self._store is not None
        # Title generation is background projection work, not an interactive
        # catalog consumer. Large candidate scans must not occupy both user
        # read slots while the timeline is loading.
        result = await self._run_projector_read_store(
            self._store.list_storage_title_candidates,
            limit=request.params["limit"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _complete_storage_title(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) - {"source"} != {"session_id", "title", "completed_at"}:
            return self._error(request, "invalid_request", "title completion has invalid parameters")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            title = bounded_text(request.params["title"], "title", 255)
            completed_at = _parse_datetime(request.params["completed_at"], "completed_at")
            source = request.params.get("source", "ai")
            if source not in {"ai", "provider", "user"}:
                raise ValueError("title source must be ai, provider, or user")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.complete_storage_title, session_id=session_id, title=title, completed_at=completed_at, source=source
        )
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_storage_title(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            reason = bounded_text(request.params["reason"], "reason", 128)
            failed_at = _parse_datetime(request.params["failed_at"], "failed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.fail_storage_title, session_id=session_id, reason=reason, failed_at=failed_at)
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    def _storage_title_dependency_identity(self, params: dict) -> dict:
        return {
            "provider": bounded_text(params["provider"], "provider", 64),
            "model": bounded_text(params["model"], "model", 255),
            "credential_binding": bounded_text(params["credential_binding"], "credential_binding", 128),
            "credential_generation": bounded_text(params["credential_generation"], "credential_generation", 64),
        }

    async def _reconcile_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_storage_title_dependency, **params)
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    async def _acquire_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["session_id"] = _canonical_uuid(request.params["session_id"], "session_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
            lease_seconds = request.params["lease_seconds"]
            if type(lease_seconds) is not int or not 10 <= lease_seconds <= 300:
                raise ValueError("lease_seconds must be an integer from 10 through 300")
            params["lease_seconds"] = lease_seconds
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.acquire_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing") or result.get("session_missing"):
            return self._error(request, "not_found", "title dependency or session does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["session_id"] = _canonical_uuid(request.params["session_id"], "session_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            failure_class = bounded_text(request.params["failure_class"], "failure_class", 64)
            if failure_class not in {"authentication", "availability"}:
                raise ValueError("failure_class must be authentication or availability")
            params["failure_class"] = failure_class
            params["reason"] = bounded_text(request.params["reason"], "reason", 255)
            params["failed_at"] = _parse_datetime(request.params["failed_at"], "failed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.fail_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing"):
            return self._error(request, "not_found", "title dependency does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _recover_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["incident_id"] = _canonical_uuid(request.params["incident_id"], "incident_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            params["recovered_at"] = _parse_datetime(request.params["recovered_at"], "recovered_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.recover_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing"):
            return self._error(request, "not_found", "title dependency does not exist")
        if result.get("claim_conflict"):
            return self._error(request, "conflict", "title dependency recovery does not own the active probe")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_title_dependency_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        now = time.monotonic()
        cached = self._title_health_cache
        if cached is not None and now - cached[0] < TITLE_HEALTH_CACHE_SECONDS:
            return CatalogRpcResponse(id=request.id, result=cached[1])
        # This is an operator-wide scan over the full session catalog. During
        # a backfill, dependency mutations invalidate the short cache often;
        # keep those repeated health scans off the two queue-free user slots.
        result = await self._run_projector_read_store(self._store.read_storage_title_dependency_health)
        self._title_health_cache = (now, result)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_unserved_render_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_unserved_render_health)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _delete_storage_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            deletion_id = _canonical_uuid(request.params["deletion_id"], "deletion_id")
            reason_value = request.params["reason"]
            reason = bounded_text(reason_value, "reason", 64) if reason_value is not None else None
            deleted_at = _parse_datetime(request.params["deleted_at"], "deleted_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.delete_storage_session,
            session_id=session_id,
            deletion_id=deletion_id,
            reason=reason,
            deleted_at=deleted_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _retire_legacy_twin_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            twin_session_id = _canonical_uuid(request.params["twin_session_id"], "twin_session_id")
            window_seconds = request.params["window_seconds"]
            if type(window_seconds) is not int or not 1 <= window_seconds <= 600:
                raise ValueError("window_seconds must be an integer from 1 to 600")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.retire_legacy_twin_session,
            session_id=session_id,
            twin_session_id=twin_session_id,
            window_seconds=window_seconds,
            observed_at=observed_at,
        )
        if result.get("session_missing"):
            return self._error(request, "not_found", "storage session does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "session does not satisfy the legacy twin proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_relinked_legacy_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.reconcile_relinked_legacy_session,
            session_id=session_id,
            observed_at=observed_at,
        )
        if result.get("session_missing"):
            return self._error(request, "not_found", "storage session does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "session does not satisfy relinked legacy duplicate proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _restore_storage_render_generation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.restore_storage_render_generation,
            session_id=session_id,
            generation_id=generation_id,
            observed_at=observed_at,
        )
        if result.get("session_missing") or result.get("generation_missing"):
            return self._error(request, "not_found", "storage session or render generation does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "render generation does not satisfy restore proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        before_time = request.params["before_last_activity_at"]
        before_id = request.params["before_session_id"]
        if (before_time is None) != (before_id is None):
            return self._error(request, "invalid_cursor", "timeline cursor fields must both be null or both be set")
        try:
            parsed_time = _parse_datetime(before_time, "before_last_activity_at") if before_time is not None else None
            parsed_id = _canonical_uuid(before_id, "before_session_id") if before_id is not None else None
        except ValueError as exc:
            return self._error(request, "invalid_cursor", str(exc))
        filters: dict[str, str | None] = {}
        for field, maximum in (("project", 255), ("provider", 32)):
            value = request.params[field]
            if value is not None and not _is_string(value, maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must be null or a bounded non-empty string")
            filters[field] = value
        include_test = request.params["include_test"]
        limit = request.params["limit"]
        if type(include_test) is not bool or type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "include_test/limit are invalid")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_storage_sessions,
            owner_id=owner_id,
            before_last_activity_at=parsed_time,
            before_session_id=parsed_id,
            project=filters["project"],
            provider=filters["provider"],
            include_test=include_test,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"owner_id"} or not _is_string(request.params["owner_id"], maximum=64):
            return self._error(request, "invalid_request", "storage.health.v2 requires owner_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_storage_health,
            owner_id=request.params["owner_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_tenant_funnel_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params.get("owner_id")
        if set(request.params) != {"owner_id"} or not _is_string(owner_id, maximum=18) or not (owner_id.isascii() and owner_id.isdigit()):
            return self._error(request, "invalid_request", "tenant.funnel.facts.read.v2 requires a numeric owner_id")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_tenant_funnel_facts, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_telemetry_summary(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_storage_telemetry_summary)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_raw_manifest(
        self,
        request: CatalogRpcRequest,
        *,
        projector: bool = False,
    ) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        after_source_key = request.params["after_source_key"]
        if after_source_key is not None:
            try:
                decoded_key = json.loads(after_source_key)
            except (TypeError, json.JSONDecodeError):
                return self._error(request, "invalid_cursor", "after_source_key must be canonical JSON or null")
            if (
                not isinstance(decoded_key, list)
                or len(decoded_key) != 6
                or any(not isinstance(value, str) or not value for value in decoded_key)
                or not _is_canonical_uuid(decoded_key[3])
                or len(decoded_key[4]) != 20
                or not decoded_key[4].isdecimal()
                or not _is_hash(decoded_key[5])
            ):
                return self._error(request, "invalid_cursor", "after_source_key is invalid")
            canonical = json.dumps(decoded_key, separators=(",", ":"))
            if canonical != after_source_key:
                return self._error(request, "invalid_cursor", "after_source_key is not canonical")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        if projector:
            result = await self._run_projector_read_store(
                self._store.read_storage_session_raw_manifest,
                session_id=session_id,
                owner_id=owner_id,
                after_source_key=after_source_key,
                limit=limit,
            )
        else:
            result = await self._coalesced_session_detail_read(
                "storage.session.raw_manifest.v2",
                self._store.read_storage_session_raw_manifest,
                session_id=session_id,
                owner_id=owner_id,
                after_source_key=after_source_key,
                limit=limit,
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_raw_neighborhood(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        envelope_id = request.params["envelope_id"]
        if not _is_hash(envelope_id):
            return self._error(request, "invalid_request", "envelope_id must be lowercase SHA-256 hex")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.raw_neighborhood.v2",
            self._store.read_storage_session_raw_neighborhood,
            session_id=session_id,
            owner_id=owner_id,
            envelope_id=envelope_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_turn_index(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.turn_index.v2",
            self._store.read_storage_session_turn_index,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_render_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"session_id", "owner_id", "generation_id", "anchor", "after_order_key", "before_order_key", "limit"}
        if not required <= set(request.params) <= required | {"object_cursor"}:
            return self._error(request, "invalid_request", "storage.session.render_manifest.v2 has invalid parameters")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        anchor = request.params["anchor"]
        if anchor not in {"start", "tail"}:
            return self._error(request, "invalid_request", "anchor must be start or tail")
        after_order_key = request.params["after_order_key"]
        before_order_key = request.params["before_order_key"]
        if after_order_key is not None and before_order_key is not None:
            return self._error(request, "invalid_request", "only one render cursor direction may be set")
        if after_order_key is not None:
            try:
                _validate_render_order_key(after_order_key, "after_order_key")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        if before_order_key is not None:
            try:
                _validate_render_order_key(before_order_key, "before_order_key")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        object_cursor = request.params.get("object_cursor")
        if object_cursor is not None:
            try:
                decoded_cursor = json.loads(object_cursor) if isinstance(object_cursor, str) else None
            except json.JSONDecodeError:
                decoded_cursor = None
            if not isinstance(decoded_cursor, list) or len(decoded_cursor) != 8 or not _is_string(decoded_cursor[7], maximum=64):
                return self._error(request, "invalid_request", "object_cursor must be an order key followed by an object_id")
            try:
                _validate_render_order_key(json.dumps(decoded_cursor[:7]), "object_cursor")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.render_manifest.v2",
            self._store.read_storage_session_render_manifest,
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            anchor=anchor,
            after_order_key=after_order_key,
            before_order_key=before_order_key,
            limit=limit,
            object_cursor=object_cursor,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_session_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_object_id = request.params["after_object_id"]
        if after_object_id is not None and not _is_hash(after_object_id):
            return self._error(request, "invalid_request", "after_object_id must be lowercase SHA-256 hex or null")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # Search and embedding projectors can spend seconds reconstructing a
        # large render snapshot. Keep those background reads off the bounded
        # interactive pool so timeline/auth/machine reads retain admission
        # capacity while a corpus backfill is active.
        result = await self._run_projector_read_store(
            self._store.list_storage_session_render_objects,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            after_object_id=after_object_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_session_render_object_ids(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_object_id = request.params["after_object_id"]
        if after_object_id is not None and not _is_hash(after_object_id):
            return self._error(request, "invalid_request", "after_object_id must be lowercase SHA-256 hex or null")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= RENDER_OBJECT_ID_PAGE_LIMIT:
            return self._error(request, "invalid_request", f"limit must be an integer from 1 through {RENDER_OBJECT_ID_PAGE_LIMIT}")
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.list_storage_session_render_object_ids,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            after_object_id=after_object_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        object_ids = request.params["object_ids"]
        if (
            not isinstance(object_ids, list)
            or not 1 <= len(object_ids) <= RENDER_OBJECT_READ_LIMIT
            or not all(_is_hash(object_id) for object_id in object_ids)
        ):
            return self._error(
                request,
                "invalid_request",
                f"object_ids must be 1 through {RENDER_OBJECT_READ_LIMIT} lowercase SHA-256 hashes",
            )
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.read_storage_session_render_objects,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            object_ids=object_ids,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session_purge_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_kind = request.params["after_kind"]
        after_key = request.params["after_key"]
        if after_kind is not None and after_kind not in ("media", "raw", "render"):
            return self._error(request, "invalid_cursor", "after_kind must be media, raw, render, or null")
        if (after_kind is None) != (after_key is None):
            return self._error(request, "invalid_cursor", "after_kind and after_key must be given together")
        if after_key is not None and not _is_string(after_key, maximum=255):
            return self._error(request, "invalid_cursor", "after_key must be a bounded non-empty string")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # A whole-corpus deletion pages this in the background; keep it off the
        # bounded interactive pool so timeline reads keep their admission.
        result = await self._run_projector_read_store(
            self._store.read_session_purge_manifest,
            session_id=session_id,
            after_kind=after_kind,
            after_key=after_key,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_owned_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        after_session_id = request.params["after_session_id"]
        if after_session_id is not None:
            try:
                after_session_id = str(_canonical_uuid(after_session_id, "after_session_id"))
            except ValueError as exc:
                return self._error(request, "invalid_cursor", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.list_owned_sessions,
            owner_id=owner_id,
            after_session_id=after_session_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_storage_semantic_projection(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
            raw_objects = request.params["objects"]
            if not isinstance(raw_objects, list) or not 0 <= len(raw_objects) <= 1_000:
                raise ValueError("objects must contain 0 through 1000 rows")
            objects: list[dict[str, object]] = []
            for item in raw_objects:
                if not isinstance(item, dict):
                    raise ValueError("semantic repair object must be an object")
                object_expected = {
                    "object_id",
                    "event_count",
                    "user_messages",
                    "assistant_messages",
                    "tool_calls",
                    "abandoned_events",
                    "first_user_message_preview",
                    "last_visible_text_preview",
                }
                count_fields = {"object_id", "event_count", "abandoned_events"}
                optional_fields = {"user_turns", "semantic_projection_version", "first_user_message_title_source"}
                if set(item) != count_fields and set(item) - optional_fields != object_expected:
                    raise ValueError("semantic repair object has invalid fields")
                version = item.get("semantic_projection_version", 1)
                if type(version) is not int or not 1 <= version <= SEMANTIC_PROJECTION_VERSION:
                    raise ValueError("semantic repair semantic_projection_version is invalid")
                if not _is_hash(item["object_id"]):
                    raise ValueError("semantic repair object_id must be lowercase SHA-256 hex")
                for field in item.keys() & {"event_count", "user_messages", "assistant_messages", "tool_calls", "abandoned_events"}:
                    value = item[field]
                    if type(value) is not int or not 0 <= value <= 10_000:
                        raise ValueError(f"semantic repair {field} exceeds its bound")
                if item["abandoned_events"] > item["event_count"]:
                    raise ValueError("semantic repair abandoned_events exceeds event_count")
                for field in item.keys() & {"first_user_message_preview", "last_visible_text_preview"}:
                    value = item[field]
                    if value is not None:
                        item[field] = bounded_text(value, f"semantic repair {field}", 2_000)
                if item.get("first_user_message_title_source") is not None:
                    item["first_user_message_title_source"] = bounded_text(
                        item["first_user_message_title_source"],
                        "semantic repair first_user_message_title_source",
                        TITLE_SOURCE_MAX_BYTES,
                    )
                if "user_turns" in item:
                    item["user_turns"] = _user_turns_json(item["user_turns"], item["user_messages"], "semantic repair")
                objects.append(dict(item))
            if len({str(item["object_id"]) for item in objects}) != len(objects):
                raise ValueError("semantic repair objects must be unique")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.repair_storage_semantic_projection,
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            objects=tuple(objects),
            observed_at=observed_at,
        )
        if result.get("session_deleted"):
            return self._error(request, "session_deleted", "session has a durable deletion fence")
        if result.get("not_found"):
            return self._error(request, "not_found", "session or current render generation was not found")
        if result.get("conflict"):
            return self._error(request, "conflict", "semantic repair does not match the current render generation")
        if result.get("invalid_request"):
            return self._error(request, "invalid_request", "semantic repair request is invalid")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_media_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {"media_hash", "state", "mime_type", "byte_size", "object_path", "session_refs", "observed_at"}
        # `thumb_hash` is optional: an older engine simply has no preview to
        # report, and a non-image object never has one.
        if set(request.params) - {"thumb_hash", "derived_from", "width", "height"} != expected:
            return self._error(request, "invalid_request", "storage.media.commit.v2 has invalid parameters")
        params = dict(request.params)
        try:
            _validate_media_commit(params)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.commit_media_object, **params)
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion fence",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        if result.get("manifest_conflict") is True:
            return self._error(request, "conflict", "media manifest conflicts with catalog state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_media_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        media_hash = request.params["media_hash"]
        if not _is_hash(media_hash):
            return self._error(request, "invalid_request", "media_hash must be lowercase SHA-256 hex")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id") if request.params["session_id"] is not None else None
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_media_object,
            media_hash=media_hash,
            session_id=session_id,
            owner_id=owner_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _media_objects_exist_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            media_hashes = _validate_hash_batch(request.params["media_hashes"], field="media_hashes")
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.media_objects_exist_batch,
            media_hashes=media_hashes,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_migration_run(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            run_id = _canonical_uuid(request.params["run_id"], "run_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.summarize_legacy_migration_run, run_id=run_id)
        if result.get("run_missing"):
            return self._error(request, "not_found", "migration run does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _advance_projector_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["desired_revision"] = _revision(request.params["desired_revision"], "desired_revision")
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.advance_projector_state, **params)
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion fence",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _claim_projector_lag(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            params["projector"] = _projector_name(params["projector"])
            params["worker_id"] = bounded_text(params["worker_id"], "worker_id", 255)
            params["claim_token"] = str(_canonical_uuid(params["claim_token"], "claim_token"))
            params["now"] = _parse_datetime(params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if type(params["lease_seconds"]) is not int or not 1 <= params["lease_seconds"] <= 3_600:
            return self._error(request, "invalid_request", "lease_seconds must be an integer from 1 through 3600")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        result = await self._run_store(self._store.claim_projector_lag, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector claim token conflicts with catalog state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _complete_projector_claim(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["claim_token"] = str(_canonical_uuid(request.params["claim_token"], "claim_token"))
            params["completed_revision"] = _revision(request.params["completed_revision"], "completed_revision")
            params["completed_at"] = _parse_datetime(request.params["completed_at"], "completed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.complete_projector_claim, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector completion does not match the active claim")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_projector_claim(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["claim_token"] = str(_canonical_uuid(request.params["claim_token"], "claim_token"))
            params["error_code"] = bounded_text(request.params["error_code"], "error_code", 64)
            error_message = request.params["error_message"]
            params["error_message"] = bounded_text(error_message, "error_message", 2_048) if error_message is not None else None
            params["failed_at"] = _parse_datetime(request.params["failed_at"], "failed_at")
            params["retry_at"] = _parse_datetime(request.params["retry_at"], "retry_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if params["retry_at"] < params["failed_at"]:
            return self._error(request, "invalid_request", "retry_at must not precede failed_at")
        assert self._store is not None
        result = await self._run_store(self._store.fail_projector_claim, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector failure does not match the active claim")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_projector_lag(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            after = request.params["after_session_id"]
            after_session_id = str(_canonical_uuid(after, "after_session_id")) if after is not None else None
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_projector_lag,
            projector=projector,
            after_session_id=after_session_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_projector_coverage(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_projector_coverage,
            projector=projector,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _requeue_projector_states(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            raw_session_ids = request.params["session_ids"]
            if not isinstance(raw_session_ids, list) or not 1 <= len(raw_session_ids) <= 100:
                raise ValueError("session_ids must contain from 1 through 100 UUIDs")
            session_ids = [_canonical_uuid(value, "session_ids") for value in raw_session_ids]
            if len(set(session_ids)) != len(session_ids):
                raise ValueError("session_ids must be unique")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.requeue_projector_states,
            projector=projector,
            session_ids=session_ids,
            observed_at=observed_at,
        )
        if result.get("missing_session_ids"):
            return self._error(request, "not_found", "one or more projector states do not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _bind_projector_store(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            store_id = _canonical_uuid(request.params["store_id"], "store_id")
            schema_generation = bounded_text(
                request.params["schema_generation"],
                "schema_generation",
                128,
            )
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.bind_projector_store,
            projector=projector,
            store_id=store_id,
            schema_generation=schema_generation,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    def _record_deployment_activation(self, *, image_digest: str, generation: str) -> dict[str, Any]:
        if self._engine is None:
            raise CatalogDaemonError("catalog engine is not ready")
        now = datetime.now(UTC).isoformat()
        with self._engine.begin() as connection:
            row = (
                connection.exec_driver_sql(
                    """
                SELECT deployment_activation_image_digest,
                       deployment_activation_generation,
                       deployment_activation_at
                  FROM catalog_meta
                 WHERE singleton = 1
                """
                )
                .mappings()
                .one_or_none()
            )
            if row is None:
                raise CatalogDaemonError("catalog activation metadata is missing")
            existing_digest = row["deployment_activation_image_digest"]
            existing_generation = row["deployment_activation_generation"]
            existing_at = row["deployment_activation_at"]
            if any(value is not None for value in (existing_digest, existing_generation, existing_at)):
                if not all(isinstance(value, str) and value.strip() for value in (existing_digest, existing_generation, existing_at)):
                    return {"conflict": "catalog activation evidence is malformed"}
                if existing_digest.strip() == image_digest and existing_generation.strip() == generation:
                    return {
                        "activation": {
                            "image_digest": existing_digest.strip(),
                            "generation": existing_generation.strip(),
                            "activated_at": existing_at,
                        }
                    }
            connection.exec_driver_sql(
                """
                UPDATE catalog_meta
                   SET deployment_activation_image_digest = ?,
                       deployment_activation_generation = ?,
                       deployment_activation_at = ?,
                       updated_at = ?
                 WHERE singleton = 1
                """,
                (image_digest, generation, now, now),
            )
        return {
            "activation": {
                "image_digest": image_digest,
                "generation": generation,
                "activated_at": now,
            }
        }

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
                    lambda: self._run_store_timed(label, enqueued_at, deadline_ns, operation, args, kwargs),
                )
            )
        finally:
            self._writer_stats.record_dequeue(lane)
        return result

    def _run_store_timed(self, label, enqueued_at, deadline_ns, operation, args, kwargs):
        started_at = time.perf_counter()
        queue_wait_ms = (started_at - enqueued_at) * 1000.0
        self._writer_stats.mark_active(label, queue_wait_ms)
        try:
            if deadline_ns is not None and time.monotonic_ns() > deadline_ns:
                self._writer_stats.record_expired_before_execution()
                raise CatalogWriterExpired("request expired in the catalog writer queue")
            return operation(*args, **kwargs)
        finally:
            exec_ms = (time.perf_counter() - started_at) * 1000.0
            self._writer_stats.record(label, queue_wait_ms, exec_ms)
            if exec_ms >= self._writer_slow_ms:
                logger.warning(
                    "catalogd writer held for %.0fms by %s (queue wait %.0fms, depth %d)",
                    exec_ms,
                    label,
                    queue_wait_ms,
                    self._writer_stats.depth,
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
            future = loop.run_in_executor(executor, run)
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

    async def _run_maintenance(self, operation, *args, **kwargs):
        if self._maintenance_executor is None:
            raise CatalogDaemonError("catalog maintenance executor is not ready")
        loop = asyncio.get_running_loop()
        return await loop.run_in_executor(self._maintenance_executor, lambda: operation(*args, **kwargs))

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
        """

        assert self._store is not None
        repair_started = time.perf_counter()
        try:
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


_STORAGE_PROVIDER_RE = re.compile(r"[a-z0-9][a-z0-9_-]{0,31}\Z")


def _canonical_uuid(value: object, field: str) -> uuid.UUID:
    try:
        parsed = uuid.UUID(value) if isinstance(value, str) else None
    except ValueError:
        parsed = None
    if parsed is None or str(parsed) != value:
        raise ValueError(f"{field} must be a canonical UUID")
    return parsed


def _validate_storage_identity_fields(params: dict) -> None:
    params["tenant_id"] = canonical_text(params["tenant_id"], field="tenant_id", maximum_bytes=255)
    params["machine_id"] = canonical_text(params["machine_id"], field="machine_id", maximum_bytes=255)
    params["opaque_source_id"] = canonical_text(params["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096)
    provider = params["provider"]
    if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
        raise ValueError("provider must be canonical lowercase ASCII")
    if params["range_kind"] not in {"byte_offset", "record_ordinal"}:
        raise ValueError("range_kind must be byte_offset or record_ordinal")


PROVIDER_FACT_KINDS = frozenset(
    {
        "turn.duration",
        "turn.end",
        "step.thinking",
        "session.recap",
        "session.goal",
        "session.title",
        "session.cost",
        "session.permission_mode",
        "session.worktree",
        "step.usage",
        "step.api_error",
        "message.phase",
        "tool.intent",
        "input.queue",
        "context.compaction",
        "delegation.metadata",
        "delegation.spawn",
        "delegation.activity",
        "delegation.background",
        "delegation.waiting",
        "delegation.scheduled",
        "delegation.task_notification",
        "session.checklist",
        # What the laptop parser read from outside the shipped bytes (git
        # resolution, sidecars, source identity), so the host can rebuild the
        # render from raw. Source-tier: never served, never dropped by a rebuild.
        "capture.witness",
    }
)
_PROVIDER_FACT_PAYLOAD_MAX_BYTES = 8_192
_CAPTURE_FACT_PAYLOAD_MAX_BYTES = 65_536
_DELEGATION_METADATA_MAX_CHARS = 8_192
_DELEGATION_CHILD_LIMIT = 256


def _validate_delegation_metadata(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise ValueError("delegation metadata must be an object")
    try:
        encoded = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    except (TypeError, ValueError) as exc:
        raise ValueError("delegation metadata must contain JSON values") from exc
    if len(encoded) > _DELEGATION_METADATA_MAX_CHARS:
        raise ValueError("delegation metadata exceeds 8192 characters")
    return value


def _validate_native_id(value: object, field: str) -> str:
    return canonical_text(value, field=field, maximum_bytes=255)


def _validate_delegation_payload(kind: str, payload: object) -> dict[str, object]:
    if kind == "delegation.metadata":
        if not isinstance(payload, dict) or set(payload) not in (
            {"provider_session_id", "metadata"},
            {"provider_session_id", "parent_provider_session_id", "metadata"},
        ):
            raise ValueError("delegation.metadata payload has invalid fields")
        parsed: dict[str, object] = {
            "provider_session_id": _validate_native_id(payload["provider_session_id"], "provider_session_id"),
            "metadata": _validate_delegation_metadata(payload["metadata"]),
        }
        if "parent_provider_session_id" in payload:
            parsed["parent_provider_session_id"] = _validate_native_id(
                payload["parent_provider_session_id"],
                "parent_provider_session_id",
            )
        return parsed
    if kind == "delegation.spawn":
        if not isinstance(payload, dict) or set(payload) != {"children"}:
            raise ValueError("delegation.spawn payload has invalid fields")
        children = payload["children"]
        if not isinstance(children, list) or len(children) > _DELEGATION_CHILD_LIMIT:
            raise ValueError("delegation.spawn children must contain at most 256 items")
        parsed_children: list[dict[str, object]] = []
        for child in children:
            if not isinstance(child, dict) or set(child) not in (
                {"provider_session_id", "metadata"},
                {"provider_session_id", "parent_tool_call_id", "metadata"},
            ):
                raise ValueError("delegation.spawn child has invalid fields")
            parsed_child: dict[str, object] = {
                "provider_session_id": _validate_native_id(child["provider_session_id"], "provider_session_id"),
                "metadata": _validate_delegation_metadata(child["metadata"]),
            }
            if "parent_tool_call_id" in child:
                parsed_child["parent_tool_call_id"] = canonical_text(
                    child["parent_tool_call_id"],
                    field="parent_tool_call_id",
                    maximum_bytes=255,
                )
            parsed_children.append(parsed_child)
        return {"children": parsed_children}
    if kind == "delegation.activity":
        optional = {"event_id", "occurred_at_ms"}
        if not isinstance(payload, dict) or set(payload) - {"provider_session_id", "kind", "metadata"} - optional:
            raise ValueError("delegation.activity payload has invalid fields")
        if set(payload) < {"provider_session_id", "kind", "metadata"}:
            raise ValueError("delegation.activity payload is missing fields")
        parsed = {
            "provider_session_id": _validate_native_id(payload["provider_session_id"], "provider_session_id"),
            "kind": canonical_text(payload["kind"], field="kind", maximum_bytes=255),
            "metadata": _validate_delegation_metadata(payload["metadata"]),
        }
        if "event_id" in payload:
            parsed["event_id"] = canonical_text(payload["event_id"], field="event_id", maximum_bytes=255)
        if "occurred_at_ms" in payload:
            occurred_at_ms = payload["occurred_at_ms"]
            if type(occurred_at_ms) is not int or not -(1 << 63) <= occurred_at_ms < 1 << 63:
                raise ValueError("delegation.activity occurred_at_ms must be a signed 64-bit integer")
            parsed["occurred_at_ms"] = occurred_at_ms
        return parsed
    if kind == "delegation.waiting":
        if not isinstance(payload, dict):
            raise ValueError("delegation.waiting facts need a non-negative integer count")
        resolved_count = payload.get("count")
        if type(resolved_count) is not int:
            resolved_count = payload.get("pending_background_agents")
        if type(resolved_count) is not int or resolved_count < 0:
            raise ValueError("delegation.waiting facts need a non-negative integer count")
        return {**payload, "count": resolved_count}
    if kind in {"delegation.background", "delegation.scheduled", "delegation.task_notification"}:
        if not isinstance(payload, dict):
            raise ValueError(f"{kind} payload must be a JSON object")
        return dict(payload)
    return payload if isinstance(payload, dict) else {}


def _validate_provider_fact(item: object, *, range_start: int | None, range_end: int | None) -> dict[str, object]:
    """One typed provider fact; the error names what is wrong with it."""
    if not isinstance(item, dict) or set(item) != {"kind", "at", "source_position", "payload"}:
        raise ValueError("each provider fact needs kind, at, source_position and payload")
    kind = item["kind"]
    if not isinstance(kind, str) or kind not in PROVIDER_FACT_KINDS:
        raise ValueError(f"provider fact kind {kind!r} is not catalogued")
    position = item["source_position"]
    if type(position) is not int or not 0 <= position < 1 << 64:
        raise ValueError("provider fact source_position must be an unsigned 64-bit integer")
    if range_start is not None and range_end is not None and not range_start <= position < range_end:
        raise ValueError("provider fact source_position is outside the envelope")
    payload = item["payload"]
    if not isinstance(payload, dict):
        raise ValueError("provider fact payload must be a small JSON object")
    try:
        payload_size = len(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))
    except (TypeError, ValueError) as exc:
        raise ValueError("provider fact payload must be a small JSON object") from exc
    if payload_size > (_CAPTURE_FACT_PAYLOAD_MAX_BYTES if kind.startswith("capture.") else _PROVIDER_FACT_PAYLOAD_MAX_BYTES):
        raise ValueError("provider fact payload must be a small JSON object")
    if kind.startswith("delegation."):
        payload = _validate_delegation_payload(kind, payload)
    if kind == "turn.duration" and type(payload.get("duration_ms")) is not int:
        raise ValueError("turn.duration facts need an integer duration_ms")
    if kind == "session.checklist":
        op = payload.get("op")
        items = payload.get("items")
        if op not in {"replace", "upsert"}:
            raise ValueError("session.checklist facts need op 'replace' or 'upsert'")
        if not isinstance(items, list) or not items or len(items) > 64:
            raise ValueError("session.checklist facts need 1..64 items")
        for entry in items:
            if not isinstance(entry, dict):
                raise ValueError("session.checklist items must be JSON objects")
            if op == "replace" and not (isinstance(entry.get("title"), str) and entry["title"].strip()):
                raise ValueError("session.checklist replace items need non-empty title")
            if op == "upsert" and not (
                (isinstance(entry.get("id"), str) and entry["id"].strip())
                or (isinstance(entry.get("title"), str) and entry["title"].strip())
            ):
                raise ValueError("session.checklist upsert items need id or title")
    if kind == "session.recap" and not (isinstance(payload.get("text"), str) and payload["text"].strip()):
        raise ValueError("session.recap facts need non-empty text")
    if kind == "session.goal" and not (isinstance(payload.get("status"), str) and payload["status"].strip()):
        raise ValueError("session.goal facts need a non-empty status")
    if kind == "session.title" and not (isinstance(payload.get("title"), str) and payload["title"].strip()):
        raise ValueError("session.title facts need a non-empty title")
    if kind == "step.usage" and type(payload.get("output_tokens")) is not int:
        raise ValueError("step.usage facts need integer output_tokens")
    if kind == "context.compaction" and not any(
        type(payload.get(key)) is int for key in ("pre_tokens", "post_tokens", "replacement_items", "tokens_saved")
    ):
        raise ValueError("context.compaction facts need pre_tokens, post_tokens, replacement_items or tokens_saved")
    if kind == "turn.end" and not (isinstance(payload.get("outcome"), str) and payload["outcome"].strip()):
        raise ValueError("turn.end facts need a non-empty outcome")
    if kind == "message.phase" and payload.get("phase") not in {"commentary", "final_answer"}:
        raise ValueError("message.phase facts need phase commentary or final_answer")
    if kind == "step.thinking" and type(payload.get("block_count")) is not int:
        raise ValueError("step.thinking facts need integer block_count")
    if kind == "session.permission_mode":
        mode_value = payload.get("permission_mode")
        if not (isinstance(mode_value, str) and mode_value.strip()):
            fallback_mode = payload.get("mode")
            if isinstance(fallback_mode, str) and fallback_mode.strip():
                payload = {**payload, "permission_mode": fallback_mode.strip()}
            else:
                raise ValueError("session.permission_mode facts need a non-empty permission_mode")
    return {
        "kind": kind,
        "at": _parse_datetime(item["at"], "provider fact at"),
        "source_position": position,
        "payload": payload,
    }


def _partition_provider_facts(
    value: object, *, range_start: int | None = None, range_end: int | None = None
) -> tuple[tuple[dict[str, object], ...], tuple[str, ...]]:
    """The facts worth keeping, and why the rest were dropped.

    Facts are derived from bytes the same envelope carries. A malformed fact
    must never cost the raw commit: rejecting the envelope would park the
    source cursor behind it and every later transcript line with it. The
    commit path keeps what validates and names what it dropped; the insert
    RPC stays strict through `_validate_provider_facts`.
    """
    if not isinstance(value, list):
        return (), ("provider_facts must be a list",)
    parsed: list[dict[str, object]] = []
    dropped: list[str] = []
    seen: set[tuple[int, str]] = set()
    for index, item in enumerate(value):
        if index >= 1_000:
            dropped.append(f"provider_facts truncated at 1000 facts ({len(value)} sent)")
            break
        try:
            fact = _validate_provider_fact(item, range_start=range_start, range_end=range_end)
        except ValueError as exc:
            dropped.append(str(exc))
            continue
        key = (int(fact["source_position"]), str(fact["kind"]))
        if key in seen:
            dropped.append("provider_facts must not repeat a source position and kind")
            continue
        seen.add(key)
        parsed.append(fact)
    return tuple(parsed), tuple(dropped)


def _validate_provider_facts(
    value: object, *, range_start: int | None = None, range_end: int | None = None
) -> tuple[dict[str, object], ...]:
    """Strict form: the first defect rejects the whole request."""
    if not isinstance(value, list) or len(value) > 1_000:
        raise ValueError("provider_facts must contain at most 1000 facts")
    parsed, dropped = _partition_provider_facts(value, range_start=range_start, range_end=range_end)
    if dropped:
        raise ValueError(dropped[0])
    return parsed


def _validate_raw_object_commit(params: dict) -> None:
    if params["protocol_version"] != 2:
        raise ValueError("protocol_version must be 2")
    _validate_storage_identity_fields(params)
    params["session_id"] = _canonical_uuid(params["session_id"], "session_id")
    params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
    predecessor = params["predecessor_source_epoch"]
    params["predecessor_source_epoch"] = _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
    params["epoch_opened_at"] = _parse_datetime(params["epoch_opened_at"], "epoch_opened_at")
    for field in ("range_start", "range_end"):
        value = params[field]
        if type(value) is not int or not 0 <= value < 1 << 64:
            raise ValueError(f"{field} must be an unsigned 64-bit integer")
    if params["range_start"] > params["range_end"]:
        raise ValueError("source range must be half-open with start <= end")
    hashes = params["record_hashes"]
    if not isinstance(hashes, list) or len(hashes) > 10_000 or any(not _is_hash(value) for value in hashes):
        raise ValueError("record_hashes must contain at most 10000 lowercase SHA-256 values")
    if params["range_start"] == params["range_end"] and hashes:
        raise ValueError("an empty range cannot contain records")
    if params["range_start"] < params["range_end"] and not hashes:
        raise ValueError("a non-empty range must contain records")
    params["record_hashes"] = tuple(bytes.fromhex(value) for value in hashes)
    for field in ("envelope_id", "object_hash", "payload_hash", "compressed_hash"):
        if not _is_hash(params[field]):
            raise ValueError(f"{field} must be lowercase SHA-256 hex")
    if params["object_hash"] != params["compressed_hash"]:
        raise ValueError("object_hash must equal the compressed-file hash")
    path = canonical_text(params["object_path"], field="object_path", maximum_bytes=2_048)
    path_parts = Path(path).parts
    if Path(path).is_absolute() or ".." in path_parts or path in {".", ""}:
        raise ValueError("object_path must be a safe relative path")
    if params["object_hash"] not in path:
        raise ValueError("object_path must be content-addressed by object_hash")
    # Raw record bytes are capped at 32 MiB. The self-describing object adds a
    # bounded header plus one 12-byte position/length tuple per record.
    for field, maximum in (("uncompressed_size", 33 * 1024 * 1024), ("compressed_size", 40 * 1024 * 1024)):
        value = params[field]
        if type(value) is not int or not 0 <= value <= maximum:
            raise ValueError(f"{field} exceeds its storage-v2 bound")
    if params["provenance_kind"] not in {
        "native",
        "legacy_source_lines",
        "legacy_fallback",
        "legacy_normalized_event",
    }:
        raise ValueError("provenance_kind is invalid")
    if params["render_state"] not in {"ready", "pending", "failed"}:
        raise ValueError("render_state is invalid")
    media_refs = params["media_refs"]
    if not isinstance(media_refs, list) or len(media_refs) > 1_000:
        raise ValueError("media_refs must contain at most 1000 references")
    parsed_media_refs: list[dict[str, object]] = []
    ref_keys: set[tuple[str, int, str]] = set()
    for item in media_refs:
        if not isinstance(item, dict) or set(item) != {"media_hash", "source_position", "ref_key", "availability"}:
            raise ValueError("media_refs contains an invalid reference")
        if not _is_hash(item["media_hash"]):
            raise ValueError("media ref hash must be lowercase SHA-256 hex")
        source_position = item["source_position"]
        if type(source_position) is not int or not params["range_start"] <= source_position < params["range_end"]:
            raise ValueError("media ref source_position is outside the envelope")
        ref_key = bounded_text(item["ref_key"], "media ref_key", 255)
        availability = item["availability"]
        if availability not in {"available", "missing"}:
            raise ValueError("media ref availability must be available or missing")
        key = (item["media_hash"], source_position, ref_key)
        if key in ref_keys:
            raise ValueError("media_refs must not contain duplicates")
        ref_keys.add(key)
        parsed_media_refs.append(
            {
                "media_hash": item["media_hash"],
                "source_position": source_position,
                "ref_key": ref_key,
                "availability": availability,
            }
        )
    params["media_refs"] = tuple(parsed_media_refs)
    projectors = params["projectors"]
    if not isinstance(projectors, list) or len(projectors) > 16:
        raise ValueError("projectors must contain at most 16 names")
    parsed_projectors = tuple(_projector_name(value) for value in projectors)
    if len(parsed_projectors) != len(set(parsed_projectors)):
        raise ValueError("projectors must not contain duplicates")
    params["projectors"] = parsed_projectors
    params["render_manifest"] = _validate_render_manifest(params["render_manifest"], render_state=params["render_state"])
    owner_id = params["owner_id"]
    if owner_id is not None:
        params["owner_id"] = canonical_text(owner_id, field="owner_id", maximum_bytes=64)
    session_facts = parse_session_facts(params["session_facts"])
    for field in ("started_at", "last_activity_at", "ended_at"):
        if session_facts[field] is not None:
            session_facts[field] = datetime.fromisoformat(session_facts[field])
    params["session_facts"] = session_facts
    params["conversation_resets"] = _validate_conversation_resets(params["conversation_resets"])
    params["sealed_at"] = _parse_datetime(params["sealed_at"], "sealed_at")


def _validate_conversation_resets(value: object) -> tuple[dict, ...]:
    """Validate native-id rotations extracted from conversation_reset records."""

    if not isinstance(value, list) or len(value) > 32:
        raise ValueError("conversation_resets must contain at most 32 rotations")
    resets: list[dict] = []
    for item in value:
        if not isinstance(item, dict) or set(item) != {"previous_provider_session_id", "provider_session_id"}:
            raise ValueError("conversation_resets contains an invalid rotation")
        new_id = canonical_text(item["provider_session_id"], field="provider_session_id", maximum_bytes=255)
        previous = item["previous_provider_session_id"]
        if previous is not None:
            previous = canonical_text(previous, field="previous_provider_session_id", maximum_bytes=255)
        resets.append({"previous_provider_session_id": previous, "provider_session_id": new_id})
    return tuple(resets)


def _validate_render_manifest(value: object, *, render_state: str) -> dict | None:
    if value is None:
        if render_state == "ready":
            raise ValueError("ready render_state requires render_manifest")
        return None
    if render_state not in {"ready", "pending"} or not isinstance(value, dict):
        raise ValueError("render_manifest is allowed only for ready or pending render_state")
    expected = {
        "generation_id",
        "parser_revision",
        "ordering_revision",
        "object_id",
        "object_hash",
        "payload_hash",
        "object_path",
        "uncompressed_size",
        "compressed_size",
        "event_count",
        "first_order_key",
        "last_order_key",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "abandoned_events",
        "first_user_message_preview",
        "last_visible_text_preview",
        "user_turns",
        "semantic_projection_version",
    }
    optional = {
        "semantic_projection_version",
        "abandoned_events",
        "user_turns",
        "turn_tail",
        "render_source",
        "object_parser_revision",
        "host_generation",
        # Absent from manifests sealed before it existed.
        "first_user_message_title_source",
    }
    expected |= optional
    if not expected - optional <= set(value) <= expected:
        raise ValueError("render_manifest has invalid fields")
    result = dict(value)
    if result.get("render_source") not in (None, "host", "laptop"):
        raise ValueError("render_manifest.render_source must be host or laptop")
    if result.get("object_parser_revision") is not None:
        result["object_parser_revision"] = canonical_text(
            result["object_parser_revision"], field="object_parser_revision", maximum_bytes=128
        )
    if result.get("host_generation") not in (None, True, False):
        raise ValueError("render_manifest.host_generation must be a boolean")
    result.setdefault("semantic_projection_version", 0)
    result.setdefault("abandoned_events", None)
    result["generation_id"] = _canonical_uuid(result["generation_id"], "generation_id")
    for field in ("parser_revision", "ordering_revision"):
        result[field] = canonical_text(result[field], field=field, maximum_bytes=128)
    for field in ("object_id", "object_hash", "payload_hash"):
        if not _is_hash(result[field]):
            raise ValueError(f"render_manifest.{field} must be lowercase SHA-256 hex")
    if result["object_id"] != result["object_hash"]:
        raise ValueError("render_manifest object_id must equal object_hash")
    path = canonical_text(result["object_path"], field="render object_path", maximum_bytes=2_048)
    if Path(path).is_absolute() or ".." in Path(path).parts or result["object_hash"] not in path:
        raise ValueError("render object_path must be safe and content-addressed")
    for field, maximum in (
        ("uncompressed_size", 4 * 1024 * 1024),
        ("compressed_size", 8 * 1024 * 1024),
        ("event_count", 10_000),
        ("user_messages", 10_000),
        ("assistant_messages", 10_000),
        ("tool_calls", 10_000),
    ):
        if type(result[field]) is not int or not 0 <= result[field] <= maximum:
            raise ValueError(f"render_manifest.{field} exceeds its bound")
    abandoned_events = result["abandoned_events"]
    if abandoned_events is not None and (type(abandoned_events) is not int or not 0 <= abandoned_events <= result["event_count"]):
        raise ValueError("render_manifest.abandoned_events exceeds its bound")
    if (
        type(result["semantic_projection_version"]) is not int
        or not 0 <= result["semantic_projection_version"] <= SEMANTIC_PROJECTION_VERSION
    ):
        raise ValueError("render_manifest.semantic_projection_version is invalid")
    for field in ("first_order_key", "last_order_key"):
        raw = result[field]
        if raw is not None:
            result[field] = canonical_text(raw, field=f"render_manifest.{field}", maximum_bytes=4_096)
            _validate_render_order_key(result[field], field)
    for field in ("first_user_message_preview", "last_visible_text_preview"):
        raw = result[field]
        if raw is not None:
            result[field] = bounded_text(raw, f"render_manifest.{field}", 2_000)
    result.setdefault("first_user_message_title_source", None)
    if result["first_user_message_title_source"] is not None:
        result["first_user_message_title_source"] = bounded_text(
            result["first_user_message_title_source"], "render_manifest.first_user_message_title_source", TITLE_SOURCE_MAX_BYTES
        )
    result["user_turns"] = _user_turns_json(result.get("user_turns"), result["user_messages"], "render_manifest")
    result["turn_tail"] = validate_turn_tail(result.get("turn_tail"))
    if result["event_count"] == 0 and (result["first_order_key"] is not None or result["last_order_key"] is not None):
        raise ValueError("empty render object cannot have order keys")
    if result["event_count"] > 0 and (result["first_order_key"] is None or result["last_order_key"] is None):
        raise ValueError("non-empty render object requires order keys")
    return result


_USER_TURN_FIELDS = frozenset({"event_id", "order_key", "parent_uuid", "branch_kind", "turn", "preview"})


def _user_turns_json(value: object, user_messages: int, label: str) -> str | None:
    """A render object's turn list as canonical JSON text, or None to fall back to decoding.

    The turn list is derived from the immutable object, so a list this check
    does not accept is dropped (the turn index then decodes the object) and
    never fails the commit or repair that carries it. Exactly ``user_messages``
    entries must be marked ``turn`` so the index cannot disagree with the counts.
    """

    if not isinstance(value, list) or len(value) > 10_000:
        return None
    if sum(1 for turn in value if isinstance(turn, dict) and turn.get("turn") is True) != user_messages:
        return None
    turns: list[dict[str, object]] = []
    for turn in value:
        if not isinstance(turn, dict) or set(turn) != _USER_TURN_FIELDS or type(turn["turn"]) is not bool:
            return None
        order_key = turn["order_key"]
        if not isinstance(order_key, list):
            return None
        try:
            _validate_render_order_key(json.dumps(order_key), f"{label}.user_turns.order_key")
        except (TypeError, ValueError):
            return None
        event_id = turn["event_id"]
        if not isinstance(event_id, str) or not event_id or len(event_id.encode("utf-8")) > 1_024:
            return None
        optional: dict[str, str | None] = {}
        for field, maximum in (("parent_uuid", 1_024), ("branch_kind", 64), ("preview", 2_000)):
            raw = turn[field]
            if raw is not None and (not isinstance(raw, str) or len(raw.encode("utf-8")) > maximum * 4):
                return None
            optional[field] = raw or None
        turns.append({"event_id": event_id, "order_key": order_key, "turn": turn["turn"], **optional})
    return json.dumps(turns, ensure_ascii=False, separators=(",", ":"))


def _validate_render_order_key(value: str, field: str) -> None:
    try:
        decoded = json.loads(value)
    except json.JSONDecodeError as exc:
        raise ValueError(f"render_manifest.{field} is invalid JSON") from exc
    if (
        not isinstance(decoded, list)
        or len(decoded) != 7
        or type(decoded[0]) is not int
        or any(not isinstance(item, str) for item in decoded[1:5])
        or type(decoded[5]) is not int
        or type(decoded[6]) is not int
    ):
        raise ValueError(f"render_manifest.{field} has invalid semantic order shape")


def _validate_hash_batch(value: object, *, field: str) -> tuple[str, ...]:
    if not isinstance(value, list) or len(value) > 1_000 or any(not _is_hash(item) for item in value):
        raise ValueError(f"{field} must contain at most 1000 lowercase SHA-256 values")
    if len(value) != len(set(value)):
        raise ValueError(f"{field} must not contain duplicates")
    return tuple(value)


def _validate_media_commit(params: dict) -> None:
    if not _is_hash(params["media_hash"]):
        raise ValueError("media_hash must be lowercase SHA-256 hex")
    state = params["state"]
    if state not in {"present", "missing", "corrupt", "deleted"}:
        raise ValueError("media state must be present, missing, corrupt, or deleted")
    mime_type = params["mime_type"]
    if mime_type is not None:
        params["mime_type"] = bounded_text(mime_type, "mime_type", 255)
    byte_size = params["byte_size"]
    if byte_size is not None and (type(byte_size) is not int or not 0 <= byte_size <= 64 * 1024 * 1024):
        raise ValueError("byte_size must be null or an integer from 0 through 67108864")
    thumb_hash = params.get("thumb_hash")
    if thumb_hash is not None and not _is_hash(thumb_hash):
        raise ValueError("thumb_hash must be lowercase SHA-256 hex")
    derived_from = params.get("derived_from")
    if derived_from is not None and not _is_hash(derived_from):
        raise ValueError("derived_from must be lowercase SHA-256 hex")
    for field in ("width", "height"):
        value = params.get(field)
        if value is not None and (type(value) is not int or not 1 <= value <= 100_000):
            raise ValueError(f"{field} must be null or an integer from 1 through 100000")
    object_path = params["object_path"]
    if object_path is not None:
        object_path = canonical_text(object_path, field="object_path", maximum_bytes=2_048)
        if Path(object_path).is_absolute() or ".." in Path(object_path).parts or params["media_hash"] not in object_path:
            raise ValueError("object_path must be a safe content-addressed relative path")
        params["object_path"] = object_path
    if state == "present" and (byte_size is None or object_path is None):
        raise ValueError("present media requires byte_size and object_path")
    if state == "missing" and (byte_size is not None or object_path is not None):
        raise ValueError("missing media cannot claim byte_size or object_path")
    refs = params["session_refs"]
    if not isinstance(refs, list) or len(refs) > 100:
        raise ValueError("session_refs must contain at most 100 rows")
    if state == "deleted" and refs:
        raise ValueError("deleted media cannot add session references")
    parsed_refs: list[dict[str, object]] = []
    keys: set[tuple[str, str | None, str]] = set()
    for item in refs:
        if not isinstance(item, dict) or set(item) != {"session_id", "envelope_id", "ref_key"}:
            raise ValueError("session ref has invalid fields")
        session_id = _canonical_uuid(item["session_id"], "session ref session_id")
        envelope = item["envelope_id"]
        if envelope is not None and not _is_hash(envelope):
            raise ValueError("session ref envelope_id must be lowercase SHA-256 hex or null")
        ref_key = bounded_text(item["ref_key"], "session ref ref_key", 255)
        key = (str(session_id), envelope, ref_key)
        if key in keys:
            raise ValueError("session_refs must not contain duplicates")
        keys.add(key)
        parsed_refs.append({"session_id": session_id, "envelope_id": envelope, "ref_key": ref_key})
    params["session_refs"] = tuple(parsed_refs)
    params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")


_PROJECTOR_RE = re.compile(r"[a-z0-9][a-z0-9_.-]{0,63}\Z")


def _projector_name(value: object) -> str:
    if not isinstance(value, str) or _PROJECTOR_RE.fullmatch(value) is None:
        raise ValueError("projector must be canonical lowercase ASCII")
    return value


def _revision(value: object, field: str) -> int:
    if type(value) is not int or not 0 <= value < 1 << 63:
        raise ValueError(f"{field} must be a non-negative signed 64-bit integer")
    return value


def _validate_projector_identity(value: dict) -> dict:
    return {
        "projector": _projector_name(value["projector"]),
        "session_id": _canonical_uuid(value["session_id"], "session_id"),
    }


_HEARTBEAT_FIELDS = {
    "device_id",
    "received_at",
    "version",
    "last_ship_at",
    "last_ship_attempt_at",
    "last_ship_result",
    "last_ship_latency_ms",
    "last_ship_http_status",
    "spool_pending",
    "spool_dead",
    "parse_errors_1h",
    "ship_attempts_1h",
    "ship_successes_1h",
    "ship_rate_limited_1h",
    "ship_server_errors_1h",
    "ship_payload_rejections_1h",
    "ship_payload_too_large_1h",
    "ship_retryable_client_errors_1h",
    "ship_connect_errors_1h",
    "ship_latency_p50_ms_1h",
    "ship_latency_p95_ms_1h",
    "disk_free_bytes",
    "is_offline",
    "raw_json",
    "sessions_digest",
    "sessions_sequence",
}
_HEARTBEAT_REQUIRED_INTEGER_FIELDS = {
    "spool_pending",
    "spool_dead",
    "parse_errors_1h",
    "ship_attempts_1h",
    "ship_successes_1h",
    "ship_rate_limited_1h",
    "ship_server_errors_1h",
    "ship_payload_rejections_1h",
    "ship_payload_too_large_1h",
    "ship_retryable_client_errors_1h",
    "ship_connect_errors_1h",
    "disk_free_bytes",
}
_HEARTBEAT_OPTIONAL_INTEGER_FIELDS = {
    "last_ship_latency_ms",
    "last_ship_http_status",
    "ship_latency_p50_ms_1h",
    "ship_latency_p95_ms_1h",
    "sessions_sequence",
}
_MANAGED_LEASE_FIELDS = {
    "session_id",
    "provider",
    "machine_id",
    "sequence",
    "state",
    "bridge_status",
    "thread_subscription_status",
    "observed_at",
    "lease_ttl_ms",
}
_LOCAL_LAUNCH_FIELDS = {
    "owner_id",
    "git_repo",
    "git_branch",
    "started_at",
    "expires_at",
    "plan",
}
_LOCAL_LAUNCH_PLAN_FIELDS = {
    "session_id",
    "provider",
    "provider_session_id",
    "device_id",
    "cwd",
    "project",
    "display_name",
    "managed_session_name",
    "permission_mode",
    "launch_actor",
    "launch_surface",
    "environment",
    "origin_kind",
    "hidden_from_default_timeline",
    "managed_transport",
    "attach_command",
    "provider_config",
}
_LOCAL_LAUNCH_OUTCOME_FIELDS = {
    "session_id",
    "run_id",
    "owner_id",
    "device_id",
    "state",
    "error_code",
    "error_message",
    "observed_at",
}
_LOCAL_RESUME_FIELDS = {
    "owner_id",
    "session_id",
    "provider",
    "provider_thread_id",
    "device_id",
    "cwd",
    "launch_actor",
    "launch_surface",
    "environment",
    "origin_kind",
    "hidden_from_default_timeline",
    "resume_attempt_id",
    "started_at",
    "expires_at",
}
_INTERACTION_REGISTRATION_FIELDS = {
    "session_id",
    "runtime_key",
    "provider",
    "device_id",
    "source",
    "reply_transport",
    "provider_request_id",
    "request_key",
    "kind",
    "tool_name",
    "title",
    "summary",
    "request_payload",
    "can_respond",
    "occurred_at",
    "expires_at",
    "single_active",
}
_INPUT_RECEIPT_FIELDS = {
    "owner_id",
    "session_id",
    "provider",
    "text",
    "intent",
    "status",
    "client_request_id",
    "payload_digest",
    "device_id",
    "thread_id",
    "archive_session_input_id",
    "control_command_id",
    "delivery_request_id",
    "enqueue_archive_projection",
    "error",
    "expires_at",
}
_INPUT_ATTACHMENT_FIELDS = {
    "id",
    "input_receipt_id",
    "owner_id",
    "session_id",
    "mime_type",
    "byte_size",
    "sha256",
    "blob_path",
    "original_filename",
    "original_byte_size",
    "expires_at",
}


def _validate_input_attachment(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _INPUT_ATTACHMENT_FIELDS:
        raise ValueError("attachment has invalid fields")
    result = dict(value)
    for field in ("id", "input_receipt_id", "session_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"attachment.{field} must be a canonical UUID")
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("attachment.owner_id must be a positive integer")
    if not _is_string(result["mime_type"], maximum=64):
        raise ValueError("attachment.mime_type must contain 1 to 64 characters")
    if type(result["byte_size"]) is not int or not 0 < result["byte_size"] <= 2 * 1024 * 1024:
        raise ValueError("attachment.byte_size must be between 1 byte and 2 MiB")
    sha256 = result["sha256"]
    if not isinstance(sha256, str) or len(sha256) != 64 or any(ch not in "0123456789abcdef" for ch in sha256):
        raise ValueError("attachment.sha256 must be lowercase hex")
    if not _is_string(result["blob_path"], maximum=1024) or result["blob_path"].startswith(("/", "..")):
        raise ValueError("attachment.blob_path must be a safe relative path")
    filename = result["original_filename"]
    if filename is not None and (not isinstance(filename, str) or not filename or len(filename) > 255):
        raise ValueError("attachment.original_filename must be null or contain 1 to 255 characters")
    original_size = result["original_byte_size"]
    if original_size is not None and (type(original_size) is not int or original_size < 0):
        raise ValueError("attachment.original_byte_size must be a non-negative integer or null")
    result["expires_at"] = _parse_datetime(result["expires_at"], "attachment.expires_at")
    return result


def _validate_input_receipt(value: object) -> dict:
    if isinstance(value, dict) and "payload_digest" not in value:
        value = {**value, "payload_digest": None}
    if not isinstance(value, dict) or set(value) != _INPUT_RECEIPT_FIELDS:
        raise ValueError("receipt has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("receipt.owner_id must be a positive integer")
    if not _is_canonical_uuid(result["session_id"]):
        raise ValueError("receipt.session_id must be a canonical UUID")
    if not _is_string(result["provider"], maximum=64):
        raise ValueError("receipt.provider must contain 1 to 64 characters")
    if not isinstance(result["text"], str) or len(result["text"].encode("utf-8")) > 512 * 1024:
        raise ValueError("receipt.text must be at most 512 KiB")
    for field, maximum in (("intent", 32), ("status", 32)):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"receipt.{field} must contain 1 to {maximum} characters")
    for field, maximum in (
        ("client_request_id", 255),
        ("device_id", 255),
        ("control_command_id", 96),
        ("delivery_request_id", 64),
    ):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"receipt.{field} must be null or contain 1 to {maximum} characters")
    digest = result["payload_digest"]
    if digest is not None and (not isinstance(digest, str) or len(digest) != 64 or any(ch not in "0123456789abcdef" for ch in digest)):
        raise ValueError("receipt.payload_digest must be null or lowercase sha256")
    thread_id = result["thread_id"]
    if thread_id is not None and not _is_canonical_uuid(thread_id):
        raise ValueError("receipt.thread_id must be a canonical UUID or null")
    archive_id = result["archive_session_input_id"]
    if archive_id is not None and (type(archive_id) is not int or archive_id <= 0):
        raise ValueError("receipt.archive_session_input_id must be a positive integer or null")
    if type(result["enqueue_archive_projection"]) is not bool:
        raise ValueError("receipt.enqueue_archive_projection must be a boolean")
    if result["error"] is not None and not isinstance(result["error"], dict):
        raise ValueError("receipt.error must be an object or null")
    if result["expires_at"] is not None:
        result["expires_at"] = _parse_datetime(result["expires_at"], "receipt.expires_at")
    return result


def _validate_local_launch_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_LAUNCH_FIELDS:
        raise ValueError("local launch has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local launch.owner_id must be a positive integer")
    for field, maximum in (("git_repo", 500), ("git_branch", 255)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local launch.{field} must be null or contain 1 to {maximum} characters")
    result["started_at"] = _parse_datetime(result["started_at"], "local launch.started_at")
    result["expires_at"] = _parse_datetime(result["expires_at"], "local launch.expires_at")
    if result["expires_at"] <= result["started_at"]:
        raise ValueError("local launch.expires_at must be later than started_at")
    plan = result["plan"]
    required_plan_fields = _LOCAL_LAUNCH_PLAN_FIELDS - {
        "environment",
        "origin_kind",
        "hidden_from_default_timeline",
    }
    if not isinstance(plan, dict) or not required_plan_fields.issubset(plan) or set(plan) - _LOCAL_LAUNCH_PLAN_FIELDS:
        raise ValueError("local launch.plan has invalid fields")
    plan = dict(plan)
    plan.setdefault("environment", "development")
    plan.setdefault("origin_kind", None)
    plan.setdefault("hidden_from_default_timeline", int(plan["origin_kind"] in {"hatch_automation", "test_or_canary"}))
    if plan["origin_kind"] in {"hatch_automation", "test_or_canary"} or plan.get("launch_actor") == "automation":
        plan["hidden_from_default_timeline"] = 1
    if not _is_canonical_uuid(plan["session_id"]):
        raise ValueError("local launch.plan.session_id must be a canonical UUID")
    for field, maximum in (
        ("provider", 64),
        ("device_id", 255),
        ("cwd", 4096),
        ("project", 255),
        ("display_name", 255),
        ("managed_session_name", 255),
        ("permission_mode", 32),
        ("environment", 32),
        ("managed_transport", 64),
    ):
        if not _is_string(plan[field], maximum=maximum):
            raise ValueError(f"local launch.plan.{field} must contain 1 to {maximum} characters")
    # attach_command is a required string. Empty means "no host reattach command"
    # (valid for Cursor Helm / Antigravity). Non-empty values are bounded.
    attach_command = plan["attach_command"]
    if not isinstance(attach_command, str) or len(attach_command) > 4096:
        raise ValueError("local launch.plan.attach_command must be a string of at most 4096 characters")
    for field, maximum in (
        ("provider_session_id", 512),
        ("launch_actor", 32),
        ("launch_surface", 32),
        ("origin_kind", 64),
    ):
        raw = plan[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local launch.plan.{field} must be null or contain 1 to {maximum} characters")
    if type(plan["hidden_from_default_timeline"]) is not int or plan["hidden_from_default_timeline"] not in (0, 1):
        raise ValueError("local launch.plan.hidden_from_default_timeline must be 0 or 1")
    provider_config = plan["provider_config"]
    if provider_config is not None and not isinstance(provider_config, dict):
        raise ValueError("local launch.plan.provider_config must be an object or null")
    result["plan"] = plan
    return result


def _validate_local_resume_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_RESUME_FIELDS:
        raise ValueError("local resume has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local resume.owner_id must be a positive integer")
    for field in ("session_id", "resume_attempt_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"local resume.{field} must be a canonical UUID")
    for field, maximum in (
        ("provider", 64),
        ("provider_thread_id", 512),
        ("device_id", 255),
        ("cwd", 4096),
        ("environment", 32),
    ):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"local resume.{field} must contain 1 to {maximum} characters")
    for field, maximum in (("launch_actor", 32), ("launch_surface", 32), ("origin_kind", 64)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local resume.{field} must be null or contain 1 to {maximum} characters")
    if type(result["hidden_from_default_timeline"]) is not int or result["hidden_from_default_timeline"] not in (0, 1):
        raise ValueError("local resume.hidden_from_default_timeline must be 0 or 1")
    if result["origin_kind"] in {"hatch_automation", "test_or_canary"} or result["launch_actor"] == "automation":
        result["hidden_from_default_timeline"] = 1
    result["started_at"] = _parse_datetime(result["started_at"], "local resume.started_at")
    result["expires_at"] = _parse_datetime(result["expires_at"], "local resume.expires_at")
    if result["expires_at"] <= result["started_at"]:
        raise ValueError("local resume.expires_at must be later than started_at")
    return result


def _validate_local_launch_outcome_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_LAUNCH_OUTCOME_FIELDS:
        raise ValueError("local launch outcome has invalid fields")
    result = dict(value)
    for field in ("session_id", "run_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"local launch outcome.{field} must be a canonical UUID")
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local launch outcome.owner_id must be a positive integer")
    if not _is_string(result["device_id"], maximum=255):
        raise ValueError("local launch outcome.device_id must contain 1 to 255 characters")
    if result["state"] not in {"adopted", "failed"}:
        raise ValueError("local launch outcome.state must be adopted or failed")
    for field, maximum in (("error_code", 64), ("error_message", 2000)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw.strip() or len(raw) > maximum):
            raise ValueError(f"local launch outcome.{field} must be null or contain 1 to {maximum} characters")
    if result["state"] == "adopted" and (result["error_code"] is not None or result["error_message"] is not None):
        raise ValueError("adopted local launch outcome cannot carry an error")
    result["observed_at"] = _parse_datetime(result["observed_at"], "local launch outcome.observed_at")
    return result


def _validate_interaction_registration(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _INTERACTION_REGISTRATION_FIELDS:
        raise ValueError("interaction has invalid fields")
    result = dict(value)
    if not _is_canonical_uuid(result["session_id"]):
        raise ValueError("interaction.session_id must be a canonical UUID")
    for field, maximum in (
        ("runtime_key", 255),
        ("provider", 64),
        ("request_key", 255),
        ("kind", 64),
    ):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"interaction.{field} must contain 1 to {maximum} characters")
    for field, maximum in (
        ("device_id", 255),
        ("source", 64),
        ("reply_transport", 64),
        ("provider_request_id", 255),
        ("tool_name", 128),
        ("title", 160),
        ("summary", 256),
    ):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"interaction.{field} must be null or contain 1 to {maximum} characters")
    if not isinstance(result["request_payload"], dict):
        raise ValueError("interaction.request_payload must be an object")
    if len(str(result["request_payload"]).encode("utf-8")) > 512 * 1024:
        raise ValueError("interaction.request_payload is too large")
    for field in ("can_respond", "single_active"):
        if type(result[field]) is not bool:
            raise ValueError(f"interaction.{field} must be a boolean")
    result["occurred_at"] = _parse_datetime(result["occurred_at"], "interaction.occurred_at")
    if result["expires_at"] is not None:
        result["expires_at"] = _parse_datetime(result["expires_at"], "interaction.expires_at")
    if result["kind"] == "permission_prompt":
        contracts = {
            "claude": ("claude_permission_gate", "claude_pretooluse_pull"),
            "cursor": ("cursor_permission_gate", "cursor_permission_poll"),
        }
        contract = contracts.get(result["provider"])
        if contract is None:
            raise ValueError("permission_prompt provider is unsupported")
        if (result["source"], result["reply_transport"]) != contract:
            raise ValueError("permission_prompt source/transport does not match provider")
        if result["expires_at"] is None:
            raise ValueError("permission_prompt expires_at is required")
    return result


def _validate_heartbeat_stamp(value: dict) -> dict:
    if set(value) != _HEARTBEAT_FIELDS:
        raise ValueError("heartbeat has invalid fields")
    result = dict(value)
    if not _is_string(result["device_id"], maximum=255):
        raise ValueError("heartbeat.device_id must contain 1 to 255 characters")
    result["received_at"] = _parse_datetime(result["received_at"], "heartbeat.received_at")
    for field in ("last_ship_at", "last_ship_attempt_at"):
        if result[field] is not None:
            result[field] = _parse_datetime(result[field], f"heartbeat.{field}")
    for field in _HEARTBEAT_REQUIRED_INTEGER_FIELDS:
        if type(result[field]) is not int or result[field] < 0:
            raise ValueError(f"heartbeat.{field} must be a non-negative integer")
    for field in _HEARTBEAT_OPTIONAL_INTEGER_FIELDS:
        if result[field] is not None and (type(result[field]) is not int or result[field] < 0):
            raise ValueError(f"heartbeat.{field} must be a non-negative integer or null")
    if type(result["is_offline"]) is not int or result["is_offline"] not in (0, 1):
        raise ValueError("heartbeat.is_offline must be 0 or 1")
    for field, maximum in (("version", 50), ("last_ship_result", 64), ("sessions_digest", 128)):
        if result[field] is not None and (not isinstance(result[field], str) or not result[field] or len(result[field]) > maximum):
            raise ValueError(f"heartbeat.{field} must be null or contain 1 to {maximum} characters")
    if result["raw_json"] is not None and (not isinstance(result["raw_json"], str) or len(result["raw_json"].encode("utf-8")) > 512 * 1024):
        raise ValueError("heartbeat.raw_json must be null or at most 512 KiB")
    return result


def _validate_managed_lease(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _MANAGED_LEASE_FIELDS:
        raise ValueError("managed lease has invalid fields")
    result = dict(value)
    session_id = result["session_id"]
    try:
        parsed_session_id = uuid.UUID(session_id) if isinstance(session_id, str) else None
    except ValueError:
        parsed_session_id = None
    if parsed_session_id is None or str(parsed_session_id) != session_id:
        raise ValueError("managed lease session_id must be a canonical UUID")
    result["session_id"] = parsed_session_id
    for field, maximum, nullable in (
        ("provider", 64, False),
        ("machine_id", 255, True),
        ("state", 32, False),
        ("bridge_status", 64, True),
        ("thread_subscription_status", 64, True),
    ):
        raw = result[field]
        if raw is None and nullable:
            continue
        if not isinstance(raw, str) or not raw or len(raw) > maximum:
            suffix = " or null" if nullable else ""
            raise ValueError(f"managed lease {field} must contain 1 to {maximum} characters{suffix}")
    if type(result["sequence"]) is not int or result["sequence"] < 0:
        raise ValueError("managed lease sequence must be a non-negative integer")
    if type(result["lease_ttl_ms"]) is not int or not 1 <= result["lease_ttl_ms"] <= 3_600_000:
        raise ValueError("managed lease lease_ttl_ms must be an integer from 1 through 3600000")
    if result["observed_at"] is not None:
        result["observed_at"] = _parse_datetime(result["observed_at"], "managed lease observed_at")
    return result


def _validate_control_command_result(value: object) -> dict:
    if not isinstance(value, dict):
        raise ValueError("message must be an object")
    allowed = {"type", "command_id", "ok", "result", "error", "session_id"}
    if not set(value).issubset(allowed):
        raise ValueError("message has invalid fields")
    command_id = value.get("command_id")
    if not _is_string(command_id, maximum=96):
        raise ValueError("message.command_id must contain 1 to 96 characters")
    if type(value.get("ok")) is not bool:
        raise ValueError("message.ok must be a boolean")
    message_type = value.get("type")
    if message_type is not None and message_type != "command_result":
        raise ValueError("message.type must be command_result or null")
    for field in ("result", "error"):
        if value.get(field) is not None and not isinstance(value[field], dict):
            raise ValueError(f"message.{field} must be an object or null")
    session_id = value.get("session_id")
    if session_id is not None and (not isinstance(session_id, str) or len(session_id) > 64):
        raise ValueError("message.session_id must be a string of at most 64 characters or null")
    return {
        "type": "command_result",
        "command_id": command_id,
        "ok": value["ok"],
        "result": dict(value.get("result") or {}),
        "error": dict(value.get("error") or {}),
        "session_id": session_id,
    }


_LOWER_SHA256 = re.compile(r"[0-9a-f]{64}")


def _is_hash(value: object) -> bool:
    # A regex rather than a per-character generator: commit validation checks
    # every record hash on catalogd's event loop, about 1.2 ms per envelope.
    return isinstance(value, str) and _LOWER_SHA256.fullmatch(value) is not None


def _proof_hash(value: object, field: str) -> str:
    if not _is_hash(value):
        raise ValueError(f"{field} must be lowercase SHA-256 hex")
    return str(value)


def _bounded_count(value: object, field: str) -> int:
    if type(value) is not int or not 0 <= value <= 1_000_000_000:
        raise ValueError(f"{field} must be an integer from 0 through 1000000000")
    return value


def _is_string(value: object, *, maximum: int) -> bool:
    return isinstance(value, str) and bool(value) and len(value) <= maximum


def _is_canonical_uuid(value: object) -> bool:
    try:
        parsed = uuid.UUID(value) if isinstance(value, str) else None
    except ValueError:
        return False
    return parsed is not None and str(parsed) == value


def _parse_datetime(value: object, field: str) -> datetime:
    if not isinstance(value, str):
        raise ValueError(f"{field} must be an ISO-8601 UTC datetime string")
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError as exc:
        raise ValueError(f"{field} must be an ISO-8601 UTC datetime string") from exc
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ValueError(f"{field} must include a UTC offset")
    return parsed.astimezone(UTC)
