"""Tell clients the runtime is going away, from the SIGTERM handler.

`begin_runtime_shutdown` runs inside uvicorn's signal handler (see
`zerg.cli.serve.RuntimeServer`): it closes write admission at once and schedules
one lifecycle announcement on the server's event loop. Requests already admitted
finish; uvicorn's graceful shutdown waits for them.
"""

from __future__ import annotations

import asyncio
import logging

from zerg.services.runtime_admission import runtime_admission

logger = logging.getLogger(__name__)


def begin_runtime_shutdown(loop: asyncio.AbstractEventLoop | None) -> bool:
    """Close admission and announce "updating". False when shutdown had already begun."""
    if not runtime_admission().begin_shutdown():
        return False
    if loop is not None:
        loop.call_soon_threadsafe(lambda: loop.create_task(announce_runtime_shutdown(), name="runtime-shutdown-announce"))
    return True


async def announce_runtime_shutdown() -> None:
    """Publish the "updating" lifecycle on every client channel, then end the long-lived ones."""
    from zerg.services.machine_control_channel import get_machine_control_channel_registry
    from zerg.services.session_pubsub import TOPIC_HOST_LIFECYCLE
    from zerg.services.session_pubsub import TOPIC_TIMELINE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.websocket.manager import topic_manager

    lifecycle = runtime_admission().host_lifecycle()
    # drain_complete ends every event stream that watches these topics: the
    # process serves nothing more, and a stream left open would hold uvicorn's
    # graceful shutdown to its timeout.
    event = {"kind": "runtime_lifecycle", "host_lifecycle": lifecycle, "drain_complete": True}
    pubsub = get_pubsub()
    pubsub.publish(TOPIC_TIMELINE, event)
    pubsub.publish(TOPIC_HOST_LIFECYCLE, event)
    try:
        await get_machine_control_channel_registry().broadcast_host_lifecycle(lifecycle, close_after=True)
    except Exception:
        logger.exception("Could not publish host.lifecycle to machine control channels")
    try:
        from zerg.generated.ws_messages import Envelope

        await topic_manager.broadcast_to_topic(
            "system",
            Envelope.create(message_type="runtime_lifecycle", topic="system", data=event).model_dump(),
        )
        await topic_manager.close_all_for_host(code=1012, reason="host.lifecycle")
    except Exception:
        logger.exception("Could not publish runtime_lifecycle to system WebSockets")
