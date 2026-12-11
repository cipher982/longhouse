"""Write admission for one Runtime Host process.

Writes are open from boot. On SIGTERM the process closes admission once
(`begin_shutdown`): mutating requests that still arrive get the typed 503
`runtime_restarting`, clients see the host lifecycle as "updating", and requests
already admitted finish. A restart creates a new epoch.
"""

from __future__ import annotations

import asyncio
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from uuid import uuid4

# schemas/host_link.yml default_horizons_seconds.draining
DEFAULT_DRAIN_HORIZONS_SECONDS = {"expected_back_by": 30, "deadline": 360, "cutoff": 960}


def _format_time(value: datetime | None) -> str | None:
    if value is None:
        return None
    return value.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")


class RuntimeAdmission:
    def __init__(self) -> None:
        self.runtime_epoch = uuid4().hex
        self._in_flight = 0
        self._horizons: dict[str, datetime] | None = None
        # Set once writes close. A request that waits on a machine reply watches
        # it so that wait does not hold the departing process.
        self._writes_closing = asyncio.Event()

    def begin_shutdown(self) -> bool:
        """Close admission. Synchronous so a signal handler can call it; False if already closed."""
        if self._horizons is not None:
            return False
        now = datetime.now(timezone.utc)
        self._horizons = {key: now + timedelta(seconds=seconds) for key, seconds in DEFAULT_DRAIN_HORIZONS_SECONDS.items()}
        self._writes_closing.set()
        return True

    @property
    def admission(self) -> str:
        return "open" if self._horizons is None else "draining"

    @property
    def writes_closing(self) -> bool:
        return self._writes_closing.is_set()

    async def wait_until_writes_close(self) -> None:
        await self._writes_closing.wait()

    def host_lifecycle(self) -> dict[str, Any]:
        horizons = self._horizons or {}
        return {
            "type": "host.lifecycle",
            "state": "serving" if self._horizons is None else "updating",
            "runtime_epoch": self.runtime_epoch,
            "attempt_id": None,
            "phase": None,
            "expected_back_by": _format_time(horizons.get("expected_back_by")),
            "deadline": _format_time(horizons.get("deadline")),
            "cutoff": _format_time(horizons.get("cutoff")),
        }

    def snapshot(self) -> dict[str, Any]:
        return {
            "runtime_epoch": self.runtime_epoch,
            "admission": self.admission,
            "claim": None if self._horizons is None else self.host_lifecycle(),
            "runtime_in_flight": self._in_flight,
        }

    async def try_admit(self, *, path: str) -> tuple[bool, dict[str, Any]]:
        """Count one background or request writer in flight, or return the 503 body."""
        if self._horizons is not None:
            return False, self.restarting_payload(path=path)
        self._in_flight += 1
        return True, self.snapshot()

    def restarting_payload(self, *, path: str) -> dict[str, Any]:
        """K1 body for a request this process will not serve."""
        return {
            **self.snapshot(),
            "retryable": True,
            "code": "runtime_restarting",
            "message": "Runtime is restarting; retry after reopen with the same request identity.",
            "path": path,
        }

    async def release(self) -> None:
        self._in_flight = max(0, self._in_flight - 1)


_RUNTIME_ADMISSION = RuntimeAdmission()


def runtime_admission() -> RuntimeAdmission:
    return _RUNTIME_ADMISSION
