"""In-process request rate limits for abuse-prone browser routes.

One tenant runs in one container, so a process-local sliding window is enough.
State resets on restart and is not shared between processes; that is the
accepted trade for no extra moving parts. Limits are generous for a person
using the app and tight for a script.

Per-IP keys come from ``get_client_ip``: behind a proxy that is only the real
caller when ``TRUSTED_PROXY_HOPS`` is set; otherwise every caller shares the
proxy's address, so one stranger could spend everyone's allowance. Use a
per-IP limit only on a route that is useless to the owner without it (a
sign-in that hosted tenants refuse anyway); otherwise key on the caller's
account or cookie.

A server with sign-in disabled (local dev, test hosts, demo) has one account and
no stranger to protect it from, so it applies no limits: a QA run that enrolls
dozens of machines against one test host must not be refused.
"""

from __future__ import annotations

import hashlib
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
from zerg.config import get_settings
from zerg.dependencies.browser_auth import get_current_browser_caller

# Ceiling on distinct keys per table, so a spoofed key space cannot grow memory.
# Account keys sit in their own table: a flood of made-up client addresses or
# cookies must never push an account's bucket out and reset its limit.
_MAX_KEYS = 4096

_LOCK = Lock()
_ACCOUNT_BUCKETS: OrderedDict[str, deque[float]] = OrderedDict()
_CLIENT_BUCKETS: OrderedDict[str, deque[float]] = OrderedDict()


def reset_rate_limits() -> None:
    """Forget every bucket (tests)."""
    with _LOCK:
        _ACCOUNT_BUCKETS.clear()
        _CLIENT_BUCKETS.clear()


def check_rate_limit(key: str, *, limit: int, window_seconds: float) -> int | None:
    """Count one hit for ``key``. Returns ``Retry-After`` seconds when over the limit, else None."""
    if get_settings().auth_disabled:
        return None
    now = time.monotonic()
    with _LOCK:
        table = _ACCOUNT_BUCKETS if ":acct:" in key else _CLIENT_BUCKETS
        bucket = table.get(key)
        if bucket is None:
            bucket = table[key] = deque()
        cutoff = now - window_seconds
        while bucket and bucket[0] <= cutoff:
            bucket.popleft()
        if len(bucket) >= limit:
            table.move_to_end(key)
            return max(math.ceil(window_seconds - (now - bucket[0])), 1)
        bucket.append(now)
        table.move_to_end(key)
        while len(table) > _MAX_KEYS:
            table.popitem(last=False)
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


def limit_per_cookie(bucket: str, *, cookie_names: tuple[str, ...], limit: int, window_seconds: float) -> Callable[[Request], None]:
    """Dependency for a cookie-authenticated route that runs before auth resolves.

    Keyed on a hash of the caller's own cookie, so a stranger cannot spend the
    owner's allowance, which a per-address key would let them do whenever a
    proxy hides real addresses. A request with none of the cookies shares one
    anonymous bucket that no cookie holder draws from.
    """

    def dependency(request: Request) -> None:
        for name in cookie_names:
            value = request.cookies.get(name)
            if value:
                key = f"{bucket}:cookie:{hashlib.sha256(value.encode()).hexdigest()[:24]}"
                break
        else:
            key = f"{bucket}:cookie:none"
        retry_after = check_rate_limit(key, limit=limit, window_seconds=window_seconds)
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


__all__ = ["check_rate_limit", "enforce_account_limit", "limit_per_account", "limit_per_cookie", "limit_per_ip", "reset_rate_limits"]
