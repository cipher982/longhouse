"""Push the machine directory to browsers as control channels come and go.

The directory is small and built from the in-memory control-channel registry
plus the owner's enrollments, so the stream rebuilds it whole on every wake
and sends it only when it changed. There is no delta protocol and no replay:
every connection starts with a full snapshot, which is also what a reconnect
after a missed wake needs.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from typing import Any

from zerg.schemas.machines import MachineDirectoryResponse
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.machine_status import directory_entry_response
from zerg.services.machines_directory import build_machines_directory
from zerg.services.machines_directory import recent_provider_order
from zerg.services.session_pubsub import TOPIC_MACHINES
from zerg.services.session_pubsub import get_pubsub

# How often the stream checks for a closed client and retries a failed read.
_POLL_TIMEOUT_SECS = 5.0


def machines_directory_response(
    *,
    owner_id: int,
    enrollments: list[dict[str, Any]],
    provider_order: tuple[str, ...] = (),
) -> MachineDirectoryResponse:
    """The served directory body, shared by the REST reads and the stream."""

    entries = build_machines_directory(owner_id=owner_id, enrollments=enrollments, provider_order=provider_order)
    return MachineDirectoryResponse(machines=[directory_entry_response(entry.to_response()) for entry in entries])


def _signature(body: dict[str, Any]) -> str:
    # last_seen_at moves on every heartbeat of an online machine. Alone it
    # changes nothing a surface shows, so it must not count as a change; any
    # real transition also moves online, supports or readiness.
    machines = [{key: value for key, value in machine.items() if key != "last_seen_at"} for machine in body.get("machines", [])]
    return json.dumps(machines, sort_keys=True, separators=(",", ":"))


async def stream_machines_directory(
    request,
    *,
    owner_id: int,
    read_enrollments: Callable[[int], list[dict[str, Any]]],
):
    """SSE generator: a ``machines`` snapshot on connect, then one per change.

    Each event's data is the ``GET /api/timeline/machines`` body. Its id is
    ``<stream_epoch>:<seq>`` for tracing only; a reconnect always starts with
    a fresh snapshot, so the stream never reads Last-Event-ID. Liveness is
    sse_starlette's ping comment.
    """

    bus = get_pubsub()
    stream_epoch = bus.stream_epoch
    cursor = bus.peek_latest_seq(TOPIC_MACHINES)
    sent: str | None = None
    # A read is owed until one succeeds: the snapshot, or a wake whose read
    # failed. Wakes are rare, so a failed read retries on the next tick rather
    # than waiting for the next transition.
    owed = True

    with bus.subscribe(TOPIC_MACHINES) as subscription:
        while not await request.is_disconnected():
            if owed:
                try:
                    enrollments = await asyncio.to_thread(read_enrollments, owner_id)
                except CatalogReadError:
                    enrollments = None
                if enrollments is not None:
                    owed = False
                    provider_order = await asyncio.to_thread(recent_provider_order, owner_id)
                    body = machines_directory_response(
                        owner_id=owner_id,
                        enrollments=enrollments,
                        provider_order=provider_order,
                    ).model_dump(mode="json")
                    signature = _signature(body)
                    if signature != sent:
                        sent = signature
                        yield {
                            "event": "machines",
                            "id": f"{stream_epoch}:{cursor}",
                            "data": json.dumps(body, separators=(",", ":")),
                        }

            message = await subscription.next_message(timeout=_POLL_TIMEOUT_SECS)
            if message is None:
                continue
            # A burst of transitions is one rebuild.
            for queued in [message, *subscription.drain_nowait_messages()]:
                cursor = max(cursor, queued.seq)
                if queued.payload.get("owner_id") == owner_id:
                    owed = True
