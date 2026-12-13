import asyncio
import hashlib
import logging
import tracemalloc
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from fastapi import HTTPException

from zerg.routers import timeline
from zerg.services.session_files import BLOCK
from zerg.services.session_files import LIMIT
from zerg.services.session_files import WINDOW
from zerg.services.session_files import decode_block


def test_binary_delivery(monkeypatch, caplog):
    caplog.set_level(logging.INFO, logger="zerg.services.session_files")
    session_id = uuid4()
    caller = SimpleNamespace(owner_id=7)
    session = SimpleNamespace(device_id="source")
    data = bytes(range(256)) * (BLOCK // 256)
    size = 64 * 1024 * 1024 + 73
    ticket = None
    offsets = []
    closed = False

    def lookup(key, *, owner_id, include_hidden):
        assert key == session_id and owner_id == 7 and not include_hidden
        return session, None, "1"

    async def command(*, owner_id, session_id, device_id, command_type, payload, command_id, timeout_secs):
        nonlocal ticket, closed
        assert owner_id == 7 and device_id == "source" and session_id == str(expected)
        assert command_type == "session.file_block"
        if "path" in payload:
            if payload["path"] == "private.md":
                return SimpleNamespace(transport_ok=True, message={"ok": False, "error": "private.md"})
            assert payload == {"path": "demo.pptx"}
            ticket = command_id
        else:
            assert payload["transfer"] == ticket
        offset = payload.get("offset", 0)
        offsets.append(offset)
        closed = payload.get("close", False)
        await asyncio.sleep(0)
        header = UUID(command_id).bytes + (0 if closed else size).to_bytes(8, "big")
        frame = decode_block(header + (b"" if closed else data[: min(BLOCK, size - offset)]))
        return SimpleNamespace(transport_ok=True, message=frame)

    expected = session_id
    monkeypatch.setattr(timeline, "read_live_catalog_session", lookup)
    monkeypatch.setattr(timeline, "get_machine_control_channel_registry", lambda: SimpleNamespace(send_command=command))

    async def run():
        nonlocal closed, session, size
        response = await timeline.preview_session_file(session_id, "demo.pptx", caller)
        assert "no-store" in response.headers["Cache-Control"]
        assert int(response.headers["Content-Length"]) == size
        digest = hashlib.sha256()
        tracemalloc.start()
        try:
            async for block in response.body_iterator:
                digest.update(block)
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        print(f"streamed {size} bytes with peak Python allocation {peak}")
        assert peak < 10 * 1024 * 1024
        reference = hashlib.sha256()
        for offset in range(0, size, BLOCK):
            reference.update(data[: min(BLOCK, size - offset)])
        assert reference.digest() == digest.digest()
        assert closed
        closed = False
        offsets.clear()
        response = await timeline.preview_session_file(session_id, "demo.pptx", caller)
        await anext(response.body_iterator)
        await anext(response.body_iterator)
        await response.body_iterator.aclose()
        assert closed and len(offsets) <= WINDOW + 2
        size = 0
        assert bytes((await timeline.preview_session_file(session_id, "demo.pptx", caller)).body) == b""
        with pytest.raises(HTTPException) as denied:
            await timeline.preview_session_file(session_id, "private.md", caller)
        assert denied.value.status_code == 404
        assert "File preview denied" in caplog.text and "private.md" not in caplog.text
        session = None
        with pytest.raises(HTTPException) as missing:
            await timeline.preview_session_file(session_id, "demo.pptx", caller)
        assert missing.value.status_code == 404

    asyncio.run(run())


def test_invalid_frames():
    assert decode_block(b"") is None
    assert decode_block(bytes(BLOCK + 25)) is None
    assert decode_block(bytes(16) + (LIMIT + 1).to_bytes(8, "big")) is None
