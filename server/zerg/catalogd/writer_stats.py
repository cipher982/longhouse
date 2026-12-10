"""Queue-wait and execution-time telemetry for the single catalogd writer."""

from __future__ import annotations

import os
import threading
import time
from bisect import bisect_left
from collections import deque

from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import HISTORY
from zerg.catalogd.writer_lanes import PRIMARY
from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS

CATALOG_WRITER_MAX_DEPTH_DEFAULT = 128
CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT = 8
_WRITER_HISTOGRAM_WINDOW = 256
_WRITER_RECENT_EXEC_WINDOW = 64
_WRITER_RETRY_AFTER_MIN_MS = 1_000
_WRITER_RETRY_AFTER_MAX_MS = 15_000
# The stretch after admission opens (a deploy's reopen, or a plain start) in which a long
# write is what a user feels as the deploy: in 2026-12 heartbeat-stamp retention held the
# writer 25-317 s in the five minutes after reopen. `after_open` reports the longest write
# that started in this window, so a deploy measure can read it per restart.
AFTER_OPEN_WINDOW_S = 300.0
LONG_HOLD_MS = 5_000.0


def thread_write_chars() -> int | None:
    """Bytes this thread has passed to write(2) so far, or None where /proc has no per-thread io (macOS)."""
    try:
        with open("/proc/thread-self/io", "rb") as handle:
            for line in handle:
                if line.startswith(b"wchar:"):
                    return int(line.split()[1])
    except (OSError, ValueError, IndexError):
        return None
    return None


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
        self._opened_at: float | None = time.time() if self._accepting else None
        self._after_open = self._empty_after_open()
        # Lifetime histograms across all labels, on the server's log-spaced
        # bounds: the rolling deques above cannot be merged across minutes,
        # these can (writer.stats.v2 -> the server's speed ledger).
        self._queue_wait_buckets = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
        self._exec_buckets = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
        self._queue_wait_sum_s = 0.0
        # Bytes each operation passed to write(2) on its thread: WAL appends for
        # writer operations, page copies for maintenance checkpoints. Lifetime
        # counters; the io ledger diffs them.
        self._write_chars: dict[str, int] = {}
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
            if not self._accepting:
                self._opened_at = time.time()
                self._after_open = self._empty_after_open()
            self._accepting = True
            return self._snapshot_unlocked()

    @staticmethod
    def _empty_after_open() -> dict:
        return {"max_exec_ms": 0.0, "max_label": None, "held_ms": 0.0, "writes": 0, "holds_over_5s": 0}

    def _after_open_unlocked(self, now: float) -> dict | None:
        if self._opened_at is None:
            return None
        return {
            "opened_at": round(self._opened_at, 3),
            "window_s": AFTER_OPEN_WINDOW_S,
            "complete": now >= self._opened_at + AFTER_OPEN_WINDOW_S,
            **{key: round(value, 2) if isinstance(value, float) else value for key, value in self._after_open.items()},
        }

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
            "after_open": self._after_open_unlocked(time.time()),
            "labels": labels,
            "write_chars_by_op": dict(self._write_chars),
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

    def record_write_chars(self, label: str, write_chars: int | None) -> None:
        if write_chars is None or write_chars < 0:
            return
        with self._lock:
            self._write_chars[label] = self._write_chars.get(label, 0) + write_chars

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
            started = time.time() - exec_s
            if self._opened_at is not None and self._opened_at <= started < self._opened_at + AFTER_OPEN_WINDOW_S:
                after = self._after_open
                after["writes"] += 1
                after["held_ms"] += exec_ms
                if exec_ms >= LONG_HOLD_MS:
                    after["holds_over_5s"] += 1
                if exec_ms > after["max_exec_ms"]:
                    after["max_exec_ms"] = exec_ms
                    after["max_label"] = label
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
