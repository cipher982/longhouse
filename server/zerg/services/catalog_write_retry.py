"""Write a catalog record late instead of losing the outcome it records.

The Machine Agent's answer, not the catalog write that records it, decides what
happened to a send. When catalogd's writer is busy (a post-deploy ANALYZE held
it for 16 s on david010 on 2026-12-03), a 1 s write deadline used to turn an
engine "ok" into "delivery unknown". The caller answers with the outcome it
knows and the record follows here.
"""

from __future__ import annotations

import asyncio
import logging
from typing import Awaitable
from typing import Callable

logger = logging.getLogger(__name__)

# About two minutes in total: longer than any observed writer stall, and the
# receipt sweeper's 90 s verdict is overwritten by a late "delivered".
RETRY_DELAYS_SECS: tuple[float, ...] = (0.5, 1.0, 2.0, 4.0, 8.0, 15.0, 30.0, 60.0)

_pending: set[asyncio.Task[None]] = set()


def retry_catalog_write(label: str, write: Callable[[], Awaitable[bool]]) -> None:
    """Retry ``write`` until it returns True or the delays run out.

    ``write`` must be idempotent: it runs again after a timeout that may have
    committed.
    """

    async def run() -> None:
        for delay in RETRY_DELAYS_SECS:
            await asyncio.sleep(delay)
            try:
                if await write():
                    logger.info("catalog write %s landed late", label)
                    return
            except Exception:
                logger.debug("catalog write %s retry failed", label, exc_info=True)
        logger.warning("catalog write %s still failing after %d retries", label, len(RETRY_DELAYS_SECS))

    task = asyncio.get_running_loop().create_task(run(), name=f"catalog-write-retry:{label}")
    _pending.add(task)
    task.add_done_callback(_pending.discard)


async def finish_input_receipt(
    *,
    receipt_id: str,
    delivery_request_id: str,
    status: str,
    error: str | None = None,
    durable_event_id: str | None = None,
) -> None:
    """Record a send's settled outcome; a slow catalog writes it late.

    The caller already knows the outcome and acts on it. Failing because the
    bookkeeping write missed its deadline told a client whose message was
    delivered that something broke.
    """

    from zerg.services.catalogd_supervisor import get_catalogd_client

    params = {
        "receipt_id": receipt_id,
        "delivery_request_id": delivery_request_id,
        "status": status,
        "error": str(error)[:500] if error else None,
        # The transcript event the Machine Agent says the send became: its
        # link by identity (session_input_links).
        "durable_event_id": durable_event_id if status == "delivered" and durable_event_id else None,
    }

    async def write() -> bool:
        catalogd = get_catalogd_client()
        if catalogd is None:
            return False
        result = await catalogd.call("session.input.finish.v2", params, timeout_seconds=1.0)
        from zerg.services.transcript_materializer import enqueue_transcripts
        from zerg.services.transcript_materializer import place_at

        def places() -> list[tuple[str | None, str | None]]:
            receipt = result.get("receipt") if isinstance(result, dict) else None
            if not isinstance(receipt, dict):
                return []
            # A link gives the delivered prompt its origin; a failure is a row of
            # its own (session-scoped, so any place reaches it).
            session_id = receipt.get("session_id")
            return [(str(session_id) if session_id else None, place_at(receipt.get("durable_event_at") or receipt.get("created_at")))]

        enqueue_transcripts(places, hook="input_finish")
        return True

    try:
        if await write():
            return
    except Exception:
        logger.warning("Receipt %s finish (%s) missed its deadline; retrying in the background", receipt_id, status, exc_info=True)
    retry_catalog_write(f"session.input.finish:{receipt_id}", write)
