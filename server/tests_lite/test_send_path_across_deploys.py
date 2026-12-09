"""A send must survive the edge and a deploy's drain with a truthful, typed answer.

Measured on a disposable canary tenant (2026-12-09):

- A failed Console turn start answered 502 with a typed JSON body. Cloudflare
  replaces any origin 502 or 504 with its own HTML page, so the browser saw an
  HTML error and re-sent the message as if the edge had dropped it.
"""

from __future__ import annotations

from types import SimpleNamespace
from uuid import uuid4

import pytest
from fastapi import HTTPException

# Statuses Cloudflare replaces with its own HTML page.
_EDGE_REPLACED = {502, 504}


def test_input_failure_statuses_pass_the_edge():
    from zerg.services.input_failure_copy import INPUT_FAILED_STATUS
    from zerg.services.input_failure_copy import INPUT_OUTCOME_UNKNOWN_STATUS

    assert INPUT_FAILED_STATUS == 424
    assert INPUT_OUTCOME_UNKNOWN_STATUS == 503
    assert not {INPUT_FAILED_STATUS, INPUT_OUTCOME_UNKNOWN_STATUS} & _EDGE_REPLACED


@pytest.mark.asyncio
async def test_failed_console_turn_start_is_a_typed_424(monkeypatch):
    from zerg.routers import session_chat
    from zerg.routers.session_chat import SessionInputRequest

    async def failed_start(**_kwargs):
        return SimpleNamespace(
            turn_id=uuid4(),
            run_id=uuid4(),
            state="failed",
            created=True,
            receipt_id=uuid4(),
            error_code="provider_launch_failed",
            error="provider refused to start",
            is_fresh=True,
            origin="user",
        )

    monkeypatch.setattr(session_chat, "enqueue_catalog_console_turn", failed_start)

    with pytest.raises(HTTPException) as excinfo:
        await session_chat._enqueue_console_turn_input(
            source_session=SimpleNamespace(id=uuid4()),
            owner_id=7,
            body=SessionInputRequest(text="start", client_request_id="fail-1"),
            uploads=None,
        )

    assert excinfo.value.status_code == 424
    detail = excinfo.value.detail
    assert detail["code"] == "provider_launch_failed"
    assert detail["disposition"] == "accepted"
    assert detail["delivery_status"] == "failed"
    assert detail["client_request_id"] == "fail-1"
    assert detail["turn"]["state"] == "failed"
