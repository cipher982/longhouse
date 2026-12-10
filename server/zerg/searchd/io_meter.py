"""Bytes searchd reads and writes, per request method.

After a restart searchd read 6-8 GB from disk in ten minutes (2026-12-10,
david010) and nothing said which work did it. Every SQLite call runs on a
worker thread, so the thread's own /proc counters taken around each job
attribute bytes to the method that submitted it. A summary is logged every
few minutes, largest readers first.
"""

from __future__ import annotations

import contextvars
import logging
import threading
import time
from concurrent.futures import ThreadPoolExecutor

logger = logging.getLogger(__name__)

SUMMARY_INTERVAL_SECONDS = 300.0
SUMMARY_MIN_BYTES = 1 << 20
_FIELDS = ("read_bytes", "rchar", "write_bytes", "wchar")

current_label: contextvars.ContextVar[str] = contextvars.ContextVar("searchd_io_label", default="unlabelled")
# What the call was about (a session id), for the one-line report of a heavy call.
current_subject: contextvars.ContextVar[str | None] = contextvars.ContextVar("searchd_io_subject", default=None)

# One call that reads or writes this much, or runs this long, is logged on its
# own: the five-minute summary says which method, this says which session.
HEAVY_CALL_BYTES = 256 * 1024 * 1024
HEAVY_CALL_SECONDS = 10.0


def thread_io() -> dict[str, int] | None:
    """This thread's cumulative IO counters, or None where /proc has none (macOS)."""
    try:
        with open("/proc/thread-self/io", "rb") as handle:
            text = handle.read().decode()
    except OSError:
        return None
    values: dict[str, int] = {}
    for line in text.splitlines():
        key, _, value = line.partition(":")
        if key in _FIELDS:
            values[key] = int(value)
    return values


class IoMeter:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._totals: dict[str, dict[str, int]] = {}
        self._logged: dict[str, dict[str, int]] = {}

    def record(self, label: str, before: dict[str, int] | None, after: dict[str, int] | None) -> None:
        if before is None or after is None:
            return
        with self._lock:
            bucket = self._totals.setdefault(label, {"calls": 0, **dict.fromkeys(_FIELDS, 0)})
            bucket["calls"] += 1
            for field in _FIELDS:
                bucket[field] += max(0, after.get(field, 0) - before.get(field, 0))

    def measure(self, label: str, function, *args, subject: str | None = None, **kwargs):
        before = thread_io()
        started = time.monotonic()
        try:
            return function(*args, **kwargs)
        finally:
            after = thread_io()
            self.record(label, before, after)
            _log_heavy_call(label, subject, time.monotonic() - started, before, after)

    def totals(self) -> dict[str, dict[str, int]]:
        with self._lock:
            return {label: dict(values) for label, values in self._totals.items()}

    def summary_since_last(self) -> list[tuple[str, dict[str, int]]]:
        """Per-label deltas since the previous call, largest disk readers first."""
        with self._lock:
            deltas = []
            for label, values in self._totals.items():
                seen = self._logged.get(label, {})
                delta = {key: values[key] - seen.get(key, 0) for key in values}
                if delta["calls"] or any(delta[field] for field in _FIELDS):
                    deltas.append((label, delta))
                self._logged[label] = dict(values)
        return sorted(deltas, key=lambda item: -(item[1]["read_bytes"] + item[1]["write_bytes"]))


METER = IoMeter()


class MeteredExecutor(ThreadPoolExecutor):
    """A ThreadPoolExecutor whose jobs count their thread's IO under the submitter's label."""

    def submit(self, fn, /, *args, **kwargs):
        return super().submit(METER.measure, current_label.get(), fn, *args, subject=current_subject.get(), **kwargs)


def _log_heavy_call(label: str, subject: str | None, seconds: float, before: dict[str, int] | None, after: dict[str, int] | None) -> None:
    if before is None or after is None:
        delta = {}
    else:
        delta = {field: max(0, after.get(field, 0) - before.get(field, 0)) for field in _FIELDS}
    heavy_bytes = max(delta.get("read_bytes", 0), delta.get("rchar", 0), delta.get("write_bytes", 0))
    if heavy_bytes < HEAVY_CALL_BYTES and seconds < HEAVY_CALL_SECONDS:
        return
    logger.info(
        "searchd heavy call %s subject=%s seconds=%.1f disk_read_mb=%.1f sqlite_read_mb=%.1f disk_write_mb=%.1f",
        label,
        subject,
        seconds,
        delta.get("read_bytes", 0) / 1e6,
        delta.get("rchar", 0) / 1e6,
        delta.get("write_bytes", 0) / 1e6,
        extra={"event": "searchd_heavy_call", "method": label, "subject": subject, "seconds": round(seconds, 3), **delta},
    )


def log_summary() -> None:
    rows = METER.summary_since_last()
    if sum(delta["read_bytes"] + delta["write_bytes"] for _label, delta in rows) < SUMMARY_MIN_BYTES:
        return
    logger.info(
        "searchd io %s",
        " ".join(
            f"{label}:calls={delta['calls']},disk_read_mb={delta['read_bytes'] / 1e6:.1f},sqlite_read_mb={delta['rchar'] / 1e6:.1f},"
            f"disk_write_mb={delta['write_bytes'] / 1e6:.1f}"
            for label, delta in rows[:8]
        ),
        extra={"event": "searchd_io", "by_method": {label: delta for label, delta in rows[:16]}},
    )


__all__ = ["METER", "MeteredExecutor", "current_label", "current_subject", "log_summary", "thread_io"]
