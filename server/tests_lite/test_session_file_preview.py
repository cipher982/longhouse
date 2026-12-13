import asyncio
import logging
from types import SimpleNamespace
from unittest.mock import AsyncMock
from uuid import uuid4

import pytest
from fastapi import HTTPException
from fastapi import Response

from zerg.routers import timeline


def test_preview_uses_owned_session_machine(monkeypatch, caplog):
    caplog.set_level(logging.INFO, logger=timeline.__name__)
    session_id = uuid4()
    caller = SimpleNamespace(owner_id=7)
    session = SimpleNamespace(device_id="source", cwd="/project")

    def lookup(key, *, owner_id, include_hidden):
        assert key == session_id and owner_id == 7 and not include_hidden
        return session, None, "1"

    command = AsyncMock(return_value=SimpleNamespace(transport_ok=True, message={"ok": True, "result": {"preview_base64": "b2s="}}))
    monkeypatch.setattr(timeline, "read_live_catalog_session", lookup)
    monkeypatch.setattr(timeline, "get_machine_control_channel_registry", lambda: SimpleNamespace(send_command=command))
    response = Response()
    assert asyncio.run(timeline.preview_session_file(session_id, response, "a.md", caller)) == {"data": "b2s="}
    assert "no-store" in response.headers["Cache-Control"]
    command.assert_awaited_once_with(
        owner_id=7,
        session_id=str(session_id),
        device_id="source",
        payload={"path": "a.md"},
        command_type="session.preview_link",
        timeout_secs=10,
    )
    assert "File preview served" in caplog.text
    command.return_value = SimpleNamespace(transport_ok=True, message={"ok": False, "error": "private.md"})
    with pytest.raises(HTTPException) as denied:
        asyncio.run(timeline.preview_session_file(session_id, response, "private.md", caller))
    assert denied.value.status_code == 404
    assert "File preview denied" in caplog.text
    assert "private.md" not in caplog.text
    assert "b2s=" not in caplog.text
    session = None
    with pytest.raises(HTTPException) as error:
        asyncio.run(timeline.preview_session_file(session_id, response, "a.md", caller))
    assert error.value.status_code == 404
    assert command.await_count == 2
