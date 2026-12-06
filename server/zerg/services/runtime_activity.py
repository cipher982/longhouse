"""Process-wide activity tracking for idle-tenant sleep eligibility.

Counts interactive HTTP requests, SSE streams, and WebSocket connections so a
shard controller (host-agent) can tell whether a tenant container has been
genuinely idle without polling database state, holding tenant secrets, or
waking the container with HTTP probes.

Health probes and background Machine Agent keepalives (heartbeats, presence
polls, and the idle machine control socket) never reset the idle clock so a
tenant with an idle laptop can still sleep cleanly.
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

from zerg.runtime_boot import RUNTIME_BOOT_ID

logger = logging.getLogger(__name__)

_IDLE_IGNORED_EXACT_PATHS = frozenset(
    {
        "/api/health",
        "/api/readyz",
        "/api/livez",
        "/metrics",
        "/api/agents/heartbeat",
        "/api/agents/presence",
        "/api/agents/machine-presence",
        "/api/agents/machine-presence/policy",
        "/api/agents/machines/health",
        "/api/agents/session-state/health",
        "/api/agents/control/ws",
        "/api/users/me/client-presence",
    }
)
_IDLE_IGNORED_PREFIXES = (
    "/api/internal/",
    "/assets/",
    "/frontend-static/",
    "/static/",
)
ACTIVITY_FILE_NAME = ".runtime-activity.json"
DEFAULT_REPORT_INTERVAL_SECONDS = 10.0
_MIN_FLUSH_DEBOUNCE_SECONDS = 1.0


def is_probe_path(path: str) -> bool:
    """Return True when ``path`` is a probe or background poll that should not prevent idle sleep."""
    normalized = path.rstrip("/") or "/"
    return normalized in _IDLE_IGNORED_EXACT_PATHS or normalized.startswith(_IDLE_IGNORED_PREFIXES)


def _configured_report_interval(default: float = DEFAULT_REPORT_INTERVAL_SECONDS) -> float:
    raw = os.getenv("LONGHOUSE_ACTIVITY_REPORT_INTERVAL_SECONDS", "").strip()
    if not raw:
        return default
    try:
        value = float(raw)
    except ValueError:
        return default
    return max(1.0, min(60.0, value))


class _RuntimeActivityTracker:
    def __init__(self) -> None:
        now_mono = time.monotonic()
        now_wall = time.time()
        self._lock = threading.Lock()
        self._started_at = now_mono
        self._last_activity_at = now_mono
        self._last_activity_unix = now_wall
        self._active_requests = 0
        self._notify_loop: asyncio.AbstractEventLoop | None = None
        self._notify_event: asyncio.Event | None = None

    def set_flush_notifier(self, loop: asyncio.AbstractEventLoop | None, event: asyncio.Event | None) -> None:
        with self._lock:
            self._notify_loop = loop
            self._notify_event = event

    def _signal_flush(self) -> None:
        loop = self._notify_loop
        event = self._notify_event
        if loop is not None and event is not None and not loop.is_closed():
            try:
                loop.call_soon_threadsafe(event.set)
            except RuntimeError:
                pass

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
        transition = False
        with self._lock:
            transition = self._active_requests == 0
            self._active_requests += 1
            self._last_activity_at = now_mono
            self._last_activity_unix = now_wall
        if transition:
            self._signal_flush()
        return True

    def end(self, tracked: bool) -> None:
        if not tracked:
            return
        now_mono = time.monotonic()
        now_wall = time.time()
        transition = False
        with self._lock:
            self._active_requests = max(0, self._active_requests - 1)
            self._last_activity_at = now_mono
            self._last_activity_unix = now_wall
            transition = self._active_requests == 0
        if transition:
            self._signal_flush()

    @contextmanager
    def track(self, path: str) -> Iterator[None]:
        tracked = self.begin(path)
        try:
            yield
        finally:
            self.end(tracked)

    def snapshot(self, *, now: float | None = None) -> dict[str, float | int | str]:
        stamp = time.monotonic() if now is None else now
        wall = time.time()
        with self._lock:
            active = self._active_requests
            idle = 0.0 if active > 0 else max(0.0, stamp - self._last_activity_at)
            uptime = max(0.0, stamp - self._started_at)
            last_unix = wall if active > 0 else self._last_activity_unix
        return {
            "pid": os.getpid(),
            "runtime_boot_id": RUNTIME_BOOT_ID,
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


def runtime_activity_snapshot(*, now: float | None = None) -> dict[str, float | int | str]:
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
    interval_seconds: float | None = None,
) -> asyncio.Task[None]:
    """Start periodic + transition-triggered atomic updates to ``<data_dir>/.runtime-activity.json``."""
    global _reporter_task
    if _reporter_task is not None and not _reporter_task.done():
        return _reporter_task

    effective_interval = _configured_report_interval() if interval_seconds is None else max(1.0, interval_seconds)
    loop = asyncio.get_running_loop()
    flush_event = asyncio.Event()
    _tracker.set_flush_notifier(loop, flush_event)

    async def _loop() -> None:
        last_flush = 0.0
        try:
            while True:
                flush_event.clear()
                try:
                    await asyncio.to_thread(write_runtime_activity_file, data_dir)
                    last_flush = time.monotonic()
                except asyncio.CancelledError:
                    raise
                except Exception:
                    logger.debug("runtime activity report failed", exc_info=True)
                try:
                    await asyncio.wait_for(flush_event.wait(), timeout=effective_interval)
                except asyncio.TimeoutError:
                    continue
                # Debounce bursts of transitions to avoid hammering disk.
                remaining_debounce = _MIN_FLUSH_DEBOUNCE_SECONDS - (time.monotonic() - last_flush)
                if remaining_debounce > 0:
                    await asyncio.sleep(remaining_debounce)
        finally:
            _tracker.set_flush_notifier(None, None)

    _reporter_task = asyncio.create_task(_loop(), name="runtime-activity-reporter")
    return _reporter_task


async def stop_runtime_activity_reporter() -> None:
    global _reporter_task
    task, _reporter_task = _reporter_task, None
    _tracker.set_flush_notifier(None, None)
    if task is None:
        return
    if not task.done():
        task.cancel()
    await asyncio.gather(task, return_exceptions=True)
