from __future__ import annotations

import asyncio
import json
import os
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from cryptography.fernet import Fernet
from sqlalchemy.orm import Session

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import zerg.services.managed_control_dispatcher as dispatcher_module
from tests_lite.live_catalog_harness import live_catalog  # noqa: F401
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveMachineControlOperation
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.services import catalogd_supervisor
from zerg.services.machine_control_channel import MachineControlCommandResponse
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_ANSWER_PAUSE
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_INTERRUPT
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_SEND_TEXT
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_STEER_TEXT
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_TERMINATE
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_TRANSPORT_NONE
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_UNAVAILABLE_ERROR
from zerg.services.managed_control_dispatcher import _engine_command_id
from zerg.services.managed_control_dispatcher import dispatch_managed_control_command
from zerg.services.managed_control_dispatcher import select_managed_control_transport


def _session(**overrides):
    values = {
        "id": uuid4(),
        "device_id": "cinder",
        "provider": "codex",
        "execution_home": "managed_local",
        "managed_transport": "codex_app_server",
    }
    values.update(overrides)
    return SimpleNamespace(**values)


@dataclass(frozen=True)
class _SeededControlLease:
    """The lease catalogd resolves a command against."""

    run_id: UUID
    catalog_connection_id: int
    adapter_connection_id: str
    lease_generation: str


def _seed_live_control_lease(
    database_path: Path,
    *,
    session_id: UUID,
    device_id: str = "cinder",
    provider: str = "codex",
) -> _SeededControlLease:
    """Leave in the live catalog what a Helm launch leaves there.

    catalogd's grant check refuses a command unless all three pieces are
    present: an open run on the primary thread, an attached connection carrying
    the adapter's own identity, and the control fact that identity published.
    Seeding is direct rather than driven through a heartbeat because the
    dispatcher is what is under test here, not evidence ingest.
    """

    now = datetime.now(UTC).replace(microsecond=0)
    thread_id = uuid4()
    run_id = uuid4()
    adapter_connection_id = str(uuid4())
    lease_generation = str(uuid4())
    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            db.add(
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider=provider,
                    environment="production",
                    device_id=device_id,
                    started_at=now,
                    primary_thread_id=str(thread_id),
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveSessionThread(
                    id=str(thread_id),
                    session_id=str(session_id),
                    provider=provider,
                    branch_kind="root",
                    is_primary=1,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveSessionRun(
                    id=str(run_id),
                    thread_id=str(thread_id),
                    provider=provider,
                    host_id=device_id,
                    launch_origin="longhouse_spawned",
                    started_at=now,
                )
            )
            lease = LiveSessionConnection(
                run_id=str(run_id),
                adapter_connection_id=adapter_connection_id,
                lease_generation=lease_generation,
                control_plane=contract_for_provider(provider).control_plane,
                acquisition_kind="spawned_control",
                state="attached",
                device_id=device_id,
                can_send_input=1,
                can_interrupt=1,
                can_terminate=1,
                acquired_at=now,
                last_health_at=now,
            )
            db.add(lease)
            db.commit()
            catalog_connection_id = int(lease.id)

        value = {
            "authority_class": "provider_control",
            "provider": provider,
            "session_id": str(session_id),
            "run_id": str(run_id),
            "connection_id": adapter_connection_id,
            "lease_generation": lease_generation,
            # Only what this provider's adapter can actually publish, so a
            # maintenance-tier provider cannot pass on a grant it never issues.
            "granted_operations": [
                operation for operation in ("interrupt", "send_input", "terminate") if getattr(contract_for_provider(provider), operation)
            ],
            "state": "attached",
            "lease_ttl_ms": 900_000,
            "source": f"{provider}_control_scan",
            "observed_at": now.isoformat(),
        }
        fact = ReducerFact(
            family="control",
            subject_key=f"connection:{adapter_connection_id}:{lease_generation}",
            source=f"{provider}_control_scan",
            source_epoch=lease_generation,
            source_seq=None,
            dedupe_key=canonical_evidence_hash({**value, "dedupe": now.isoformat()}),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=now,
            session_id=str(session_id),
        )
        with engine.begin() as connection:
            seq = _advance_commit_seq(connection, now)
            apply_state_from_facts(connection, [fact], received_at=now, commit_seq=seq)
    finally:
        engine.dispose()

    return _SeededControlLease(
        run_id=run_id,
        catalog_connection_id=catalog_connection_id,
        adapter_connection_id=adapter_connection_id,
        lease_generation=lease_generation,
    )


def _seed_lease_for_new_session(*, provider: str = "codex", device_id: str = "cinder") -> tuple[UUID, _SeededControlLease]:
    """Give one fresh session a controllable lease in the running live catalog."""

    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    session_id = uuid4()
    lease = _seed_live_control_lease(database_path, session_id=session_id, provider=provider, device_id=device_id)
    return session_id, lease


def _expected_control_grant(lease: _SeededControlLease) -> dict[str, object]:
    """The grant catalogd resolves from the seeded lease and puts on the frame."""

    return {
        "connection_id": lease.adapter_connection_id,
        "catalog_connection_id": lease.catalog_connection_id,
        "run_id": str(lease.run_id),
        "lease_generation": lease.lease_generation,
        "identity_source": "adapter_bound",
    }


def _read_control_operation(database_path: Path, *, command_id: str) -> dict[str, object]:
    """Read the operation catalogd durably recorded for one command."""

    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            operation = db.query(LiveMachineControlOperation).filter(LiveMachineControlOperation.command_id == command_id).one()
            return {
                "operation_id": str(operation.id),
                "owner_id": operation.owner_id,
                "session_id": str(operation.session_id),
                "device_id": operation.device_id,
                "provider": operation.provider,
                "command_type": operation.command_type,
                "status": operation.status,
                "request": json.loads(operation.request_json),
                "result": json.loads(operation.result_json) if operation.result_json else None,
                "error": json.loads(operation.error_json) if operation.error_json else None,
            }
    finally:
        engine.dispose()


def _control_operation_count(database_path: Path, *, session_id: UUID) -> int:
    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            return db.query(LiveMachineControlOperation).filter(LiveMachineControlOperation.session_id == str(session_id)).count()
    finally:
        engine.dispose()


class _FakeMachineWebSocket:
    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)


async def _clear_machine_registry():
    await get_machine_control_channel_registry().clear_for_tests()


@pytest.fixture(autouse=True)
def _reset_machine_registry():
    asyncio.run(_clear_machine_registry())
    yield
    asyncio.run(_clear_machine_registry())


async def _connect_fake_engine(*, owner_id: int = 42, supports: list[str] | None = None) -> _FakeMachineWebSocket:
    websocket = _FakeMachineWebSocket()
    await get_machine_control_channel_registry().register(
        owner_id=owner_id,
        device_id="cinder",
        machine_name="cinder",
        engine_build="abc123",
        supports=supports or ["codex.send"],
        websocket=websocket,
    )
    return websocket


async def _complete_first_machine_command(websocket: _FakeMachineWebSocket, result, *, timeout_secs: float = 10.0):
    # Bounded by time rather than by a fixed number of yields: a dispatch that
    # first reserves the operation in a real catalogd does socket I/O before it
    # writes the frame, and twenty `sleep(0)` yields elapse long before that.
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout_secs
    while not websocket.sent:
        if loop.time() >= deadline:
            raise AssertionError("expected a machine control command frame")
        await asyncio.sleep(0.005)
    command_id = str(websocket.sent[0]["command_id"])
    await get_machine_control_channel_registry().complete_command(
        {
            "type": "command_result",
            "command_id": command_id,
            **result,
        }
    )


def test_select_managed_control_transport_requires_engine_channel_even_with_runner_metadata():
    assert (
        select_managed_control_transport(
            _session(),
            owner_id=42,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
        )
        is None
    )


def test_engine_command_id_is_stable_and_bounded_for_long_request_ids():
    session = _session()
    first = _engine_command_id(
        session=session,
        command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
        request_id="request-" + "x" * 200,
        run_id=None,
    )
    second = _engine_command_id(
        session=session,
        command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
        request_id="request-" + "x" * 200,
        run_id=None,
    )
    assert first == second
    assert first is not None
    assert len(first) <= 96
    assert first.startswith(f"managed-control:{session.id}:")


def test_select_managed_control_transport_returns_none_without_engine_channel():
    assert select_managed_control_transport(_session()) is None


def test_select_managed_control_transport_uses_engine_channel_when_supported():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["codex.send"])
            assert (
                select_managed_control_transport(
                    _session(),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                )
                == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_supports_claude_engine_channel():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["claude.send"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="claude",
                        managed_transport="claude_channel_bridge",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                )
                == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_requires_engine_channel_for_pause_answers():
    assert (
        select_managed_control_transport(
            _session(provider="claude", managed_transport="claude_channel_bridge"),
            owner_id=42,
            command_type=MANAGED_CONTROL_COMMAND_ANSWER_PAUSE,
        )
        is None
    )


def test_select_managed_control_transport_supports_claude_pause_answer_engine_channel():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["claude.answer_pause"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="claude",
                        managed_transport="claude_channel_bridge",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_ANSWER_PAUSE,
                )
                == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_supports_opencode_engine_channel():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["opencode.send"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="opencode",
                        managed_transport="opencode_server_bridge",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                )
                == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_supports_opencode_interrupt_engine_channel():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["opencode.interrupt"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="opencode",
                        managed_transport="opencode_server_bridge",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
                )
                == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_routes_antigravity_send_to_the_engine():
    """Antigravity send resolves to the engine channel.

    The hook-inbox path is routed and the Helm launcher seeds the control
    identity authorization binds against, so the capability resolves and the
    dispatcher hands the command to the engine like any other provider.
    """

    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["antigravity.send"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="antigravity",
                        managed_transport="antigravity_hook_inbox",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                )
                == "engine_channel"
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_select_managed_control_transport_rejects_antigravity_process_transport():
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(owner_id=42, supports=["antigravity.send"])
            assert (
                select_managed_control_transport(
                    _session(
                        provider="antigravity",
                        managed_transport="antigravity_process",
                    ),
                    owner_id=42,
                    command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                )
                is None
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


@pytest.mark.parametrize(
    "command_type",
    [MANAGED_CONTROL_COMMAND_INTERRUPT, MANAGED_CONTROL_COMMAND_STEER_TEXT],
)
def test_select_managed_control_transport_routes_antigravity_hook_inbox_control(command_type):
    # Helm interrupt and steer ride the hook inbox through the engine channel.
    async def _run():
        await _clear_machine_registry()
        try:
            await _connect_fake_engine(
                owner_id=42,
                supports=["antigravity.send", "antigravity.interrupt", "antigravity.steer"],
            )
            assert (
                select_managed_control_transport(
                    _session(
                        provider="antigravity",
                        managed_transport="antigravity_hook_inbox",
                    ),
                    owner_id=42,
                    command_type=command_type,
                )
                == "engine_channel"
            )
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_has_no_transport_without_engine_channel():
    result = asyncio.run(
        dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(),
            timeout_secs=9,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
        )
    )

    assert result.ok is False
    assert result.transport == MANAGED_CONTROL_TRANSPORT_NONE
    assert result.error == MANAGED_CONTROL_UNAVAILABLE_ERROR


def test_dispatch_managed_control_command_uses_engine_channel_when_connected(live_catalog):  # noqa: F811
    session_id, lease = _seed_lease_for_new_session()

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.send"])
            session = _session(id=session_id)
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {"exit_code": 0, "stdout": "accepted"},
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                payload={"text": "continue"},
                request_id="req-123",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert result.data == {"stdout": "accepted", "exit_code": 0, "stderr": ""}
            assert websocket.sent[0]["command_type"] == MANAGED_CONTROL_COMMAND_SEND_TEXT
            assert websocket.sent[0]["payload"] == {
                "provider": "codex",
                "text": "continue",
                "longhouse_control_grant": _expected_control_grant(lease),
            }
            assert websocket.sent[0]["command_id"] == f"managed-control:{session.id}:session.send_text:req-123"
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_records_the_operation_in_the_live_catalog(live_catalog):  # noqa: F811
    """An interrupt leaves one durable operation behind, written by catalogd.

    ``control.command.prepare.v2`` reserves it before the frame goes out and
    ``control.operation.finish.v2`` finishes it when the engine answers -- a
    write the API process never performs itself.
    """

    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    session_id = uuid4()
    lease = _seed_live_control_lease(database_path, session_id=session_id)
    session = _session(id=session_id)
    command_id = f"managed-control:{session_id}:session.interrupt:req-live-catalog"

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.interrupt"])
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {"exit_code": 0, "stdout": "interrupted", "stderr": ""},
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=15,
                command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
                payload={},
                request_id="req-live-catalog",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert websocket.sent[0]["command_id"] == command_id
            assert websocket.sent[0]["payload"]["longhouse_control_grant"] == _expected_control_grant(lease)
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())

    operation = _read_control_operation(database_path, command_id=command_id)
    assert operation["owner_id"] == 42
    assert operation["session_id"] == str(session_id)
    assert operation["device_id"] == "cinder"
    assert operation["provider"] == "codex"
    assert operation["command_type"] == MANAGED_CONTROL_COMMAND_INTERRUPT
    assert operation["status"] == "succeeded"
    assert operation["result"] == {"exit_code": 0, "stdout": "interrupted", "stderr": ""}
    assert operation["error"] is None
    assert operation["request"]["payload"] == {"provider": "codex"}


@pytest.mark.parametrize(
    ("command_type", "payload"),
    [
        (MANAGED_CONTROL_COMMAND_SEND_TEXT, {"text": "continue"}),
        (MANAGED_CONTROL_COMMAND_STEER_TEXT, {"text": "also check the tests", "intent": "steer"}),
    ],
)
def test_send_and_steer_carry_the_grant_and_write_no_operation(live_catalog, command_type, payload):  # noqa: F811
    """A send's one record is its input receipt; catalogd only checks the lease.

    On david010 (2026-12-03) a send's operation said timed_out while its
    receipt said failed and the engine had delivered it.
    """

    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    session_id = uuid4()
    lease = _seed_live_control_lease(database_path, session_id=session_id)

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.send", "codex.steer"])
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {"ok": True, "result": {"exit_code": 0, "stdout": "accepted", "stderr": ""}},
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=_session(id=session_id),
                timeout_secs=15,
                command_type=command_type,
                payload=payload,
                request_id="req-one-record",
            )
            await completer
            assert result.ok is True
            assert websocket.sent[0]["command_id"] == f"managed-control:{session_id}:{command_type}:req-one-record"
            # catalogd resolved this grant from the seeded lease; the test never
            # tells the dispatcher what identity to carry.
            assert websocket.sent[0]["payload"]["longhouse_control_grant"] == _expected_control_grant(lease)
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())

    assert _control_operation_count(database_path, session_id=session_id) == 0


@pytest.mark.parametrize(
    ("lease_device_id", "expected_reason"),
    [
        (None, "control_unavailable"),
        # The lease belongs to another machine than the one the send targets.
        ("another-machine", "identity_diverged"),
    ],
)
def test_send_without_a_matching_lease_is_refused_before_the_engine(live_catalog, lease_device_id, expected_reason):  # noqa: F811
    """The lease check survives without the operation row: no grant, no frame."""

    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    session_id = uuid4()
    if lease_device_id is not None:
        _seed_live_control_lease(database_path, session_id=session_id, device_id=lease_device_id)

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.send"])
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=_session(id=session_id),
                timeout_secs=15,
                command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                payload={"text": "continue"},
                request_id="req-no-lease",
            )
            assert websocket.sent == []
            return result
        finally:
            await _clear_machine_registry()

    result = asyncio.run(_run())

    assert result.ok is False
    assert result.transport == MANAGED_CONTROL_TRANSPORT_NONE
    assert result.failure_kind == dispatcher_module.DISPATCH_FAILURE_PRECONDITION
    assert result.failure_reason == expected_reason
    assert _control_operation_count(database_path, session_id=session_id) == 0


@pytest.mark.parametrize(
    ("command_type", "payload", "supports", "expected_methods"),
    [
        (MANAGED_CONTROL_COMMAND_SEND_TEXT, {"text": "continue"}, "codex.send", ["control.grant.read.v2"]),
        (MANAGED_CONTROL_COMMAND_STEER_TEXT, {"text": "continue", "intent": "steer"}, "codex.steer", ["control.grant.read.v2"]),
        (
            MANAGED_CONTROL_COMMAND_INTERRUPT,
            {},
            "codex.interrupt",
            ["control.command.prepare.v2", "control.operation.finish.v2"],
        ),
    ],
)
def test_catalog_managed_control_uses_catalogd_for_grant_and_operation(monkeypatch, command_type, payload, supports, expected_methods):
    calls = []
    grant = {
        "connection_id": "adapter-17",
        "catalog_connection_id": 17,
        "run_id": str(uuid4()),
        "lease_generation": "adapter-lease",
        "identity_source": "adapter_bound",
    }

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            calls.append((method, params))
            if method == "control.grant.read.v2":
                return {"allowed": True, "reason": None, "grant": grant}
            if method == "control.command.prepare.v2":
                return {"allowed": True, "operation_id": params["operation_id"], "grant": grant}
            if method == "control.operation.finish.v2":
                return {"found": True, "changed": True, "commit_seq": "2"}
            raise AssertionError(method)

    monkeypatch.setattr(dispatcher_module.database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr(
        "zerg.services.catalogd_supervisor.get_catalogd_client",
        lambda: _CatalogClient(),
    )

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=[supports])
            session = _session()
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {"exit_code": 0, "stdout": "accepted", "stderr": ""},
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=15,
                command_type=command_type,
                payload=payload,
                request_id="req-catalog",
            )
            await completer
            assert result.ok is True
            # Send and steer are recorded by their input receipt: one read of
            # the lease, no operation write. Interrupt reserves and finishes one.
            assert [method for method, _params in calls] == expected_methods
            sent_grant = websocket.sent[0]["payload"]["longhouse_control_grant"]
            assert sent_grant["connection_id"] == "adapter-17"
            assert sent_grant["catalog_connection_id"] == 17
            assert sent_grant["lease_generation"] == "adapter-lease"
            assert sent_grant["identity_source"] == "adapter_bound"
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_catalog_managed_control_normalizes_pre_identity_replay(monkeypatch):
    calls = []
    replay_run_id = str(uuid4())

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            calls.append((method, params))
            if method == "control.command.prepare.v2":
                return {
                    "allowed": True,
                    "operation_id": params["operation_id"],
                    "exact_replay": True,
                    "grant": {
                        "connection_id": 17,
                        "run_id": replay_run_id,
                        "lease_generation": "17:legacy-lease",
                    },
                }
            if method == "control.operation.finish.v2":
                return {"found": True, "changed": True, "commit_seq": "2"}
            raise AssertionError(method)

    monkeypatch.setattr(dispatcher_module.database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _CatalogClient())

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.interrupt"])
            session = _session()
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {"ok": True, "result": {"exit_code": 0, "stdout": "accepted", "stderr": ""}},
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=15,
                command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
                payload={},
                request_id="req-legacy-replay",
            )
            await completer
            assert result.ok is True
            assert websocket.sent[0]["payload"]["longhouse_control_grant"] == {
                "catalog_connection_id": 17,
                "connection_id": 17,
                "run_id": replay_run_id,
                "lease_generation": "17:legacy-lease",
                "identity_source": "legacy_synthetic",
            }
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_routes_opencode_send_over_engine_channel(live_catalog):  # noqa: F811
    session_id, lease = _seed_lease_for_new_session(provider="opencode")

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["opencode.send"])
            session = _session(
                id=session_id,
                provider="opencode",
                managed_transport="opencode_server_bridge",
            )
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {
                            "exit_code": 0,
                            "stdout": "",
                            "stderr": "",
                            "provider": "opencode",
                            "transport": "opencode_server_bridge",
                            "provider_session_id": "ses_test",
                        },
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                payload={"text": "hello from browser"},
                request_id="req-opencode-send",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert result.data == {
                "exit_code": 0,
                "stdout": "",
                "stderr": "",
                "provider": "opencode",
                "transport": "opencode_server_bridge",
                "provider_session_id": "ses_test",
            }
            assert websocket.sent[0]["command_type"] == MANAGED_CONTROL_COMMAND_SEND_TEXT
            assert websocket.sent[0]["payload"] == {
                "provider": "opencode",
                "text": "hello from browser",
                "longhouse_control_grant": _expected_control_grant(lease),
            }
            assert websocket.sent[0]["command_id"] == f"managed-control:{session.id}:session.send_text:req-opencode-send"
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_routes_opencode_interrupt_over_engine_channel(live_catalog):  # noqa: F811
    session_id, lease = _seed_lease_for_new_session(provider="opencode")

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["opencode.interrupt"])
            session = _session(
                id=session_id,
                provider="opencode",
                managed_transport="opencode_server_bridge",
            )
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {
                            "exit_code": 0,
                            "stdout": "",
                            "stderr": "",
                            "provider": "opencode",
                            "transport": "opencode_server_bridge",
                            "provider_session_id": "ses_test",
                        },
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
                request_id="req-opencode-interrupt",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert result.data == {
                "exit_code": 0,
                "stdout": "",
                "stderr": "",
                "provider": "opencode",
                "transport": "opencode_server_bridge",
                "provider_session_id": "ses_test",
            }
            assert websocket.sent[0]["command_type"] == MANAGED_CONTROL_COMMAND_INTERRUPT
            assert websocket.sent[0]["payload"] == {
                "provider": "opencode",
                "longhouse_control_grant": _expected_control_grant(lease),
            }
            assert websocket.sent[0]["command_id"] == (f"managed-control:{session.id}:session.interrupt:req-opencode-interrupt")
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_routes_opencode_terminate_over_engine_channel(live_catalog):  # noqa: F811
    session_id, lease = _seed_lease_for_new_session(provider="opencode")

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["opencode.terminate"])
            session = _session(
                id=session_id,
                provider="opencode",
                managed_transport="opencode_server_bridge",
            )
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {
                            "exit_code": 0,
                            "stdout": "",
                            "stderr": "",
                            "provider": "opencode",
                            "transport": "opencode_server_bridge",
                            "pid": 1234,
                            "stopped": True,
                        },
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_TERMINATE,
                request_id="req-opencode-terminate",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert result.data == {
                "exit_code": 0,
                "stdout": "",
                "stderr": "",
                "provider": "opencode",
                "transport": "opencode_server_bridge",
                "pid": 1234,
                "stopped": True,
            }
            assert websocket.sent[0]["command_type"] == MANAGED_CONTROL_COMMAND_TERMINATE
            assert websocket.sent[0]["payload"] == {
                "provider": "opencode",
                "longhouse_control_grant": _expected_control_grant(lease),
            }
            assert websocket.sent[0]["command_id"] == (f"managed-control:{session.id}:session.terminate:req-opencode-terminate")
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_dispatch_managed_control_command_sends_antigravity_to_the_engine(live_catalog):  # noqa: F811
    """The send must reach the engine as a real frame."""

    session_id, lease = _seed_lease_for_new_session(provider="antigravity")

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["antigravity.send"])
            session = _session(
                id=session_id,
                provider="antigravity",
                managed_transport="antigravity_hook_inbox",
            )
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {
                            "exit_code": 0,
                            "stdout": "",
                            "stderr": "",
                            "provider": "antigravity",
                            "transport": "antigravity_hook_inbox",
                        },
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=session,
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
                payload={"text": "continue"},
                request_id="req-agy",
            )
            await completer

            assert result.ok is True
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert websocket.sent, "the send must reach the engine as a real frame"
            assert websocket.sent[0]["payload"]["longhouse_control_grant"] == _expected_control_grant(lease)
            assert result.data["transport"] == "antigravity_hook_inbox"
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())


def test_engine_session_not_attached_is_retryable_control_unavailable(live_catalog):  # noqa: F811
    session_id, _lease = _seed_lease_for_new_session()

    async def _run():
        websocket = await _connect_fake_engine(owner_id=42, supports=["codex.send"])
        completer = asyncio.create_task(
            _complete_first_machine_command(
                websocket,
                {
                    "ok": False,
                    "error": {
                        "code": "session_not_attached",
                        "message": "OMP extension channel is disconnected",
                    },
                },
            )
        )
        result = await dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
            payload={"text": "continue"},
            request_id="req-omp-detached",
        )
        await completer

        assert result.ok is False
        assert result.failure_kind == dispatcher_module.DISPATCH_FAILURE_PRECONDITION
        assert result.failure_reason == "control_unavailable"

    asyncio.run(_run())


def test_adapter_busy_send_refusal_is_a_requeueable_precondition(live_catalog):  # noqa: F811
    """An OMP/Pi adapter whose turn started after the boundary was observed
    refuses the SEND with turn_active; nothing reached the model, so the
    durable receipt must go back to the queue, not fail."""

    session_id, _lease = _seed_lease_for_new_session()

    async def _run():
        websocket = await _connect_fake_engine(owner_id=42, supports=["codex.send"])
        completer = asyncio.create_task(
            _complete_first_machine_command(
                websocket,
                {
                    "ok": False,
                    "error": {
                        "code": "turn_active",
                        "message": "OMP provider is mid-turn; send waits for the turn boundary",
                    },
                },
            )
        )
        result = await dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
            payload={"text": "continue"},
            request_id="req-omp-busy",
        )
        await completer

        assert result.ok is False
        assert result.failure_kind == dispatcher_module.DISPATCH_FAILURE_PRECONDITION
        assert result.failure_reason == "turn_active"

    asyncio.run(_run())


def test_dispatch_managed_control_command_rejects_malformed_engine_success(live_catalog):  # noqa: F811
    session_id, _lease = _seed_lease_for_new_session()
    database_path, _socket_path = catalogd_supervisor.catalogd_paths()

    async def _run():
        await _clear_machine_registry()
        try:
            websocket = await _connect_fake_engine(owner_id=42, supports=["codex.interrupt"])
            completer = asyncio.create_task(
                _complete_first_machine_command(
                    websocket,
                    {
                        "ok": True,
                        "result": {"stdout": "accepted"},
                    },
                )
            )
            result = await dispatch_managed_control_command(
                db=object(),
                owner_id=42,
                session=_session(id=session_id),
                timeout_secs=1,
                command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
                payload={},
                request_id="req-malformed",
            )
            await completer

            assert result.ok is False
            assert result.transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
            assert result.failure_kind == dispatcher_module.DISPATCH_FAILURE_TRANSPORT
            assert result.failure_reason == "indeterminate"
            assert "outcome is indeterminate" in (result.error or "")
        finally:
            await _clear_machine_registry()

    asyncio.run(_run())

    operation = _read_control_operation(
        database_path,
        command_id=f"managed-control:{session_id}:session.interrupt:req-malformed",
    )
    assert operation["status"] == "running"


def test_engine_result_stands_when_the_catalog_finish_is_late(live_catalog, monkeypatch):  # noqa: F811
    """The engine's ok is the outcome; a missed finish write lands later.

    On david010 (2026-12-03) a post-deploy ANALYZE made this write miss its
    1 s deadline and a delivered send was reported as unknown.
    """
    from zerg.services import catalog_write_retry

    session_id, _lease = _seed_lease_for_new_session()
    calls = []
    finishes = []

    class _SuccessfulRegistry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            calls.append(kwargs)
            return MachineControlCommandResponse(
                transport_ok=True,
                message={
                    "type": "command_result",
                    "command_id": kwargs["command_id"],
                    "ok": True,
                    "result": {"exit_code": 0, "stdout": "accepted", "stderr": ""},
                },
            )

    async def _finish_late(**kwargs):
        finishes.append(kwargs["status"])
        return dispatcher_module.ManagedControlFinishResult(durable=len(finishes) > 1)

    monkeypatch.setattr(dispatcher_module, "get_machine_control_channel_registry", lambda: _SuccessfulRegistry())
    monkeypatch.setattr(dispatcher_module, "_finish_live_managed_control_operation", _finish_late)
    monkeypatch.setattr(catalog_write_retry, "RETRY_DELAYS_SECS", (0.0,))

    async def _run():
        result = await dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
            payload={},
            request_id="req-finish-late",
        )
        await asyncio.gather(*catalog_write_retry._pending)
        return result

    result = asyncio.run(_run())

    command_id = f"managed-control:{session_id}:session.interrupt:req-finish-late"
    assert result.ok is True
    assert [call["command_id"] for call in calls] == [command_id]
    assert finishes == ["succeeded", "succeeded"]


@pytest.mark.parametrize(
    ("command_type", "payload"),
    [
        (MANAGED_CONTROL_COMMAND_INTERRUPT, {}),
        (MANAGED_CONTROL_COMMAND_SEND_TEXT, {"text": "continue"}),
    ],
)
def test_command_indeterminate_retries_with_the_same_open_operation(live_catalog, monkeypatch, command_type, payload):  # noqa: F811
    """A same-id replay reaches the engine's durable fence, which never re-runs it.

    An interrupt keeps its operation running; a send has no operation and its
    receipt stays the record.
    """

    session_id, _lease = _seed_lease_for_new_session()
    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    calls = []

    class _DurableFenceRegistry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            calls.append(kwargs)
            return MachineControlCommandResponse(
                transport_ok=True,
                message={
                    "type": "command_result",
                    "command_id": kwargs["command_id"],
                    "ok": False,
                    "error": {
                        "code": "command_indeterminate",
                        "message": "accepted before the outcome was recorded",
                    },
                },
            )

    monkeypatch.setattr(dispatcher_module, "get_machine_control_channel_registry", lambda: _DurableFenceRegistry())

    async def _dispatch():
        kwargs = {
            "db": object(),
            "owner_id": 42,
            "session": _session(id=session_id),
            "timeout_secs": 1,
            "command_type": command_type,
            "payload": payload,
            "request_id": "req-accepted-unknown",
        }
        first = await dispatch_managed_control_command(**kwargs)
        second = await dispatch_managed_control_command(**kwargs)
        return first, second

    first, second = asyncio.run(_dispatch())

    command_id = f"managed-control:{session_id}:{command_type}:req-accepted-unknown"
    assert [call["command_id"] for call in calls] == [command_id, command_id]
    assert first.ok is False
    assert first.failure_reason == "indeterminate"
    assert second.ok is False
    assert second.failure_reason == "indeterminate"
    if command_type == MANAGED_CONTROL_COMMAND_SEND_TEXT:
        assert _control_operation_count(database_path, session_id=session_id) == 0
    else:
        operation = _read_control_operation(database_path, command_id=command_id)
        assert operation["status"] == "running"
        assert operation["error"] is None


def test_definitive_engine_failure_still_finishes_the_operation(live_catalog, monkeypatch):  # noqa: F811
    session_id, _lease = _seed_lease_for_new_session()
    database_path, _socket_path = catalogd_supervisor.catalogd_paths()

    class _RejectingRegistry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return MachineControlCommandResponse(
                transport_ok=True,
                message={
                    "type": "command_result",
                    "ok": False,
                    "error": {"code": "provider_rejected", "message": "provider refused input"},
                },
            )

    monkeypatch.setattr(dispatcher_module, "get_machine_control_channel_registry", lambda: _RejectingRegistry())
    result = asyncio.run(
        dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
            payload={},
            request_id="req-provider-rejected",
        )
    )

    operation = _read_control_operation(
        database_path,
        command_id=f"managed-control:{session_id}:session.interrupt:req-provider-rejected",
    )
    assert result.ok is True
    assert result.data == {"exit_code": 1, "stdout": "", "stderr": "provider refused input"}
    assert operation["status"] == "failed"


def test_ambiguous_engine_transport_keeps_durable_operation_open_for_reconciliation(monkeypatch, live_catalog):  # noqa: F811
    session_id, _lease = _seed_lease_for_new_session()
    database_path, _socket_path = catalogd_supervisor.catalogd_paths()

    class _AmbiguousRegistry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return MachineControlCommandResponse(
                transport_ok=False,
                error="control response was lost",
                delivery_certainty="ambiguous",
            )

    monkeypatch.setattr(dispatcher_module, "get_machine_control_channel_registry", lambda: _AmbiguousRegistry())

    result = asyncio.run(
        dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
            payload={},
            request_id="req-ambiguous-restart",
        )
    )

    command_id = f"managed-control:{session_id}:session.interrupt:req-ambiguous-restart"
    operation = _read_control_operation(database_path, command_id=command_id)
    assert result.ok is False
    assert result.failure_kind == dispatcher_module.DISPATCH_FAILURE_TRANSPORT
    assert result.failure_reason == "indeterminate"
    assert operation["status"] == "running"


def test_not_sent_engine_transport_retries_same_command_identity(monkeypatch, live_catalog):  # noqa: F811
    session_id, _lease = _seed_lease_for_new_session()
    database_path, _socket_path = catalogd_supervisor.catalogd_paths()
    calls = []

    class _RetryRegistry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            calls.append(kwargs)
            if len(calls) == 1:
                return MachineControlCommandResponse(
                    transport_ok=False,
                    error="channel closed before send",
                    delivery_certainty="not_sent",
                )
            return MachineControlCommandResponse(
                transport_ok=True,
                message={
                    "ok": True,
                    "result": {"exit_code": 0, "stdout": "accepted", "stderr": ""},
                },
            )

    monkeypatch.setattr(dispatcher_module, "get_machine_control_channel_registry", lambda: _RetryRegistry())

    result = asyncio.run(
        dispatch_managed_control_command(
            db=object(),
            owner_id=42,
            session=_session(id=session_id),
            timeout_secs=1,
            command_type=MANAGED_CONTROL_COMMAND_INTERRUPT,
            payload={},
            request_id="req-not-sent-retry",
        )
    )

    command_id = f"managed-control:{session_id}:session.interrupt:req-not-sent-retry"
    operation = _read_control_operation(database_path, command_id=command_id)
    assert result.ok is True
    assert result.data == {"exit_code": 0, "stdout": "accepted", "stderr": ""}
    assert len(calls) == 2
    assert calls[0]["command_id"] == command_id
    assert calls[1]["command_id"] == command_id
    assert operation["status"] == "succeeded"
