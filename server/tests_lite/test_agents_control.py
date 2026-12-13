import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

from tests_lite.live_catalog_harness import provision_live_catalog
from zerg.catalogd.schema import create_catalog_engine
from zerg.models.live_store import LiveMachineControlOperation
from zerg.routers.agents_control import CONTROL_HEARTBEAT_TIMEOUT_SECS
from zerg.routers.agents_control import _control_identity
from zerg.routers.agents_control import _reconcile_machine_control_operation_result
from zerg.services.catalogd_supervisor import catalogd_paths


def _seed_running_control_operation(*, owner_id: int, device_id: str, command_id: str) -> str:
    """Leave the row a prepared control command leaves behind in the live catalog.

    ``control.command.prepare.v2`` writes exactly this row once it has resolved
    a grant; the grant resolution itself is pinned in
    ``tests_lite/test_catalogd_control_commands.py``. What the control channel
    needs is the pending operation a Machine Agent result arrives for.
    """

    database_path, _socket_path = catalogd_paths()
    engine = create_catalog_engine(database_path)
    now = datetime.now(UTC).replace(microsecond=0)
    operation_id = str(uuid4())
    try:
        with Session(engine) as db:
            db.add(
                LiveMachineControlOperation(
                    id=operation_id,
                    owner_id=owner_id,
                    session_id=str(uuid4()),
                    device_id=device_id,
                    provider="codex",
                    command_type="session.send_text",
                    command_id=command_id,
                    status="running",
                    request_json=json.dumps({"payload": {"text": "continue"}}, sort_keys=True),
                    timeout_secs=15,
                    started_at=now,
                    created_at=now,
                    updated_at=now,
                    expires_at=now + timedelta(seconds=45),
                )
            )
            db.commit()
    finally:
        engine.dispose()
    return operation_id


def _read_control_operation(operation_id: str) -> dict:
    database_path, _socket_path = catalogd_paths()
    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            operation = db.get(LiveMachineControlOperation, operation_id)
            assert operation is not None
            return {
                "status": str(operation.status),
                "result_json": operation.result_json,
                "error_json": operation.error_json,
                "finished_at": operation.finished_at,
                "expires_at": operation.expires_at,
            }
    finally:
        engine.dispose()


def test_control_heartbeat_timeout_drops_a_sleeping_laptop_within_35_seconds():
    # The engine heartbeats every 10 s; the watchdog must outlast three missed
    # beats yet show a silently sleeping machine offline within ~35 s.
    engine_heartbeat_interval_secs = 10
    assert CONTROL_HEARTBEAT_TIMEOUT_SECS >= 3 * engine_heartbeat_interval_secs
    assert CONTROL_HEARTBEAT_TIMEOUT_SECS <= 35


def test_auth_disabled_control_channel_preserves_valid_device_token_identity():
    token = SimpleNamespace(owner_id=7, device_id="device-7")

    assert _control_identity({"device_id": "device-7"}, token, auth_disabled=True) == (7, "device-7")


def test_control_channel_rejects_token_device_mismatch():
    token = SimpleNamespace(owner_id=7, device_id="device-7")

    assert _control_identity({"device_id": "other-device"}, token, auth_disabled=True) is None


@pytest.mark.asyncio
async def test_machine_control_result_finishes_the_operation_in_the_live_catalog():
    """Only a terminal result from the operation's owner may finish it."""

    with provision_live_catalog():
        command_id = f"managed-control:{uuid4()}:session.send_text"
        operation_id = _seed_running_control_operation(owner_id=7, device_id="cinder", command_id=command_id)
        other_command_id = f"managed-control:{uuid4()}:session.send_text"
        other_operation_id = _seed_running_control_operation(owner_id=8, device_id="cinder", command_id=other_command_id)

        matched = await _reconcile_machine_control_operation_result(
            {
                "type": "command_result",
                "command_id": command_id,
                "ok": True,
                "result": {"exit_code": 0, "stdout": "accepted"},
            },
            owner_id=7,
            device_id="cinder",
        )
        stray = await _reconcile_machine_control_operation_result(
            {"type": "command_result", "command_id": f"managed-control:{uuid4()}:session.send_text", "ok": True, "result": {}},
            owner_id=7,
            device_id="cinder",
        )
        # A control channel authenticates as exactly one owner, so a result
        # naming another owner's command must not finish that owner's operation.
        cross_owner = await _reconcile_machine_control_operation_result(
            {
                "type": "command_result",
                "command_id": other_command_id,
                "ok": True,
                "result": {"exit_code": 0, "stdout": "stolen"},
            },
            owner_id=7,
            device_id="cinder",
        )
        operation = _read_control_operation(operation_id)
        other_operation = _read_control_operation(other_operation_id)

    assert matched is True
    assert operation["status"] == "succeeded"
    assert operation["error_json"] is None
    assert operation["finished_at"] is not None
    assert operation["expires_at"] is None

    assert stray is False
    assert cross_owner is False
    assert other_operation["status"] == "running"
    assert other_operation["result_json"] is None


@pytest.mark.asyncio
async def test_indeterminate_machine_control_result_does_not_finish_operation():
    with provision_live_catalog():
        command_id = f"managed-control:{uuid4()}:session.send_text"
        operation_id = _seed_running_control_operation(owner_id=7, device_id="cinder", command_id=command_id)

        matched = await _reconcile_machine_control_operation_result(
            {
                "type": "command_result",
                "command_id": command_id,
                "ok": False,
                "error": {
                    "code": "command_indeterminate",
                    "message": "accepted before the outcome was recorded",
                },
            },
            owner_id=7,
            device_id="cinder",
        )
        operation = _read_control_operation(operation_id)

    assert matched is False
    assert operation["status"] == "running"
    assert operation["finished_at"] is None


@pytest.mark.asyncio
async def test_malformed_success_result_does_not_finish_operation():
    with provision_live_catalog():
        command_id = f"managed-control:{uuid4()}:session.send_text"
        operation_id = _seed_running_control_operation(owner_id=7, device_id="cinder", command_id=command_id)

        matched = await _reconcile_machine_control_operation_result(
            {"type": "command_result", "command_id": command_id, "ok": True, "result": {"stdout": "accepted"}},
            owner_id=7,
            device_id="cinder",
        )
        operation = _read_control_operation(operation_id)

    assert matched is False
    assert operation["status"] == "running"
    assert operation["finished_at"] is None


@pytest.mark.asyncio
async def test_control_live_preview_consumer_forwards_progress_and_survives_errors(monkeypatch):
    import asyncio
    from datetime import UTC
    from datetime import datetime
    from types import SimpleNamespace

    from zerg.routers import agents_control
    from zerg.routers import runtime as runtime_router

    seen: list[list[str]] = []

    async def fake_apply(payload, response, db, token, _single=None, *, observed=False):
        seen.append([ev.kind for ev in payload.events])
        if len(seen) == 1:
            raise RuntimeError("transient error")
        return SimpleNamespace(accepted=len(payload.events))

    monkeypatch.setattr(runtime_router, "apply_runtime_observation_batch", fake_apply)
    queue: asyncio.Queue[list[dict]] = asyncio.Queue(maxsize=4)
    task = asyncio.create_task(agents_control._consume_control_live_previews(queue=queue, token=None, device_id="dev-box"))
    try:
        ev = {
            "runtime_key": "claude:s1",
            "session_id": str(uuid4()),
            "provider": "claude",
            "device_id": "dev-box",
            "source": "claude_print",
            "kind": "progress_signal",
            "occurred_at": datetime.now(UTC).isoformat(),
            "dedupe_key": "stdout:1",
            "payload": {"live_text": "hello"},
        }
        await queue.put([ev])
        await queue.put([{**ev, "dedupe_key": "stdout:2"}])
        for _ in range(50):
            if len(seen) >= 2:
                break
            await asyncio.sleep(0.01)
        assert seen == [["progress_signal"], ["progress_signal"]]
    finally:
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass
