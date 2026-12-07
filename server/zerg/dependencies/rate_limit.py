"""In-process request rate limits for abuse-prone browser routes.

One tenant runs in one container, so a process-local sliding window is enough.
State resets on restart and is not shared between processes; that is the
accepted trade for no extra moving parts. Limits are generous for a person
using the app and tight for a script.

Per-IP keys come from ``get_client_ip``: behind a proxy that is only the real
caller when ``TRUSTED_PROXY_HOPS`` is set; otherwise every caller shares the
proxy's address, which for a one-owner tenant just means one shared bucket.
"""

from __future__ import annotations

import math
import time
from collections import OrderedDict
from collections import deque
from collections.abc import Callable
from threading import Lock

from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import status

from zerg.auth.client_ip import get_client_ip
from zerg.dependencies.browser_auth import get_current_browser_caller

# Ceiling on distinct keys, so a spoofed key space cannot grow memory.
_MAX_KEYS = 4096

_LOCK = Lock()
_BUCKETS: OrderedDict[str, deque[float]] = OrderedDict()


def reset_rate_limits() -> None:
    """Forget every bucket (tests)."""
    with _LOCK:
        _BUCKETS.clear()


def check_rate_limit(key: str, *, limit: int, window_seconds: float) -> int | None:
    """Count one hit for ``key``. Returns ``Retry-After`` seconds when over the limit, else None."""
    now = time.monotonic()
    with _LOCK:
        bucket = _BUCKETS.get(key)
        if bucket is None:
            bucket = _BUCKETS[key] = deque()
        cutoff = now - window_seconds
        while bucket and bucket[0] <= cutoff:
            bucket.popleft()
        if len(bucket) >= limit:
            _BUCKETS.move_to_end(key)
            return max(math.ceil(window_seconds - (now - bucket[0])), 1)
        bucket.append(now)
        _BUCKETS.move_to_end(key)
        while len(_BUCKETS) > _MAX_KEYS:
            _BUCKETS.popitem(last=False)
    return None


def _too_many(retry_after: int) -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_429_TOO_MANY_REQUESTS,
        detail={"code": "rate_limited", "message": "Too many requests. Try again shortly."},
        headers={"Retry-After": str(retry_after)},
    )


def enforce_account_limit(bucket: str, caller, *, limit: int, window_seconds: float) -> None:
    """Inline form of ``limit_per_account`` for a route that limits only some requests."""
    owner = getattr(caller, "owner_id", None)
    if owner is None:
        owner = getattr(caller, "id", None)
    retry_after = check_rate_limit(f"{bucket}:acct:{owner}", limit=limit, window_seconds=window_seconds)
    if retry_after is not None:
        raise _too_many(retry_after)


def limit_per_ip(bucket: str, *, limit: int, window_seconds: float) -> Callable[[Request], None]:
    """Dependency: at most ``limit`` calls per client address per window. Runs before auth."""

    def dependency(request: Request) -> None:
        retry_after = check_rate_limit(f"{bucket}:ip:{get_client_ip(request)}", limit=limit, window_seconds=window_seconds)
        if retry_after is not None:
            raise _too_many(retry_after)

    return dependency


def limit_per_account(
    bucket: str,
    *,
    limit: int,
    window_seconds: float,
    caller_dependency: Callable = get_current_browser_caller,
) -> Callable:
    """Dependency: at most ``limit`` calls per signed-in account per window.

    Depends on the caller resolver so an unauthenticated request is refused as
    401 before it can fill an account's bucket.
    """

    def dependency(request: Request, caller=Depends(caller_dependency)) -> None:
        owner = getattr(caller, "owner_id", None)
        if owner is None:
            owner = getattr(caller, "id", None)
        key = f"{bucket}:acct:{owner}" if owner is not None else f"{bucket}:ip:{get_client_ip(request)}"
        retry_after = check_rate_limit(key, limit=limit, window_seconds=window_seconds)
        if retry_after is not None:
            raise _too_many(retry_after)

    return dependency


__all__ = ["check_rate_limit", "enforce_account_limit", "limit_per_account", "limit_per_ip", "reset_rate_limits"]
