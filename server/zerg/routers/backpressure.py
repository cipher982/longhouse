"""Retry-After hints for catalog backpressure.

catalogd serializes every write through one writer, so when it is unavailable
the honest answer is not only "503" but "503, come back in N seconds". The
Machine Agent already paces each request lane by ``Retry-After``
(``engine/src/shipping/client.rs``), and without the header every machine
retried on its own cadence into the same queue: one 148s writer hold on
2026-11-13 became 3,315 refused ingest batches and 807 refused storage writes in
75 minutes, each retried seconds later.

Keep the value short. It is a queue-drain hint, not an outage estimate: the
client caps it per lane and its own backlog limiter shrinks work underneath it.
"""

from __future__ import annotations

import logging
import math

from fastapi import FastAPI
from fastapi import HTTPException
from fastapi import Request
from fastapi.responses import JSONResponse

from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable

logger = logging.getLogger(__name__)

CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS = 5

# Remote catalog codes that mean "busy or not ready, ask again", not "this
# request is wrong". A client treats every one of them like catalog_unavailable.
RETRYABLE_CATALOG_CODES = frozenset({"catalog_unavailable", "resource_exhausted", "deadline_exceeded", "admission_closed"})


def catalog_backpressure_headers(
    seconds: int = CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS,
) -> dict[str, str]:
    return {"Retry-After": str(seconds)}


def catalog_read_unavailable(exc: Exception) -> HTTPException:
    """The 503 for a ``CatalogReadError`` on a user read route.

    Carries ``Retry-After`` so a browser or phone paces its own retries
    instead of waiting for a click, and ``retryable`` in the body so a client
    can tell a catalog that is coming back from a request that will never work.
    """
    code = str(getattr(exc, "code", "") or "catalog_unavailable")
    return HTTPException(
        status_code=503,
        detail={
            "code": code,
            "message": str(getattr(exc, "message", "") or exc),
            # A full read lane or a read that ran out its budget is the same
            # wait as a catalog that is starting. Marking only
            # catalog_unavailable retryable made the web app show "Couldn't
            # refresh" with a Retry button for minutes after each deploy.
            "retryable": code in RETRYABLE_CATALOG_CODES,
        },
        headers=catalog_backpressure_headers(),
    )


def _retry_after_seconds(retry_after_ms: int | None) -> int:
    if not retry_after_ms or retry_after_ms <= 0:
        return CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS
    return max(1, min(CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS, math.ceil(retry_after_ms / 1000)))


def _catalog_wait_response(*, message: str, reason: str, outcome_unknown: bool, retry_after_seconds: int) -> JSONResponse:
    # No `code`: the web app and the iOS app already re-send an uncoded 503
    # under the same request ID, and a code would make each client branch on a
    # new value. `retryable` is what the web app's reads wait on.
    return JSONResponse(
        status_code=503,
        content={
            "detail": message,
            "reason": reason,
            "retryable": True,
            # A deadline means the answer was lost, not that nothing happened:
            # a write may have committed. Retries must reuse the caller's
            # idempotency key, as every send already does.
            "outcome_unknown": outcome_unknown,
        },
        headers=catalog_backpressure_headers(retry_after_seconds),
    )


async def _catalog_unavailable_handler(request: Request, exc: Exception) -> JSONResponse:
    assert isinstance(exc, CatalogUnavailable)
    logger.warning("catalog unavailable for %s %s: %s", request.method, request.url.path, exc)
    return _catalog_wait_response(
        message="Longhouse is catching up. Try again in a moment.",
        reason=str(exc),
        outcome_unknown=bool(exc.outcome_unknown),
        retry_after_seconds=CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS,
    )


async def _catalog_remote_error_handler(request: Request, exc: Exception) -> JSONResponse:
    assert isinstance(exc, CatalogRemoteError)
    if not exc.retryable:
        # Not a wait: keep it the server error it always was.
        raise exc
    logger.warning("catalog busy for %s %s: %s %s", request.method, request.url.path, exc.code, exc)
    return _catalog_wait_response(
        message="Longhouse is busy. Try again in a moment.",
        reason=str(exc.code),
        outcome_unknown=exc.code == "deadline_exceeded",
        retry_after_seconds=_retry_after_seconds(exc.retry_after_ms),
    )


def install_catalog_error_handlers(app: FastAPI) -> None:
    """Answer a catalog that is slow, busy or restarting with a typed 503 on every route.

    A route that does not catch catalog errors itself used to let them escape
    as a plain-text 500. Clients cannot tell that from a bug, so the web app
    showed sends as "Not sent" with a Retry button and the user clicked it
    until the catalog caught up (david010, 2026-12-08 and 12-09). The
    runtime-host continuity contract (K1) wants every such answer to be JSON
    with Retry-After that a client can wait on.
    """

    app.add_exception_handler(CatalogUnavailable, _catalog_unavailable_handler)
    app.add_exception_handler(CatalogRemoteError, _catalog_remote_error_handler)
