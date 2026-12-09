"""A send must survive the edge and a deploy's drain with a truthful, typed answer.

Two gaps measured on a disposable canary tenant (2026-12-09):

- A failed Console turn start answered 502 with a typed JSON body. Cloudflare
  replaces any origin 502 or 504 with its own HTML page, so the browser saw an
  HTML error and re-sent the message as if the edge had dropped it.
- A Console send in flight when a deploy's drain began held the departing
  process until the machine answered turn-start (7.7 s observed, up to the
  reply timeout), then failed to record that answer in the closed catalog and
  told the user it could not confirm the message was saved
  (``input_receipt_unknown``), although the turn was already stored.
"""

from __future__ import annotations

import asyncio
import time
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from uuid import uuid4

import pytest
from fastapi import HTTPException

# Statuses Cloudflare replaces with its own HTML page.
_EDGE_REPLACED = {502, 504}


def _starting_turn(session_id):
    return {
        "turn_id": str(uuid4()),
        "run_id": str(uuid4()),
        "receipt_id": str(uuid4()),
        "session_id": str(session_id),
        "thread_id": str(uuid4()),
        "state": "starting",
        "provider": "claude",
        "device_id": "cinder",
        "cwd": "/tmp/longhouse",
        "client_request_id": "send-1",
    }


class _Catalog:
    """catalogd that stores the turn, then (optionally) refuses the outcome write."""

    def __init__(self, turn, *, refuse_outcome: bool = False):
        self.turn = turn
        self.refuse_outcome = refuse_outcome
        self.calls: list[str] = []

    async def call(self, method, params, **_kwargs):
        self.calls.append(method)
        if method == "session.console.turn.enqueue.v2":
            return {"found": True, "created": True, "turn": dict(self.turn)}
        assert method == "session.console.turn.update.v2", method
        if self.refuse_outcome:
            raise RuntimeError("catalog writer admission is closed")
        return {"found": True, "applied": True, "turn": {**self.turn, "state": "active"}, "next_turn": None}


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


def _drain_payload(runtime, *, grace_seconds: float) -> dict[str, object]:
    return {
        "request_id": "drain-request",
        "deployment_id": "deployment",
        "target_id": "target",
        "generation": "7",
        "deadline_utc": (datetime.now(timezone.utc) + timedelta(seconds=grace_seconds + 1)).isoformat(),
        "grace_seconds": grace_seconds,
        "runtime_epoch": runtime.runtime_epoch,
    }


async def _quiet_catalog(_operation: str) -> dict[str, object]:
    return {"available": True, "state": "closed", "depth": 0, "accepting": False, "active_label": None}


@pytest.mark.asyncio
async def test_a_send_waiting_on_its_machine_does_not_hold_the_drain(monkeypatch):
    import zerg.services.console_turns as console_turns
    from zerg.services.console_turns import enqueue_catalog_console_turn
    from zerg.services.runtime_admission import RuntimeAdmission

    runtime = RuntimeAdmission()
    monkeypatch.setattr("zerg.services.runtime_admission._RUNTIME_ADMISSION", runtime)
    session_id = uuid4()
    catalog = _Catalog(_starting_turn(session_id))
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)

    class SilentMachine:
        """Takes the turn-start command and never answers inside the test."""

        def __init__(self):
            self.sent = asyncio.Event()

        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            self.sent.set()
            await asyncio.sleep(10)
            return SimpleNamespace(transport_ok=False, message=None, error="timed out")

    machine = SilentMachine()
    admitted, _ = await runtime.try_admit(path="/api/sessions/s/input")
    assert admitted

    async def request():
        try:
            return await enqueue_catalog_console_turn(
                owner_id=1,
                session_id=session_id,
                message="hello",
                client_request_id="send-1",
                registry=machine,
            )
        finally:
            await runtime.release()

    sending = asyncio.create_task(request())
    try:
        await asyncio.wait_for(machine.sent.wait(), 2)
        started = time.monotonic()
        drained = await runtime.drain(_drain_payload(runtime, grace_seconds=5), attempt_id="attempt", catalog_probe=_quiet_catalog)
        elapsed = time.monotonic() - started

        assert drained["state"] == "drained"
        assert elapsed < 1.0, elapsed
        outcome = await asyncio.wait_for(sending, 1)
        # Stored and starting: the successor re-sends the same run_id.
        assert outcome.state == "starting"
        assert outcome.error is None
        assert outcome.error_code is None
        assert catalog.calls == ["session.console.turn.enqueue.v2"]
    finally:
        sending.cancel()
        for task in list(console_turns._BACKGROUND_DISPATCH_TASKS):
            task.cancel()
        await asyncio.gather(sending, *console_turns._BACKGROUND_DISPATCH_TASKS, return_exceptions=True)


@pytest.mark.asyncio
async def test_a_stored_turn_whose_outcome_could_not_be_recorded_answers_starting(monkeypatch):
    from zerg.routers import session_chat
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.services.runtime_admission import RuntimeAdmission

    monkeypatch.setattr("zerg.services.runtime_admission._RUNTIME_ADMISSION", RuntimeAdmission())
    session_id = uuid4()
    catalog = _Catalog(_starting_turn(session_id), refuse_outcome=True)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)

    class Machine:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    monkeypatch.setattr("zerg.services.machine_control_channel.get_machine_control_channel_registry", lambda: Machine())

    response = await session_chat._enqueue_console_turn_input(
        source_session=SimpleNamespace(id=session_id),
        owner_id=1,
        body=SessionInputRequest(text="hello", client_request_id="send-1"),
        uploads=None,
    )

    assert response.disposition == "accepted"
    assert response.turn is not None
    assert response.turn.state == "starting"
    assert catalog.calls == ["session.console.turn.enqueue.v2", "session.console.turn.update.v2"]
