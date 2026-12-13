"""Bounded pull protocol over the machine socket. File contents never enter JSON."""

from __future__ import annotations

import asyncio
import logging
from collections import deque
from uuid import UUID
from uuid import uuid4

from fastapi import HTTPException
from fastapi import Response
from fastapi.responses import StreamingResponse

from zerg.services.machine_control_channel import MachineControlChannelRegistry

logger = logging.getLogger(__name__)

BLOCK = 512 * 1024
LIMIT = 256 * 1024 * 1024
WINDOW = 3


def decode_block(frame: bytes) -> dict | None:
    """16-byte command UUID + big-endian u64 file size + raw payload."""
    if not 24 <= len(frame) <= BLOCK + 24:
        return None
    size = int.from_bytes(frame[16:24], "big")
    if size > LIMIT:
        return None
    return {"command_id": str(UUID(bytes=frame[:16])), "size": size, "block": memoryview(frame)[24:]}


async def deliver(registry: MachineControlChannelRegistry, owner: int, device: str, session: UUID, path: str) -> Response:
    ticket = str(uuid4())

    async def pull(payload: dict, command_id: str | None = None):
        command = await registry.send_command(
            owner_id=owner,
            device_id=device,
            session_id=str(session),
            command_type="session.file_block",
            payload=payload,
            command_id=command_id or str(uuid4()),
            timeout_secs=2 if payload.get("close") else 15,
        )
        if not command.transport_ok:
            logger.info("File preview unavailable owner=%s session=%s", owner, session)
            raise HTTPException(503, "Source machine unavailable")
        message = command.message or {}
        block = message.get("block")
        size = message.get("size")
        if not isinstance(block, memoryview) or not isinstance(size, int) or not 0 <= size <= LIMIT:
            logger.info("File preview denied owner=%s session=%s", owner, session)
            raise HTTPException(404, "File unavailable, restricted, or larger than 256 MiB")
        return size, block

    size, first = await pull({"path": path}, ticket)
    if len(first) != min(size, BLOCK):
        raise HTTPException(424, "Incomplete first block")
    headers = {
        "Content-Length": str(size),
        "Content-Disposition": "attachment",
        "Cache-Control": "private, no-store",
        "X-Content-Type-Options": "nosniff",
        "X-Accel-Buffering": "no",
    }
    logger.info("File preview served owner=%s session=%s", owner, session)
    if size <= BLOCK:
        return Response(first, media_type="application/octet-stream", headers=headers)

    async def stream():
        # Keep a small read window over high-latency connections. Advance only
        # after the ASGI consumer accepts a block. A short body fails Content-Length.
        pending = deque()
        offset = BLOCK
        try:
            yield first
            while pending or offset < size:
                while len(pending) < WINDOW and offset < size:
                    task = asyncio.create_task(pull({"transfer": ticket, "offset": offset}))
                    pending.append((offset, task))
                    offset += BLOCK
                start, task = pending.popleft()
                try:
                    total, data = await task
                except HTTPException:
                    raise OSError("File transfer interrupted") from None
                if total != size or len(data) != min(BLOCK, size - start):
                    raise OSError("File changed during transfer")
                yield data
        finally:
            for _, task in pending:
                task.cancel()
            await asyncio.gather(*(task for _, task in pending), return_exceptions=True)
            try:
                await pull({"transfer": ticket, "close": True})
            except HTTPException:
                pass  # Machine expires abandoned descriptors independently.

    return StreamingResponse(stream(), media_type="application/octet-stream", headers=headers)
