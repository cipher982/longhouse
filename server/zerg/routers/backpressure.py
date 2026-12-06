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

from fastapi import HTTPException

CATALOG_BACKPRESSURE_RETRY_AFTER_SECONDS = 5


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
            "retryable": code == "catalog_unavailable",
        },
        headers=catalog_backpressure_headers(),
    )
