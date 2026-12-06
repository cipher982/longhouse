"""Process-wide activity tracking for idle-tenant sleep eligibility.

Counts non-probe HTTP requests, SSE streams, and WebSocket connections so a
shard controller (host-agent) can tell whether a tenant container has been
genuinely idle without polling database state, holding tenant secrets, or
waking the container with HTTP probes.

Probe paths (``/api/health``, ``/api/readyz``, ``/metrics``, ``/api/internal/``)
never reset the idle clock so health checks cannot keep an idle container awake.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path
from typing import Iterator

logger = logging.getLogger(__name__)

_PROBE_EXACT_PATHS = frozenset({"/api/health", "/api/readyz", "/metrics"})
_PROBE_PREFIXES = ("/api/internal/",)
ACTIVITY_FILE_NAME = ".runtime-activity.json"
DEFAULT_REPORT_INTERVAL_SECONDS = 30.0


def is_probe_path(path: str) -> bool:
    return path in _PROBE_EXACT_PATHS or path.startswith(_PROBE_PREFIXES)


class _RuntimeActivityTracker:
    def __init__(self) -> None:
        now_mono = time.monotonic()
        now_wall = time.time()
        self._lock = threading.Lock()
        self._started_at = now_mono
        self._last_activity_at = now_mono
        self._last_activity_unix = now_wall
        self._active_requests = 0

    def reset_for_tests(self, *, now: float | None = None, wall_now: float | None = None) -> None:
        stamp = time.monotonic() if now is None else now
        wall = time.time() if wall_now is None else wall_now
        with self._lock:
            self._started_at = stamp
            self._last_activity_at = stamp
            self._last_activity_unix = wall
            self._active_requests = 0

    def begin(self, path: str) -> bool:
        if is_probe_path(path):
            return False
        now_mono = time.monotonic()
        now_wall = time.time()
        with self._lock:
            self._active_requests += 1
            self._last_activity_at = now_mono
            self._last_activity_unix = now_wall
        return True

    def end(self, tracked: bool) -> None:
        if not tracked:
            return
        now_mono = time.monotonic()
        now_wall = time.time()
        with self._lock:
            self._active_requests = max(0, self._active_requests - 1)
            self._last_activity_at = now_mono
            self._last_activity_unix = now_wall

    @contextmanager
    def track(self, path: str) -> Iterator[None]:
        tracked = self.begin(path)
        try:
            yield
        finally:
            self.end(tracked)

    def snapshot(self, *, now: float | None = None) -> dict[str, float | int]:
        stamp = time.monotonic() if now is None else now
        wall = time.time()
        with self._lock:
            active = self._active_requests
            idle = 0.0 if active > 0 else max(0.0, stamp - self._last_activity_at)
            uptime = max(0.0, stamp - self._started_at)
            last_unix = wall if active > 0 else self._last_activity_unix
        return {
            "pid": os.getpid(),
            "active_requests": active,
            "idle_seconds": round(idle, 2),
            "uptime_seconds": round(uptime, 2),
            "last_activity_unix": round(last_unix, 3),
            "updated_at_unix": round(wall, 3),
        }


_tracker = _RuntimeActivityTracker()
_reporter_task: asyncio.Task[None] | None = None


def begin_runtime_activity(path: str) -> bool:
    return _tracker.begin(path)


def end_runtime_activity(tracked: bool) -> None:
    _tracker.end(tracked)


def runtime_activity_snapshot(*, now: float | None = None) -> dict[str, float | int]:
    return _tracker.snapshot(now=now)


def reset_runtime_activity_for_tests(*, now: float | None = None, wall_now: float | None = None) -> None:
    _tracker.reset_for_tests(now=now, wall_now=wall_now)


def write_runtime_activity_file(data_dir: Path) -> Path:
    """Atomically write the latest activity snapshot for same-host observers."""
    data_dir.mkdir(parents=True, exist_ok=True)
    target = data_dir / ACTIVITY_FILE_NAME
    payload = json.dumps(_tracker.snapshot(), sort_keys=True, separators=(",", ":")).encode("utf-8") + b"\n"
    fd, tmp_name = tempfile.mkstemp(prefix=f".{ACTIVITY_FILE_NAME}.", dir=data_dir)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(payload)
            handle.flush()
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, target)
    finally:
        try:
            os.unlink(tmp_name)
        except FileNotFoundError:
            pass
    return target


def start_runtime_activity_reporter(
    data_dir: Path,
    *,
    interval_seconds: float = DEFAULT_REPORT_INTERVAL_SECONDS,
) -> asyncio.Task[None]:
    """Start periodic atomic updates to ``<data_dir>/.runtime-activity.json``."""
    global _reporter_task
    if _reporter_task is not None and not _reporter_task.done():
        return _reporter_task

    async def _loop() -> None:
        while True:
            try:
                await asyncio.to_thread(write_runtime_activity_file, data_dir)
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.debug("runtime activity report failed", exc_info=True)
            await asyncio.sleep(max(1.0, interval_seconds))

    _reporter_task = asyncio.create_task(_loop(), name="runtime-activity-reporter")
    return _reporter_task


async def stop_runtime_activity_reporter() -> None:
    global _reporter_task
    task, _reporter_task = _reporter_task, None
    if task is None:
        return
    if not task.done():
        task.cancel()
    await asyncio.gather(task, return_exceptions=True)
