from __future__ import annotations

import asyncio
import hashlib
import json
import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from unittest.mock import patch
from uuid import uuid4

from cryptography.fernet import Fernet
from fastapi.testclient import TestClient

os.environ.setdefault("DATABASE_URL", "sqlite://")

os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())
os.environ.setdefault("JWT_SECRET", "test-jwt-secret-1234")
os.environ.setdefault("INTERNAL_API_SECRET", "test-internal-secret-1234")
os.environ.setdefault("GOOGLE_CLIENT_ID", "test-google-client-id")
os.environ.setdefault("GOOGLE_CLIENT_SECRET", "test-google-client-secret")

import pytest

from tests_lite._kernel_test_helpers import seed_managed_kernel_rows
from tests_lite.agents_fixture import SessionFixtureStore
from tests_lite.live_catalog_harness import LiveCatalog
from tests_lite.live_catalog_harness import live_catalog as live_catalog
from tests_lite.live_catalog_harness import live_catalog_client as live_catalog_client
from zerg.database import get_db
from zerg.database import initialize_database
from zerg.database import initialize_live_database
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.dependencies.browser_route_auth import get_current_browser_route_user
from zerg.models.agents import AgentSession
from zerg.models.agents import SessionInput
from zerg.models.agents import SessionInputAttachment
from zerg.models.agents import SessionInputDeliveryAttempt
from zerg.models.agents import SessionTurn
from zerg.models.enums import UserRole
from zerg.models.user import User
from zerg.routers.session_chat import _live_queued_summary
from zerg.routers.session_chat import _live_receipt_outcome
from zerg.routers.session_chat import _project_live_input_to_archive
from zerg.services.agents import EventIngest
from zerg.services.agents import SessionIngest
from zerg.services.live_session_inputs import LiveInputReceiptSnapshot
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.session_inputs import INPUT_STATUS_CANCELLED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERING
from zerg.services.session_inputs import INPUT_STATUS_FAILED
from zerg.services.session_inputs import INPUT_STATUS_QUEUED
from zerg.services.session_inputs import create_session_input
from zerg.services.session_locks import session_lock_manager
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_runtime import ingest_runtime_events
from zerg.services.session_runtime import phase_freshness_ms
from zerg.services.session_runtime import runtime_key_for_session


@pytest.fixture(autouse=True)
def _restore_api_app_dependency_overrides():
    """An override installed here must not outlive this test.

    ``api_app`` is a process-global, so an override left behind keeps
    answering for every later test in the run. This file used to leave
    ``verify_agents_token`` returning device ``usage-stats``, and an unrelated
    storage-v2 test several hundred tests later failed with
    ``identity_mismatch``. Nothing catches that until an edit elsewhere
    reorders the suite, so each test puts back what it found.
    """

    from zerg.main import api_app

    saved = dict(api_app.dependency_overrides)
    try:
        yield
    finally:
        api_app.dependency_overrides.clear()
        api_app.dependency_overrides.update(saved)


def _make_db(tmp_path):
    db_path = tmp_path / "test_session_inputs.db"
    engine = make_engine(f"sqlite:///{db_path}")
    initialize_database(engine)
    initialize_live_database(engine)
    return make_sessionmaker(engine)


# ---------------------------------------------------------------------------
# The live catalog: the input path a Runtime Host actually takes
# ---------------------------------------------------------------------------
#
# ``/sessions/{id}/input`` has one implementation. A Runtime Host resolves the
# session, the control grant and every input receipt through catalogd, and the
# archive ``session_inputs`` table is a projection of what the catalog already
# decided -- never the thing a route reads to answer. Tests that reach the
# route therefore declare the ``live_catalog`` fixtures and run against real
# catalogd and searchd daemons. Tests that reach a service directly, like the
# archive queue drainer below, still build their own SQLite database.

LIVE_CATALOG_DEVICE_ID = "cinder"
LIVE_CATALOG_PROVIDER = "claude"


def _machine_heartbeat(*, device_id: str, now: datetime, raw_json: str | None = None) -> dict:
    """The heartbeat stamp the Machine Agent ships on every tick."""

    return {
        "device_id": device_id,
        "received_at": now.isoformat(),
        "version": "test-engine",
        "last_ship_at": now.isoformat(),
        "last_ship_attempt_at": now.isoformat(),
        "last_ship_result": "ok",
        "last_ship_latency_ms": 5,
        "last_ship_http_status": 200,
        "spool_pending": 0,
        "spool_dead": 0,
        "parse_errors_1h": 0,
        "ship_attempts_1h": 1,
        "ship_successes_1h": 1,
        "ship_rate_limited_1h": 0,
        "ship_server_errors_1h": 0,
        "ship_payload_rejections_1h": 0,
        "ship_payload_too_large_1h": 0,
        "ship_retryable_client_errors_1h": 0,
        "ship_connect_errors_1h": 0,
        "ship_latency_p50_ms_1h": 5,
        "ship_latency_p95_ms_1h": 5,
        "disk_free_bytes": 1_000_000,
        "is_offline": 0,
        "raw_json": raw_json,
        "sessions_digest": None,
        "sessions_sequence": None,
    }


def _machine_evidence(
    *,
    provider: str,
    session_id: str,
    run_id: str,
    now: datetime,
    activity_kind: str = "idle",
    activity_seq: int = 1,
    activity_age: timedelta = timedelta(0),
) -> dict:
    """The typed facts the provider adapter reports through the heartbeat.

    The control fact binds an adapter connection identity to the catalog
    connection; without it catalogd's grant check refuses every command
    with ``identity_unbound``, so a session can be attached and still
    uncontrollable. The activity fact is what makes the session quiescent, and
    a queue drain will not claim a receipt for a session that is mid-turn; pass
    ``activity_kind="running"`` to seed a session that is mid-turn, which is the
    only state STEER accepts. ``activity_age`` backdates that observation: a hook
    provider says nothing between transitions, so a session that finished a turn
    some time ago holds an old observation next to a fresh control lease.
    """

    from zerg.machine_evidence import canonical_evidence_hash

    connection_id = str(uuid4())
    lease_generation = str(uuid4())
    activity = {
        "authority_class": "provider_runtime",
        "provider": provider,
        "session_id": session_id,
        "run_id": run_id,
        "kind": activity_kind,
        "raw_kind": activity_kind,
        "tool_name": "Bash" if activity_kind == "running" else None,
        "source": "provider_runtime",
        "observed_at": (now - activity_age).isoformat(),
        "valid_until": (now - activity_age + timedelta(minutes=5)).isoformat(),
    }
    control = {
        "authority_class": "provider_control",
        "provider": provider,
        "session_id": session_id,
        "run_id": run_id,
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "granted_operations": ["interrupt", "send_input"],
        "ownership": "managed",
        "state": "attached",
        "lease_ttl_ms": 300_000,
        "source": "provider_control",
        "observed_at": now.isoformat(),
    }
    return {
        "schema_version": 3,
        "activity": [activity],
        "control": [control],
        "identities": [
            {
                "fact_family": "activity",
                "fact_index": 0,
                "subject_key": f"run:{run_id}",
                "source": "provider_runtime",
                "source_epoch": run_id,
                "source_seq": activity_seq,
                "sequenced": True,
                "dedupe_key": hashlib.sha256(f"{run_id}:activity:{activity_seq}".encode()).hexdigest(),
                "evidence_hash": canonical_evidence_hash(activity),
            },
            {
                "fact_family": "control",
                "fact_index": 0,
                "subject_key": f"connection:{connection_id}:{lease_generation}",
                "source": "provider_control",
                "source_epoch": lease_generation,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": hashlib.sha256(f"{connection_id}:{lease_generation}".encode()).hexdigest(),
                "evidence_hash": canonical_evidence_hash(control),
            },
        ],
    }


def _seed_live_catalog_session(
    live: LiveCatalog,
    *,
    owner_id: int,
    provider: str = LIVE_CATALOG_PROVIDER,
    device_id: str = LIVE_CATALOG_DEVICE_ID,
    launch_surface: str = "cli",
    activity_kind: str = "idle",
    activity_age: timedelta = timedelta(0),
) -> str:
    """Launch one Helm session in the live catalog and bring its control online.

    The production sequence, unabridged: the launch RPC creates the session,
    thread, run and control connection; the launch outcome adopts it; and one
    Machine Agent heartbeat carries the control lease that attaches the
    connection plus the typed facts that bind its adapter identity and report
    the session idle. Every capability the input routes check is derived from
    those rows, not seeded directly.
    """

    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    contract = contract_for_provider(provider)
    assert contract is not None
    session_id = str(uuid4())
    now = datetime.now(timezone.utc).replace(microsecond=0)
    created = live.rpc(
        "session.launch.local.create.v2",
        {
            "launch": {
                "owner_id": owner_id,
                "git_repo": "cipher982/longhouse",
                "git_branch": "main",
                "started_at": now.isoformat(),
                "expires_at": (now + timedelta(minutes=5)).isoformat(),
                "plan": {
                    "session_id": session_id,
                    "provider": provider,
                    "provider_session_id": str(uuid4()),
                    "device_id": device_id,
                    "cwd": "/workspace/longhouse",
                    "project": "session-input-api",
                    "display_name": "Session input api",
                    "managed_session_name": f"{provider}-session-input-api",
                    "permission_mode": "bypass",
                    "launch_actor": "user",
                    "launch_surface": launch_surface,
                    "origin_kind": None,
                    "hidden_from_default_timeline": 0,
                    "managed_transport": contract.managed_transport.value,
                    "attach_command": "",
                    "provider_config": {},
                },
            }
        },
    )
    run_id = str(created["run_id"])
    live.rpc(
        "session.launch.local.finish.v2",
        {
            "outcome": {
                "session_id": session_id,
                "run_id": run_id,
                "owner_id": owner_id,
                "device_id": device_id,
                "state": "adopted",
                "error_code": None,
                "error_message": None,
                "observed_at": now.isoformat(),
            }
        },
    )
    live.rpc(
        "machine.heartbeat.apply.v2",
        {
            "heartbeat": _machine_heartbeat(device_id=device_id, now=now, raw_json=None),
            "machine_evidence": _machine_evidence(
                provider=provider,
                session_id=session_id,
                run_id=run_id,
                now=now,
                activity_kind=activity_kind,
                activity_age=activity_age,
            ),
            "managed_leases": [
                {
                    "session_id": session_id,
                    "provider": provider,
                    "machine_id": device_id,
                    "sequence": 1,
                    "state": "attached",
                    "bridge_status": "ready",
                    "thread_subscription_status": "subscribed",
                    "observed_at": now.isoformat(),
                    "lease_ttl_ms": 300_000,
                }
            ],
            "managed_leases_present": True,
            "owner_id": owner_id,
        },
    )
    return session_id


def _live_catalog_receipt(live: LiveCatalog, *, owner_id: int, session_id: str, client_request_id: str) -> dict:
    """Read one input receipt back through catalogd, the way production reads it."""

    result = live.rpc(
        "session.input.receipt.read.v2",
        {"owner_id": owner_id, "session_id": session_id, "client_request_id": client_request_id},
    )
    assert result["found"] is True, result
    return result["receipt"]


def _make_client(session_local, current_user):
    from zerg.main import api_app
    from zerg.main import app

    def override_get_db():
        db = session_local()
        try:
            yield db
        finally:
            db.close()

    def override_current_user():
        return current_user

    api_app.dependency_overrides[get_db] = override_get_db
    api_app.dependency_overrides[get_current_browser_route_user] = override_current_user
    return TestClient(app, backend="asyncio"), api_app


def test_live_failed_input_summary_preserves_typed_error():
    summary = _live_queued_summary(
        LiveInputReceiptSnapshot(
            id="live-failed-1",
            owner_id=1,
            session_id=str(uuid4()),
            provider="claude",
            text="start work",
            intent="auto",
            status=INPUT_STATUS_FAILED,
            client_request_id="request-failed-1",
            archive_session_input_id=None,
            error_json=('{"code":"claude_lifecycle_hook_missing","message":"run `longhouse claude configure`"}'),
        )
    )
    assert summary.last_error == ("claude_lifecycle_hook_missing: run `longhouse claude configure`")


def test_console_failure_summary_exposes_provider_reason_without_error_code():
    summary = _live_queued_summary(
        LiveInputReceiptSnapshot(
            id="live-codex-failed-1",
            owner_id=1,
            session_id=str(uuid4()),
            provider="codex",
            text="start work",
            intent="auto",
            status=INPUT_STATUS_FAILED,
            client_request_id="request-codex-failed-1",
            archive_session_input_id=None,
            error_json='{"code":null,"message":"run_failed: Codex turn ended with status failed: 401 Unauthorized"}',
        )
    )
    assert summary.last_error == "run_failed: Codex turn ended with status failed: 401 Unauthorized"
    # The turn had started, so it may already have taken the prompt.
    assert summary.last_error_retryable is False


def test_console_auth_failure_summary_exposes_typed_reason_and_action():
    message = "OMP has no OpenAI credential; run `omp /login` on the selected machine."
    summary = _live_queued_summary(
        LiveInputReceiptSnapshot(
            id="live-omp-auth-failed",
            owner_id=1,
            session_id=str(uuid4()),
            provider="omp",
            text="start work",
            intent="auto",
            status=INPUT_STATUS_FAILED,
            client_request_id="request-omp-auth-failed",
            archive_session_input_id=None,
            error_json=json.dumps({"code": "provider_auth_missing", "message": message}),
        )
    )

    assert summary.last_error == f"provider_auth_missing: {message}"
    # The server decides Retry: a signed-out provider never read the message.
    assert summary.last_error_retryable is True


@pytest.mark.parametrize("confirmed", [False, True])
def test_linked_message_never_offers_resend_and_only_ingested_rows_confirm_delivery(confirmed):
    receipt = LiveInputReceiptSnapshot(
        id="linked",
        owner_id=1,
        session_id=str(uuid4()),
        provider="codex",
        text="start work",
        intent="auto",
        status=INPUT_STATUS_FAILED,
        client_request_id="linked-request",
        durable_event_id="line-42",
        durable_event_at=datetime.now(timezone.utc) if confirmed else None,
        error_json=json.dumps({"code": "provider_auth_missing", "message": "signed out"}),
    )
    summary = _live_queued_summary(receipt)
    assert summary.status == INPUT_STATUS_FAILED
    assert summary.last_error_code == "provider_auth_required"
    assert summary.last_error_retryable is False
    assert summary.delivery_status == (INPUT_STATUS_DELIVERED if confirmed else INPUT_STATUS_FAILED)


@pytest.mark.parametrize("known_at_terminal", [False, True])
def test_console_failure_survives_confirmed_delivery_in_either_order(live_catalog, known_at_terminal):
    owner = live_catalog.create_user("terminal-identity@test.local")
    sid, thread = str(uuid4()), str(uuid4())
    now = datetime.now(timezone.utc)
    live_catalog.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": sid,
                "thread_id": thread,
                "owner_id": owner,
                "provider": "codex",
                "device_id": "test-machine",
                "cwd": "/workspace/test",
                "started_at": now.isoformat(),
            }
        },
    )
    turn = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {
            "turn": {
                "session_id": sid,
                "owner_id": owner,
                "message": "same words",
                "client_request_id": "my-request",
                "report_id": None,
                "attachments": [],
                "attachments_digest": None,
                "created_at": now.isoformat(),
            }
        },
    )["turn"]
    payload = {"terminal_state": "run_failed", "terminal_reason": "run_failed", "stderr_tail": "provider stopped"}
    if known_at_terminal:
        payload["transcript_event_id"] = "line-42"
    live_catalog.rpc(
        "session.runtime.apply.v2",
        {
            "events": [
                {
                    "runtime_key": f"codex:{sid}",
                    "session_id": sid,
                    "thread_id": thread,
                    "run_id": turn["run_id"],
                    "provider": "codex",
                    "device_id": "test-machine",
                    "source": "codex_exec",
                    "kind": "terminal_signal",
                    "phase": "finished",
                    "tool_name": None,
                    "occurred_at": now.isoformat(),
                    "freshness_ms": None,
                    "dedupe_key": f"terminal:{sid}",
                    "payload": payload,
                }
            ]
        },
    )

    def read():
        return _live_catalog_receipt(live_catalog, owner_id=owner, session_id=sid, client_request_id="my-request")

    failed = read()
    assert failed["status"] == "failed" and failed["error_json"]
    assert failed["durable_event_id"] == ("line-42" if known_at_terminal else None)
    live_catalog.rpc(
        "session.input.link_events.v2",
        {
            "session_id": sid,
            "observed_at": (now + timedelta(seconds=5)).isoformat(),
            "candidates": [{"input_id": "my-request", "event_id": "line-42", "text": "same words", "timestamp": now.isoformat()}],
        },
    )
    linked = read()
    assert linked["durable_event_id"] == "line-42" and linked["durable_event_at"]
    for field in ("status", "error_json", "updated_at"):
        assert linked[field] == failed[field]


def test_delivered_input_summary_exposes_exact_transcript_echo():
    summary = _live_queued_summary(
        LiveInputReceiptSnapshot(
            id="live-delivered-1",
            owner_id=7,
            session_id="session-1",
            provider="codex",
            text="finished input",
            intent="auto",
            status="delivered",
            client_request_id="request-delivered-1",
            durable_event_id="event-44",
        )
    )

    assert summary.durable_event_id == "event-44"


def _seed_live_runtime_state(db, session, *, phase: str = "idle") -> None:
    now = datetime.now(timezone.utc)
    freshness_ms = phase_freshness_ms(phase) or int(timedelta(minutes=5).total_seconds() * 1000)
    key = runtime_key_for_session(str(session.provider or "claude"), str(session.id))
    ingest_runtime_events(
        db,
        [
            RuntimeEventIngest(
                runtime_key=key,
                session_id=session.id,
                provider=str(session.provider or "claude"),
                device_id=session.device_id,
                source="test_runtime",
                kind="phase_signal",
                phase=phase,
                occurred_at=now,
                freshness_ms=freshness_ms,
                dedupe_key=f"queue-test:{session.id}:{phase}:{now.isoformat()}",
            )
        ],
    )
    db.commit()


def _seed_live_session(session_local, *, owner_id: int | None = None):
    """Seed one live session. Pass ``owner_id`` to put it under an existing user.

    Session control is owner-scoped, so a second session seeded under a fresh
    user is not reachable by the first user's client. Tests about a *different
    session* (not a different owner) must share the owner.
    """
    session_id = uuid4()
    provider_session_id = f"session-input-{uuid4().hex[:8]}"
    with session_local() as db:
        if owner_id is None:
            user = User(email=f"input-{uuid4().hex[:6]}@test.local", role=UserRole.USER.value)
            db.add(user)
            db.commit()
            db.refresh(user)
        else:
            user = db.query(User).filter(User.id == int(owner_id)).one()

        store = SessionFixtureStore(db)
        started_at = datetime.now(timezone.utc)
        store.ingest_session(
            SessionIngest(
                id=session_id,
                provider="claude",
                environment="Cinder",
                project="session-input-api",
                device_id="cinder",
                cwd="/tmp",
                git_repo=None,
                git_branch=None,
                provider_session_id=provider_session_id,
                started_at=started_at,
                ended_at=started_at,
                events=[
                    EventIngest(
                        role="user",
                        content_text="seed",
                        timestamp=started_at,
                        source_path="/tmp/session.jsonl",
                        source_offset=0,
                    )
                ],
            )
        )
        session = store.get_session(session_id)
        assert session is not None
        seed_managed_kernel_rows(db, session, control_plane="claude_channel_bridge")
        db.commit()
        _seed_live_runtime_state(db, session)
        user_id = user.id

    return session_id, user_id


def _stub_dispatch(monkeypatch):
    """Accept every managed-control dispatch, recording what was sent.

    ``_dispatch_managed_local_text`` is the one seam every input lane leaves
    the process through, and behind it a send is a Machine Agent control
    command against a live control grant. The queue tests below are about the
    drain state machine -- claim, lease, deliver, retry -- so they fake the
    seam instead of standing up a machine, exactly the way the retry and
    failure tests in this file already do.
    """
    from fastapi.responses import JSONResponse

    calls: list[dict] = []

    async def fake_dispatch(
        *,
        source_session,
        owner_id,
        message,
        request_id,
        lock_scope_id,
        db,
        session_input_id=None,
        attachments=None,
    ):
        calls.append({"session_id": str(source_session.id), "text": message, "request_id": request_id})
        return JSONResponse(
            content={
                "accepted": True,
                "session_id": str(source_session.id),
                "request_id": request_id,
            }
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_dispatch)
    return calls


class _AutoCompletingMachineWebSocket:
    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        await get_machine_control_channel_registry().complete_command(
            {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": True,
                "result": {
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "",
                    "turn_id": "machine-control-turn-1",
                },
            }
        )


class _TurnEndedMachineWebSocket:
    """Fake Machine Agent whose adapter reports the turn already ended.

    This is the shape the engine returns when a steer lands after the provider
    finished its turn: the command completes, but with the adapter's typed
    turn-ended exit rather than success.
    """

    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        await get_machine_control_channel_registry().complete_command(
            {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": True,
                "result": {
                    "exit_code": 2,
                    "stdout": "",
                    "stderr": "error_code: turn_ended",
                },
            }
        )


class _TurnActiveMachineWebSocket:
    """Fake Machine Agent whose OMP/Pi adapter refuses a SEND as mid-turn.

    The turn started after the Runtime Host observed the boundary, so the
    adapter answers turn_active instead of parking the text in its volatile
    follow-up queue.
    """

    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        await get_machine_control_channel_registry().complete_command(
            {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": False,
                "error": {
                    "code": "turn_active",
                    "message": "OMP provider is mid-turn; send waits for the turn boundary",
                },
            }
        )


class _TypingInTerminalMachineWebSocket:
    """Fake Machine Agent whose Cursor launcher holds off a steer: someone is
    typing in the terminal, so nothing was written."""

    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        await get_machine_control_channel_registry().complete_command(
            {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": False,
                "error": {"code": "input_not_claimed", "message": "Someone is typing in Cursor's terminal"},
            }
        )


async def _clear_machine_control_registry() -> None:
    await get_machine_control_channel_registry().clear_for_tests()


async def _register_fake_machine_control(
    *,
    owner_id: int,
    supports: list[str],
    device_id: str = "cinder",
) -> _AutoCompletingMachineWebSocket:
    websocket = _AutoCompletingMachineWebSocket()
    await get_machine_control_channel_registry().register(
        owner_id=owner_id,
        device_id=device_id,
        machine_name=device_id,
        engine_build="test-engine",
        supports=supports,
        websocket=websocket,
    )
    return websocket


def test_session_input_api_schema_exposes_typed_lifecycle_contract():
    from zerg.routers.session_chat import QueuedInputSummary
    from zerg.routers.session_chat import SessionInputResponse

    response_schema = SessionInputResponse.model_json_schema()
    queued_schema = QueuedInputSummary.model_json_schema()

    assert response_schema["properties"]["outcome"]["enum"] == ["sent", "queued", "unknown"]
    assert response_schema["properties"]["disposition"]["enum"] == ["accepted", "rejected", "unknown"]
    assert response_schema["properties"]["intent"]["enum"] == ["auto", "follow_up", "steer"]
    turn_schema = response_schema["properties"]["turn"]
    assert "ConsoleTurnReceiptResponse" in str(turn_schema)
    assert queued_schema["properties"]["disposition"]["enum"] == ["accepted", "rejected", "unknown"]
    assert queued_schema["properties"]["attachments"]["type"] == "array"
    attachment_schema = queued_schema["$defs"]["SessionInputAttachmentSummary"]
    assert set(attachment_schema["properties"]) == {"filename", "mime_type", "byte_size", "url"}
    assert "cancelled" in str(queued_schema["properties"]["delivery_status"])
    assert "failed" in str(queued_schema["properties"]["delivery_status"])
    assert queued_schema["properties"]["intent"]["enum"] == ["auto", "follow_up", "steer"]
    assert queued_schema["properties"]["status"]["enum"] == [
        "queued",
        "delivering",
        "delivered",
        "cancelled",
        "failed",
    ]


def test_live_receipt_replay_exposes_provider_handoff_ambiguity():
    def receipt(status: str, error_json: str | None = None):
        return SimpleNamespace(status=status, error_json=error_json, durable_event_id=None, durable_event_at=None)

    assert _live_receipt_outcome(receipt("delivered")) == "sent"
    assert _live_receipt_outcome(receipt("queued")) == "queued"
    assert _live_receipt_outcome(receipt("delivering")) == "unknown"
    assert _live_receipt_outcome(receipt("failed", '{"code":"delivery_unknown","message":"handoff was ambiguous"}')) == "unknown"
    assert _live_receipt_outcome(receipt("failed", '{"code":"provider_rejected"}')) == "queued"


def test_targeted_live_receipt_summary_marks_terminal_row_owned():
    receipt = LiveInputReceiptSnapshot(
        id="receipt-cancelled",
        owner_id=7,
        session_id="session-1",
        provider="codex",
        text="cancelled Console input",
        intent="auto",
        status=INPUT_STATUS_CANCELLED,
        client_request_id="console-cancelled-1",
        turn={"turn_id": "turn-1", "run_id": None, "state": "cancelled"},
    )

    summary = _live_queued_summary(receipt)

    assert summary.disposition == "accepted"
    assert summary.delivery_status == INPUT_STATUS_CANCELLED
    assert summary.turn.turn_id == "turn-1"
    assert summary.turn.state == "cancelled"


def test_live_receipt_rpc_snapshot_preserves_client_request_id():
    from zerg.services.live_session_inputs import _snapshot_from_rpc

    snapshot = _snapshot_from_rpc(
        {
            "id": "receipt-1",
            "owner_id": 7,
            "session_id": "session-1",
            "provider": "codex",
            "text": "hello",
            "intent": "auto",
            "status": "delivered",
            "client_request_id": "request-1",
            "durable_event_id": "event-44",
        }
    )

    assert snapshot.client_request_id == "request-1"
    assert snapshot.durable_event_id == "event-44"


@pytest.mark.parametrize(
    ("status_value", "last_error", "error_code"),
    [
        (INPUT_STATUS_FAILED, "turn_ended", "turn_ended"),
        (INPUT_STATUS_CANCELLED, "cancelled", "input_cancelled"),
    ],
)
def test_terminal_input_replay_error_preserves_owned_identity(
    status_value: str,
    last_error: str,
    error_code: str,
):
    from fastapi import HTTPException

    from zerg.routers.session_chat import _conflict_for_existing_input

    existing = SimpleNamespace(
        id=7,
        client_request_id="request-1",
        status=status_value,
        last_error=last_error,
    )

    with pytest.raises(HTTPException) as raised:
        raise _conflict_for_existing_input(existing)

    detail = raised.value.detail
    assert detail["error_code"] == error_code
    assert detail["disposition"] == "accepted"
    assert detail["delivery_status"] == status_value
    assert detail["client_request_id"] == "request-1"
    assert detail["input_id"] == 7


def test_json_input_rejects_empty_text_by_contract(tmp_path):
    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    client, api_app_ref = _make_client(
        session_local,
        SimpleNamespace(id=user_id, email="x@y", role=UserRole.USER.value),
    )
    try:
        resp = client.post(
            f"/api/sessions/{session_id}/input",
            json={"text": "", "intent": "auto", "client_request_id": "empty-json-1"},
        )
        assert resp.status_code == 422, resp.text
        detail = resp.json()["detail"]
        assert any(item["loc"] == ["body", "text"] for item in detail)
    finally:
        api_app_ref.dependency_overrides = {}


def test_console_input_idempotency_conflict_is_structured_409(monkeypatch):
    from fastapi import HTTPException

    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response
    from zerg.services.console_turns import ConsoleTurnConflict
    from zerg.services.console_turns import ConsoleTurnUnavailable

    async def conflict(**_kwargs):
        raise ConsoleTurnConflict("client_request_id was reused with different text")

    async def no_receipt(**_kwargs):
        return None

    async def no_running_turn(**_kwargs):
        raise ConsoleTurnUnavailable("no_active_turn", "Session has no active Console turn")

    monkeypatch.setattr("zerg.routers.session_chat.enqueue_catalog_console_turn", conflict)
    # `auto` first looks for a running turn to steer; with none it enqueues one.
    monkeypatch.setattr("zerg.routers.session_chat.load_live_input_receipt_by_client_request", no_receipt)
    monkeypatch.setattr("zerg.services.console_turns.console_steer_target", no_running_turn)
    with pytest.raises(HTTPException) as raised:
        asyncio.run(
            _create_catalog_session_input_response(
                source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
                owner_id=1,
                body=SessionInputRequest(
                    text="different",
                    intent="auto",
                    client_request_id="console-conflict-1",
                ),
                db=None,
            )
        )

    assert raised.value.status_code == 409
    assert raised.value.detail["error_code"] == "idempotency_conflict"
    assert raised.value.detail["technical_detail"] == "client_request_id was reused with different text"
    assert raised.value.detail["message"].startswith("A different message was already sent")
    assert raised.value.detail["disposition"] == "unknown"
    assert raised.value.detail["client_request_id"] == "console-conflict-1"


def _patch_console_auto(monkeypatch, *, steer_failure=None, withdraw=True):
    """Wire `auto` on a Console session to a running turn whose adapter answers with ``steer_failure``."""
    calls: dict = {"enqueued": [], "withdrawn": []}

    async def withdraw_steer(**kwargs):
        calls["withdrawn"].append(kwargs["receipt_id"])
        return withdraw

    async def no_receipt(**_kwargs):
        return None

    async def running_target(**_kwargs):
        return SimpleNamespace(turn_id="turn-1", run_id="run-1", provider="codex")

    async def steer(_target, **kwargs):
        calls["steered"] = kwargs["text"]
        return SimpleNamespace(failure=steer_failure, outcome="steered")

    async def record(**_kwargs):
        return "receipt-1", []

    async def finish(**kwargs):
        calls["finished"] = kwargs

    async def enqueue(**kwargs):
        calls["enqueued"].append(kwargs["client_request_id"])
        return SimpleNamespace(
            turn_id=uuid4(), run_id=uuid4(), receipt_id=None, state="starting", created=True, error=None, error_code=None, is_fresh=True
        )

    monkeypatch.setattr("zerg.routers.session_chat.load_live_input_receipt_by_client_request", no_receipt)
    monkeypatch.setattr("zerg.services.console_turns.console_steer_target", running_target)
    monkeypatch.setattr("zerg.services.console_turns.steer_console_turn", steer)
    monkeypatch.setattr("zerg.routers.session_chat._record_input_receipt", record)
    monkeypatch.setattr("zerg.routers.session_chat._finish_catalog_input_receipt", finish)
    monkeypatch.setattr("zerg.routers.session_chat.enqueue_catalog_console_turn", enqueue)
    monkeypatch.setattr("zerg.routers.session_chat.withdraw_refused_steer_receipt_catalog", withdraw_steer)
    return calls


def test_console_auto_steers_the_running_turn(monkeypatch):
    """The 2026-11-29 phone report: `auto` to a running Console turn enters it, decided on arrival."""
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    calls = _patch_console_auto(monkeypatch)
    response = asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(text="does it auto inject?", intent="auto", client_request_id="console-auto-1"),
            db=None,
        )
    )

    assert response.outcome == "sent"
    assert response.intent == "steer"
    assert calls["steered"] == "does it auto inject?"
    assert calls["enqueued"] == []


def test_console_auto_whose_turn_ended_first_starts_a_turn(monkeypatch):
    """The turn ended between the check and the adapter: `auto` starts a turn rather than failing."""
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    calls = _patch_console_auto(monkeypatch, steer_failure=("turn_ended", "gone"))
    response = asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(text="late", intent="auto", client_request_id="console-auto-2"),
            db=None,
        )
    )

    assert response.turn is not None and response.turn.state == "starting"
    # One message, one receipt: the refused steer's receipt is withdrawn and the
    # turn keeps the sender's own id, so no "Not delivered" row stands beside it.
    assert calls["withdrawn"] == ["receipt-1"]
    assert calls["enqueued"] == ["console-auto-2"]
    assert "finished" not in calls


def test_console_auto_refused_as_not_steerable_starts_a_turn_under_its_own_id(monkeypatch):
    """The 2026-12-08 hosted stranger run: Codex answered turn_not_steerable and the phone showed raw engine text."""
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    calls = _patch_console_auto(
        monkeypatch,
        steer_failure=("turn_not_steerable", "Codex Console turn 5677f350 did not take the steer: turn_not_steerable"),
    )
    response = asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(text="Reply with STEERED", intent="auto", client_request_id="console-auto-3"),
            db=None,
        )
    )

    assert response.turn is not None
    assert calls["enqueued"] == ["console-auto-3"]


def test_console_auto_falls_back_to_a_derived_id_when_the_steer_cannot_be_withdrawn(monkeypatch):
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    calls = _patch_console_auto(monkeypatch, steer_failure=("turn_ended", "gone"), withdraw=False)
    asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(text="late", intent="auto", client_request_id="console-auto-4"),
            db=None,
        )
    )

    # Clients hide a steer that failed with exactly `turn_ended`.
    assert calls["finished"]["error"] == "turn_ended"
    assert calls["enqueued"] == ["console-auto-4~turn"]


def test_console_explicit_steer_refusal_is_a_plain_sentence(monkeypatch):
    from fastapi import HTTPException

    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    calls = _patch_console_auto(
        monkeypatch,
        steer_failure=("turn_not_steerable", "Codex Console turn 5677f350 did not take the steer: turn_not_steerable"),
    )
    with pytest.raises(HTTPException) as raised:
        asyncio.run(
            _create_catalog_session_input_response(
                source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
                owner_id=1,
                body=SessionInputRequest(text="now", intent="steer", client_request_id="console-steer-1"),
                db=None,
            )
        )

    detail = raised.value.detail
    assert detail["error_code"] == "turn_ended"
    assert "5677f350" not in detail["message"] and "turn_not_steerable" not in detail["message"]
    assert detail["message"].startswith("The turn finished before your message arrived")
    assert "5677f350" in detail["technical_detail"]
    assert calls["finished"]["error"].startswith("turn_ended: ")
    assert calls["enqueued"] == []


def test_console_input_preserves_ambiguous_start_as_queued(monkeypatch):
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response
    from zerg.services.console_turns import CatalogConsoleTurn

    async def ambiguous(**_kwargs):
        return CatalogConsoleTurn(
            turn_id=uuid4(),
            run_id=uuid4(),
            state="starting",
            created=True,
            error_code="turn_start_ambiguous",
            error="Machine Agent could not prove the provider start outcome",
        )

    monkeypatch.setattr("zerg.routers.session_chat.enqueue_catalog_console_turn", ambiguous)
    response = asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(
                text="attach this",
                # `follow_up` goes straight to a new Console turn; `auto` would look for one to steer first.
                intent="follow_up",
                client_request_id="console-ambiguous-1",
            ),
            db=None,
        )
    )

    assert response.outcome == "queued"
    assert response.turn.state == "starting"


def test_console_follow_up_is_stored_and_reported_as_follow_up(monkeypatch):
    """The sender's choice reaches the turn row and the response, not a hardcoded `auto`."""
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response
    from zerg.services.console_turns import CatalogConsoleTurn

    seen: dict = {}

    async def enqueue(**kwargs):
        seen.update(kwargs)
        return CatalogConsoleTurn(turn_id=uuid4(), run_id=uuid4(), state="queued", created=True)

    monkeypatch.setattr("zerg.routers.session_chat.enqueue_catalog_console_turn", enqueue)
    response = asyncio.run(
        _create_catalog_session_input_response(
            source_session=SimpleNamespace(id=uuid4(), command_family="console_turn"),
            owner_id=1,
            body=SessionInputRequest(text="after this", intent="follow_up", client_request_id="console-follow-up-1"),
            db=None,
        )
    )

    assert seen["intent"] == "follow_up"
    assert response.intent == "follow_up"


def test_report_id_is_rejected_for_non_console_input():
    from fastapi import HTTPException

    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response

    with pytest.raises(HTTPException) as raised:
        asyncio.run(
            _create_catalog_session_input_response(
                source_session=SimpleNamespace(id=uuid4(), command_family="helm"),
                owner_id=1,
                body=SessionInputRequest(
                    text="not a Console turn",
                    intent="auto",
                    client_request_id="non-console-report-1",
                    report_id=uuid4(),
                ),
                db=None,
            )
        )

    assert raised.value.status_code == 400
    detail = raised.value.detail
    assert detail["error_code"] == "report_id_unsupported"
    assert detail["technical_detail"] == "report_id is only supported for Console sessions"
    assert detail["message"].startswith("A bug report can only be attached")
    assert detail["disposition"] == "rejected"
    assert detail["client_request_id"] == "non-console-report-1"


def test_intent_auto_sends_now_and_acks_from_the_live_receipt(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-auto@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "hello", "intent": "auto", "client_request_id": "live-auto-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent"
        assert body["intent"] == "auto"
        assert body["input_id"] is None
        assert body["live_input_id"]

        assert len(websocket.sent) == 1
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.send_text"
        assert frame["payload"]["text"] == "hello"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="live-auto-1",
        )
        assert receipt["id"] == body["live_input_id"]
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["delivery_request_id"]
        # An auto send is delivered from the catalog receipt alone; nothing is
        # projected into an archive session_inputs row on the way.
        assert receipt["archive_session_input_id"] is None
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_delivered_send_answers_sent_when_catalog_writes_are_late(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    """david010, 2026-12-03: Claude took the message, then both bookkeeping
    writes missed their 1 s deadline behind a post-deploy ANALYZE and the send
    answered 502 delivery_unknown. The engine's ok is the answer; the receipt write lands late."""
    from zerg.catalogd.client import CatalogClient
    from zerg.services import catalog_write_retry

    email = "live-late-write@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))
    monkeypatch.setattr(catalog_write_retry, "RETRY_DELAYS_SECS", (0.05, 0.1, 0.2))
    missed: list[str] = []
    called: list[str] = []
    real_call = CatalogClient.call

    async def _late_call(self, method, params, *args, **kwargs):
        called.append(method)
        if method == "session.input.finish.v2" and method not in missed:
            missed.append(method)
            raise TimeoutError(f"catalogd deadline exceeded for {method}")
        return await real_call(self, method, params, *args, **kwargs)

    monkeypatch.setattr(CatalogClient, "call", _late_call)

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "rebase is still running?", "intent": "auto", "client_request_id": "live-late-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "sent"
        assert len(websocket.sent) == 1
        assert missed == ["session.input.finish.v2"]
        # One record per send: the receipt. The lease is read, no control
        # operation is reserved or finished beside it.
        assert "control.grant.read.v2" in called
        assert "control.command.prepare.v2" not in called
        assert "control.operation.finish.v2" not in called

        deadline = datetime.now(timezone.utc) + timedelta(seconds=5)
        receipt = None
        while datetime.now(timezone.utc) < deadline:
            # The retry runs on the app's loop; a request gives it turns.
            live_catalog_client.get(f"/sessions/{session_id}/inputs", cookies=cookies)
            receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="live-late-1")
            if receipt["status"] == INPUT_STATUS_DELIVERED:
                break
        assert receipt is not None and receipt["status"] == INPUT_STATUS_DELIVERED
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_auto_input_dedupes_on_the_live_receipt(live_catalog, live_catalog_client):  # noqa: F811
    """A repeated client_request_id acks the first receipt without sending twice."""

    email = "live-dedupe@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        payload = {"text": "already sent", "intent": "auto", "client_request_id": "live-repeat-1"}
        first = live_catalog_client.post(f"/sessions/{session_id}/input", json=payload, cookies=cookies)
        assert first.status_code == 200, first.text
        asyncio.run(session_lock_manager.release(str(session_id)))
        second = live_catalog_client.post(f"/sessions/{session_id}/input", json=payload, cookies=cookies)
        assert second.status_code == 200, second.text

        assert second.json()["outcome"] == "sent"
        assert second.json()["live_input_id"] == first.json()["live_input_id"]
        assert second.json()["input_id"] is None
        # The second post is answered from the receipt; the machine sees one send.
        assert len(websocket.sent) == 1
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


@pytest.mark.parametrize(
    "code, recorded, outcome",
    [("delivery_unknown", False, "unknown"), ("delivery_unknown", True, "sent"), ("provider_launch_failed", True, "sent")],
)
def test_failed_replay_returns_existing_receipt_without_redispatch(live_catalog, live_catalog_client, code, recorded, outcome):
    import json

    email = "live-unknown-replay@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    device_id = "codex-unknown-replay"
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="codex",
        device_id=device_id,
        launch_surface="test",
    )
    websocket = asyncio.run(
        _register_fake_machine_control(
            owner_id=owner_id,
            supports=["codex.send"],
            device_id=device_id,
        )
    )
    client_request_id = "live-unknown-replay-1"
    text = "retry the original operation"
    try:
        created = live_catalog.rpc(
            "session.input.receipt.upsert.v2",
            {
                "receipt": {
                    "owner_id": owner_id,
                    "session_id": session_id,
                    "provider": "codex",
                    "text": text,
                    "intent": "auto",
                    "status": INPUT_STATUS_FAILED,
                    "client_request_id": client_request_id,
                    "device_id": device_id,
                    "thread_id": None,
                    "archive_session_input_id": None,
                    "control_command_id": None,
                    "delivery_request_id": "delivery-unknown-1",
                    "enqueue_archive_projection": False,
                    "error": {
                        "code": code,
                        "message": "provider acknowledgement was lost",
                    },
                    "expires_at": None,
                }
            },
        )
        receipt_id = created["receipt"]["id"]
        if recorded:
            import sqlite3

            from zerg.services.catalogd_supervisor import catalogd_paths

            with sqlite3.connect(catalogd_paths()[0]) as conn:
                conn.execute(
                    "UPDATE live_session_input_receipts SET durable_event_id = 'line-42', durable_event_at = created_at WHERE id = ?",
                    (receipt_id,),
                )
        response = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={
                "text": text,
                "intent": "auto",
                "client_request_id": client_request_id,
            },
            cookies=cookies,
        )

        assert response.status_code == 200, response.text
        body = response.json()
        assert body["outcome"] == outcome
        assert body["disposition"] == "accepted"
        assert body["client_request_id"] == client_request_id
        assert body["live_input_id"] == receipt_id
        assert websocket.sent == []
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id=client_request_id,
        )
        assert receipt["status"] == INPUT_STATUS_FAILED
        assert json.loads(receipt["error_json"])["code"] == code
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_live_input_projection_creates_archive_row_and_links_turn(tmp_path):
    from zerg.services.session_turns import create_session_turn

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        create_session_turn(db, session_id=session_id, request_id="req-live-project")

        input_id = _project_live_input_to_archive(
            db,
            source_session_id=session_id,
            owner_id=user_id,
            text="project me later",
            intent="auto",
            client_request_id="ios-live-project",
            delivery_request_id="req-live-project",
        )

        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        assert row.status == INPUT_STATUS_DELIVERED
        assert row.client_request_id == "ios-live-project"
        assert row.delivery_request_id == "req-live-project"

        turn = db.query(SessionTurn).filter(SessionTurn.session_id == session_id, SessionTurn.request_id == "req-live-project").one()
        assert turn.session_input_id == input_id


def _assert_provider_auto_input_routes_through_machine_control(
    live: LiveCatalog,
    client,
    *,
    provider: str,
    support: str,
) -> None:
    email = f"live-{provider}-send@test.local"
    owner_id = live.create_user(email)
    cookies = {"longhouse_session": live.browser_cookie(owner_id=owner_id, email=email)}
    device_id = f"{provider}-machine-control"
    session_id = _seed_live_catalog_session(live, owner_id=owner_id, provider=provider, device_id=device_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=[support], device_id=device_id))

    try:
        resp = client.post(
            f"/sessions/{session_id}/input",
            json={"text": f"ship through {provider}", "intent": "auto", "client_request_id": f"{provider}-send-1"},
            cookies=cookies,
        )

        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent"
        assert body["intent"] == "auto"
        assert len(websocket.sent) == 1
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.send_text"
        assert frame["session_id"] == session_id
        assert str(frame["command_id"]).startswith(f"managed-control:{session_id}:session.send_text:")
        assert frame["payload"]["provider"] == provider
        assert frame["payload"]["text"] == f"ship through {provider}"
        # Authorization binds the adapter identity the Helm launch seeded, so
        # the engine is handed a control grant rather than a bare session id.
        assert frame["payload"]["longhouse_control_grant"]["run_id"]
        # Every provider's direct send is serialized with the drain through the
        # one per-session lock, so a newer SEND cannot overtake a receipt the
        # drain is already delivering.
        assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is True

        receipt = _live_catalog_receipt(
            live,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id=f"{provider}-send-1",
        )
        assert receipt["id"] == body["live_input_id"]
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["archive_session_input_id"] is None
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_claude_auto_input_routes_through_machine_control(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_auto_input_routes_through_machine_control(
        live_catalog,
        live_catalog_client,
        provider="claude",
        support="claude.send",
    )


def test_opencode_auto_input_routes_through_machine_control(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_auto_input_routes_through_machine_control(
        live_catalog,
        live_catalog_client,
        provider="opencode",
        support="opencode.send",
    )


def test_omp_auto_input_uses_the_native_send_path_under_the_send_lock(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_auto_input_routes_through_machine_control(
        live_catalog,
        live_catalog_client,
        provider="omp",
        support="omp.send",
    )


def test_omp_busy_send_refusal_keeps_the_receipt_queued(live_catalog, live_catalog_client):  # noqa: F811
    """The adapter's turn started after the observed boundary: it refuses with
    turn_active, and the durable receipt goes back to the queue for the
    turn-boundary drain instead of being reported sent or failed."""

    email = "live-omp-busy-send@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    device_id = "omp-busy-machine"
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, provider="omp", device_id=device_id)
    websocket = _TurnActiveMachineWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=device_id,
            machine_name=device_id,
            engine_build="test-engine",
            supports=["omp.send"],
            websocket=websocket,
        )
    )
    try:
        response = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "after this turn", "intent": "auto", "client_request_id": "omp-busy-send-1"},
            cookies=cookies,
        )

        assert response.status_code == 200, response.text
        assert response.json()["outcome"] == "queued"
        assert len(websocket.sent) == 1
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="omp-busy-send-1",
        )
        assert receipt["status"] == INPUT_STATUS_QUEUED
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_legacy_send_live_to_a_busy_omp_session_says_turn_active(live_catalog, live_catalog_client):  # noqa: F811
    """A path with no durable queue reports the adapter's busy refusal plainly
    (409 turn_active, nothing sent) instead of a generic send failure."""

    email = "live-omp-busy-send-live@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    device_id = "omp-busy-send-live-machine"
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, provider="omp", device_id=device_id)
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=device_id,
            machine_name=device_id,
            engine_build="test-engine",
            supports=["omp.send"],
            websocket=_TurnActiveMachineWebSocket(),
        )
    )
    try:
        response = live_catalog_client.post(
            f"/sessions/{session_id}/send-live",
            json={"message": "while busy"},
            cookies=cookies,
        )
        assert response.status_code == 409, response.text
        assert response.json()["error_code"] == "turn_active"
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_omp_disconnected_input_stays_queued_for_recovery(live_catalog, live_catalog_client):  # noqa: F811
    owner_id = live_catalog.create_user("live-omp-disconnected@test.local")
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email="live-omp-disconnected@test.local")}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="omp",
        device_id="omp-disconnected-machine",
    )
    request_id = "omp-disconnected-queued-1"

    response = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "deliver after reconnect", "intent": "follow_up", "client_request_id": request_id},
        cookies=cookies,
    )

    assert response.status_code == 200, response.text
    assert response.json()["outcome"] == "queued"
    receipt = _live_catalog_receipt(
        live_catalog,
        owner_id=owner_id,
        session_id=session_id,
        client_request_id=request_id,
    )
    assert receipt["status"] == INPUT_STATUS_QUEUED


def test_codex_auto_input_routes_through_machine_control(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_auto_input_routes_through_machine_control(
        live_catalog,
        live_catalog_client,
        provider="codex",
        support="codex.send",
    )


def test_antigravity_auto_input_is_routed_through_the_hook_inbox(live_catalog, live_catalog_client):  # noqa: F811
    # The hook-inbox send path is routed and the Helm launcher seeds the
    # control identity authorization binds against, so the input is accepted
    # and reaches the machine.
    _assert_provider_auto_input_routes_through_machine_control(
        live_catalog,
        live_catalog_client,
        provider="antigravity",
        support="antigravity.send",
    )


class _DisconnectOnSendMachineWebSocket:
    """Fake Machine Agent that drops its control channel as the command goes out.

    Mimics the most plausible "no babysitting" steer-loop failure: the engine's
    control WebSocket disconnects while a send_text is in flight. The frame is
    recorded, then the connection unregisters itself, which fails the pending
    command via the registry's disconnect path.
    """

    def __init__(self, *, owner_id: int, device_id: str):
        self.sent: list[dict[str, object]] = []
        self._owner_id = owner_id
        self._device_id = device_id

    async def send_json(self, message):
        self.sent.append(message)
        await get_machine_control_channel_registry().unregister(
            owner_id=self._owner_id,
            device_id=self._device_id,
            websocket=self,
        )


def _assert_provider_inflight_disconnect_fails_cleanly(
    live: LiveCatalog,
    client,
    *,
    provider: str,
    support: str,
) -> None:
    email = f"live-{provider}-disconnect@test.local"
    owner_id = live.create_user(email)
    cookies = {"longhouse_session": live.browser_cookie(owner_id=owner_id, email=email)}
    device_id = f"{provider}-machine-control"
    session_id = _seed_live_catalog_session(live, owner_id=owner_id, provider=provider, device_id=device_id)
    websocket = _DisconnectOnSendMachineWebSocket(owner_id=owner_id, device_id=device_id)
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=device_id,
            machine_name=device_id,
            engine_build="test-engine",
            supports=[support],
            websocket=websocket,
        )
    )

    try:
        resp = client.post(
            f"/sessions/{session_id}/input",
            json={
                "text": f"steer through {provider}",
                "intent": "auto",
                "client_request_id": f"{provider}-disconnect-1",
            },
            cookies=cookies,
        )

        # The engine dropped mid-command: the provider may or may not have
        # received the text, so the client must see an explicit unknown
        # outcome, never a false "sent" and never a replay-inviting failure.
        assert resp.status_code == 503, resp.text
        assert resp.json()["detail"]["error_code"] == "delivery_unknown"
        assert len(websocket.sent) == 1
        assert websocket.sent[0]["command_type"] == "session.send_text"

        receipt = _live_catalog_receipt(
            live,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id=f"{provider}-disconnect-1",
        )
        # The crucial "no babysitting" guarantee: a dropped send is NOT
        # silently marked delivered.
        # An indeterminate dispatch keeps its claim (status delivering with a
        # delivery_unknown error) so a retry cannot replay the text blindly.
        assert receipt["status"] == INPUT_STATUS_DELIVERING
        assert receipt["status"] != INPUT_STATUS_DELIVERED
        assert receipt["error_json"]
        # Lock must be released so the next steer attempt is not wedged.
        assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_claude_inflight_disconnect_fails_cleanly(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_inflight_disconnect_fails_cleanly(
        live_catalog,
        live_catalog_client,
        provider="claude",
        support="claude.send",
    )


def test_codex_inflight_disconnect_fails_cleanly(live_catalog, live_catalog_client):  # noqa: F811
    _assert_provider_inflight_disconnect_fails_cleanly(
        live_catalog,
        live_catalog_client,
        provider="codex",
        support="codex.send",
    )


def test_queue_input_acks_from_live_receipt_without_archive_row(live_catalog, live_catalog_client):  # noqa: F811
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    email = "live-queue@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    # A control channel that would happily accept a send, so "nothing was
    # dispatched" below is a fact about queue intent, not about the machine.
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))
    reset_pubsub_for_test()

    async def session_wakes() -> list[dict]:
        # Replay from the start: the wake was published before this attached.
        with get_pubsub().subscribe(topic_session(str(session_id)), since_seq=0) as subscription:
            wakes = []
            while (message := await subscription.next_message(timeout=0.1)) is not None:
                wakes.append(message.payload)
            return wakes

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "queued hot", "intent": "follow_up", "client_request_id": "live-queue-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "queued"
        assert body["input_id"] is None
        assert body["live_input_id"]
        assert [(row["live_input_id"], row["client_request_id"], row["text"], row["status"]) for row in body["queued"]] == [
            (body["live_input_id"], "live-queue-1", "queued hot", "queued")
        ]
        assert websocket.sent == []
        # Only the receipt changed, so the wake is what tells an open phone or
        # browser that a message is now waiting behind the running turn.
        assert [wake["kind"] for wake in asyncio.run(session_wakes())] == ["input_queued"]

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="live-queue-1",
        )
        assert receipt["id"] == body["live_input_id"]
        assert receipt["status"] == INPUT_STATUS_QUEUED
        assert receipt["client_request_id"] == "live-queue-1"
        # The catalog receipt is the whole record. Queuing projects nothing into
        # an archive session_inputs row, so nothing binds it to one.
        assert receipt["archive_session_input_id"] is None
    finally:
        asyncio.run(_clear_machine_control_registry())
        reset_pubsub_for_test()


def test_cancel_live_queued_input_uses_live_receipt(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-cancel@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    queued = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "cancel hot", "intent": "follow_up", "client_request_id": "live-cancel-1"},
        cookies=cookies,
    )
    assert queued.status_code == 200, queued.text
    live_input_id = queued.json()["live_input_id"]

    resp = live_catalog_client.delete(f"/sessions/{session_id}/inputs/live/{live_input_id}", cookies=cookies)
    assert resp.status_code == 200, resp.text
    assert resp.json() == {"cancelled": True, "live_input_id": live_input_id, "input_id": None}

    listed = live_catalog_client.get(f"/sessions/{session_id}/inputs", cookies=cookies)
    assert listed.status_code == 200, listed.text
    assert listed.json() == []
    receipt = _live_catalog_receipt(
        live_catalog,
        owner_id=owner_id,
        session_id=session_id,
        client_request_id="live-cancel-1",
    )
    assert receipt["id"] == live_input_id
    assert receipt["status"] == INPUT_STATUS_CANCELLED


def test_client_request_id_unique_constraint_blocks_duplicate_rows(tmp_path):
    from sqlalchemy.exc import IntegrityError

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        create_session_input(
            db,
            session_id=session_id,
            text="once",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-unique-1",
        )
        try:
            create_session_input(
                db,
                session_id=session_id,
                text="twice",
                owner_id=user_id,
                intent="follow_up",
                status=INPUT_STATUS_QUEUED,
                client_request_id="ios-unique-1",
            )
        except IntegrityError:
            db.rollback()
        else:
            raise AssertionError("duplicate client request id inserted")

        rows = db.query(SessionInput).filter(SessionInput.session_id == session_id).all()
        assert len(rows) == 1
        assert rows[0].body == "once"


def test_client_request_id_same_key_different_owner_creates_separate_inputs(tmp_path):
    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        second_user = User(email="second-owner@test.local", role=UserRole.USER.value)
        db.add(second_user)
        db.flush()
        first = create_session_input(
            db,
            session_id=session_id,
            text="same owner scoped id",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="shared-client-key",
        )
        second = create_session_input(
            db,
            session_id=session_id,
            text="same owner scoped id",
            owner_id=second_user.id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="shared-client-key",
        )
        db.commit()

        assert first.id != second.id
        rows = (
            db.query(SessionInput)
            .filter(SessionInput.session_id == session_id, SessionInput.client_request_id == "shared-client-key")
            .all()
        )
        assert {row.owner_id for row in rows} == {user_id, second_user.id}


def test_duplicate_integrity_retry_path_reuses_failed_input(tmp_path):
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_session_input_or_existing

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    with session_local() as db:
        session = db.query(AgentSession).filter(AgentSession.id == session_id).one()
        failed = create_session_input(
            db,
            session_id=session_id,
            text="retry after failed race",
            owner_id=user_id,
            intent="auto",
            status=INPUT_STATUS_FAILED,
            client_request_id="race-client-key",
            delivery_request_id="old-delivery",
        )
        db.commit()
        failed_id = int(failed.id)

        row = _create_session_input_or_existing(
            db=db,
            source_session=session,
            owner_id=user_id,
            body=SessionInputRequest(
                text="retry after failed race",
                intent="auto",
                client_request_id="race-client-key",
            ),
            intent="auto",
            status_value=INPUT_STATUS_DELIVERING,
            client_request_id="race-client-key",
            delivery_request_id="new-delivery",
        )
        db.commit()

        assert isinstance(row, SessionInput)
        assert int(row.id) == failed_id
        assert row.status == INPUT_STATUS_DELIVERING
        assert row.delivery_request_id == "new-delivery"


def test_queue_drain_preserves_client_request_id(tmp_path):
    from zerg.services.session_inputs import claim_next_queued

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="drain me",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-drain-1",
        )

        claimed = claim_next_queued(db, session_id, delivery_request_id="drain-delivery-1")

        assert claimed is not None
        assert claimed.id == row.id
        assert claimed.client_request_id == "ios-drain-1"
        assert claimed.delivery_request_id == "drain-delivery-1"


class _UnansweredMachineWebSocket:
    """Fake Machine Agent that takes the command and answers only after the dispatcher stopped waiting.

    The frame is recorded and the pending command fails the way the
    dispatcher's own wait running out fails it, with the connection still up.
    The test then delivers the engine's reply through the control socket's
    own path (``_deliver_late_reply``).
    """

    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        registry = get_machine_control_channel_registry()
        async with registry._lock:
            pending = registry._pending.pop(str(message["command_id"]), None)
        if pending is not None and not pending.future.done():
            pending.future.set_exception(RuntimeError("Machine Agent control command timed out after 15 seconds"))


def _register_unanswered_machine_control(*, owner_id: int, supports: list[str]) -> _UnansweredMachineWebSocket:
    websocket = _UnansweredMachineWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=LIVE_CATALOG_DEVICE_ID,
            machine_name=LIVE_CATALOG_DEVICE_ID,
            engine_build="test-engine",
            supports=supports,
            websocket=websocket,
        )
    )
    return websocket


def _deliver_late_reply(*, owner_id: int, command_id: str, ok: bool, result: dict | None = None, error: dict | None = None) -> bool:
    """What the control socket does with a command_result nobody is waiting for."""

    from zerg.routers.agents_control import _reconcile_machine_control_operation_result

    message: dict[str, object] = {"type": "command_result", "command_id": command_id, "ok": ok}
    if result is not None:
        message["result"] = result
    if error is not None:
        message["error"] = error

    async def deliver() -> bool:
        registry = get_machine_control_channel_registry()
        assert await registry.complete_command(message, owner_id=owner_id, device_id=LIVE_CATALOG_DEVICE_ID) is False
        return await _reconcile_machine_control_operation_result(message, owner_id=owner_id, device_id=LIVE_CATALOG_DEVICE_ID)

    return asyncio.run(deliver())


def _send_unanswered_helm_input(live: LiveCatalog, client, *, email: str, client_request_id: str) -> tuple[int, str, str]:
    """An auto send the Machine Agent does not answer in time: (owner_id, session_id, command_id)."""

    owner_id = live.create_user(email)
    cookies = {"longhouse_session": live.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live, owner_id=owner_id)
    websocket = _register_unanswered_machine_control(owner_id=owner_id, supports=["claude.send"])
    resp = client.post(
        f"/sessions/{session_id}/input",
        json={"text": "is the rebase done?", "intent": "auto", "client_request_id": client_request_id},
        cookies=cookies,
    )
    assert resp.status_code == 503, resp.text
    assert resp.json()["detail"]["error_code"] == "delivery_unknown"
    assert len(websocket.sent) == 1
    assert websocket.sent[0]["command_type"] == "session.send_text"
    receipt = _live_catalog_receipt(live, owner_id=owner_id, session_id=session_id, client_request_id=client_request_id)
    assert receipt["status"] == INPUT_STATUS_DELIVERING
    assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False
    return owner_id, session_id, str(websocket.sent[0]["command_id"])


def test_late_delivered_reply_settles_an_unanswered_send(live_catalog, live_catalog_client):  # noqa: F811
    """The engine answered after the dispatcher stopped waiting. Its reply is the
    outcome: the receipt is delivered and linked to the row the engine named,
    without waiting for the sweeper or a transcript echo."""

    try:
        owner_id, session_id, command_id = _send_unanswered_helm_input(
            live_catalog, live_catalog_client, email="late-ok@test.local", client_request_id="late-ok-1"
        )

        # A reply that proves nothing leaves the receipt as it was.
        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=False,
            error={"code": "delivery_unknown", "message": "claimed but not finalized"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-ok-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERING

        # Another owner's machine cannot settle it.
        assert (
            _deliver_late_reply(owner_id=owner_id + 1, command_id=command_id, ok=True, result={"exit_code": 0, "stdout": "", "stderr": ""})
            is False
        )

        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=True,
            result={"exit_code": 0, "stdout": "", "stderr": "", "transcript_event_id": "late-ok-event-1"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-ok-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["durable_event_id"] == "late-ok-event-1"
        assert receipt["error_json"] is None

        # A failure that arrives after delivery never downgrades it.
        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=False,
            error={"code": "provider_rejected", "message": "too late"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-ok-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["durable_event_id"] == "late-ok-event-1"
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_a_second_reply_names_the_row_of_a_send_already_delivered(live_catalog, live_catalog_client):  # noqa: F811
    """A Claude Helm send whose turn opened after its reply (queued behind a running
    turn, or a slow prompt hook): the Machine Agent answers delivered with no row,
    then sends the same result again once Claude Code writes the row
    (engine/src/control_channel/follow_ups.rs). That second reply links it."""

    try:
        owner_id, session_id, command_id = _send_unanswered_helm_input(
            live_catalog, live_catalog_client, email="late-row@test.local", client_request_id="late-row-1"
        )
        first = {"exit_code": 0, "stdout": "", "stderr": "", "owner_input_path": "claude_mod", "owner_input_turn_started": False}
        assert _deliver_late_reply(owner_id=owner_id, command_id=command_id, ok=True, result=first)
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-row-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["durable_event_id"] is None

        assert _deliver_late_reply(owner_id=owner_id, command_id=command_id, ok=True, result={**first, "transcript_event_id": "row-late"})
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-row-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["durable_event_id"] == "row-late"
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_late_failure_fails_a_send_still_delivering(live_catalog, live_catalog_client):  # noqa: F811
    try:
        owner_id, session_id, command_id = _send_unanswered_helm_input(
            live_catalog, live_catalog_client, email="late-fail@test.local", client_request_id="late-fail-1"
        )

        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=False,
            error={"code": "provider_rejected", "message": "Claude refused the message"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-fail-1")
        assert receipt["status"] == INPUT_STATUS_FAILED
        error = json.loads(receipt["error_json"])
        assert error["message"] == "provider_rejected: Claude refused the message"
    finally:
        asyncio.run(_clear_machine_control_registry())


@pytest.mark.parametrize("code", ["turn_active", "input_not_claimed", "session_not_attached"])
def test_late_refusal_before_delivery_returns_the_send_to_the_queue(code, live_catalog, live_catalog_client):  # noqa: F811
    """The model never saw it, so a late refusal queues it as an on-time one does."""
    try:
        owner_id, session_id, command_id = _send_unanswered_helm_input(
            live_catalog, live_catalog_client, email=f"late-{code}@test.local", client_request_id=f"late-{code}-1"
        )

        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=False,
            error={"code": code, "message": "not now"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id=f"late-{code}-1")
        assert receipt["status"] == INPUT_STATUS_QUEUED
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_late_reply_after_the_sweeper_verdict(live_catalog, live_catalog_client):  # noqa: F811
    """The sweeper already said "no answer". A late failure leaves that verdict
    alone; a late delivery overrides it."""

    import sqlite3

    from zerg.services.catalogd_supervisor import catalogd_paths

    try:
        owner_id, session_id, command_id = _send_unanswered_helm_input(
            live_catalog, live_catalog_client, email="late-swept@test.local", client_request_id="late-swept-1"
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-swept-1")
        stale_iso = (datetime.now(timezone.utc) - timedelta(seconds=300)).strftime("%Y-%m-%d %H:%M:%S.%f")
        live_database_path, _ = catalogd_paths()
        with sqlite3.connect(live_database_path) as conn:
            conn.execute("UPDATE live_session_input_receipts SET updated_at = ? WHERE id = ?", (stale_iso, receipt["id"]))
            conn.commit()
        assert live_catalog.rpc("session.input.sweep_stale.v2", {"limit": 100})["swept"] == 1
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-swept-1")
        assert receipt["status"] == INPUT_STATUS_FAILED
        assert json.loads(receipt["error_json"])["code"] == "delivery_unknown"

        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=command_id,
            ok=False,
            error={"code": "provider_rejected", "message": "refused"},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-swept-1")
        assert receipt["status"] == INPUT_STATUS_FAILED
        assert json.loads(receipt["error_json"])["code"] == "delivery_unknown"

        assert _deliver_late_reply(owner_id=owner_id, command_id=command_id, ok=True, result={"exit_code": 0, "stdout": "", "stderr": ""})
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-swept-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["error_json"] is None
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_late_delivered_reply_settles_a_drained_send(live_catalog, live_catalog_client):  # noqa: F811
    """The queue drain seeds its command id from the receipt, not the claim token."""

    from zerg.services.live_control_catalog import wake_next_live_catalog_input

    email = "late-drain@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = _register_unanswered_machine_control(owner_id=owner_id, supports=["claude.send"])

    try:
        queued = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "drain me late", "intent": "follow_up", "client_request_id": "late-drain-1"},
            cookies=cookies,
        )
        assert queued.status_code == 200, queued.text

        assert asyncio.run(wake_next_live_catalog_input(session_id)) is False
        assert len(websocket.sent) == 1
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-drain-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERING

        assert _deliver_late_reply(
            owner_id=owner_id,
            command_id=str(websocket.sent[0]["command_id"]),
            ok=True,
            result={"exit_code": 0, "stdout": "", "stderr": ""},
        )
        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="late-drain-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_live_queue_drain_dispatches_catalog_receipt_without_archive_projection(live_catalog, live_catalog_client):  # noqa: F811
    """A queued catalog receipt drains through the catalog drainer, not the archive one.

    ``wake_session_input_queue`` is the archive-lane drainer and reads
    ``session_inputs``. A Runtime Host has no archive row to read: after a
    terminal turn it calls ``wake_next_live_catalog_input``, which claims the
    receipt through catalogd, dispatches it over the machine control channel
    and finishes it back in the catalog.
    """

    from zerg.services.live_control_catalog import wake_next_live_catalog_input

    email = "live-drain@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        queued = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "drain hot receipt", "intent": "follow_up", "client_request_id": "live-drain-1"},
            cookies=cookies,
        )
        assert queued.status_code == 200, queued.text
        live_input_id = queued.json()["live_input_id"]

        assert asyncio.run(wake_next_live_catalog_input(session_id)) is True

        assert len(websocket.sent) == 1, "the drained receipt must reach the machine control channel"
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.send_text"
        assert frame["session_id"] == session_id
        assert frame["payload"]["text"] == "drain hot receipt"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="live-drain-1",
        )
        assert receipt["id"] == live_input_id
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["delivery_request_id"]
        # Delivered from the catalog alone: no archive row was created for it,
        # so nothing was projected and nothing links back.
        assert receipt["archive_session_input_id"] is None
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_queue_wake_defers_behind_active_turn(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_turns import create_session_turn
    from zerg.services.session_turns import mark_session_turn_send_accepted

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    dispatch_calls = _stub_dispatch(monkeypatch)

    with session_local() as db:
        create_session_turn(db, session_id=session_id, request_id="req-active-prior")
        mark_session_turn_send_accepted(db, session_id=session_id, request_id="req-active-prior")
        row = create_session_input(
            db,
            session_id=session_id,
            text="wait behind active turn",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-active-gate-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()
        db.commit()

    result = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_active_turn",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        assert row.status == INPUT_STATUS_QUEUED
    assert result.dispatched is False
    assert result.reason == "active_turn"
    assert dispatch_calls == []


def test_queue_wake_drains_after_prior_turn_terminal(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_turns import create_session_turn
    from zerg.services.session_turns import mark_session_turn_send_accepted
    from zerg.services.session_turns import mark_session_turn_terminal

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    _stub_dispatch(monkeypatch)

    with session_local() as db:
        create_session_turn(db, session_id=session_id, request_id="req-terminal-prior")
        mark_session_turn_send_accepted(db, session_id=session_id, request_id="req-terminal-prior")
        mark_session_turn_terminal(db, session_id=session_id, request_id="req-terminal-prior", phase="idle")
        row = create_session_input(
            db,
            session_id=session_id,
            text="drain after terminal prior turn",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-terminal-gate-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()
        db.commit()

    try:
        result = asyncio.run(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_terminal_turn",
                lock_scope_id=str(session_id),
            )
        )

        with session_local() as db:
            row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
            assert row.status == INPUT_STATUS_DELIVERED
            assert row.delivery_request_id
        assert result.dispatched is True
        assert result.input_id == input_id
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))


def test_queue_wake_drains_needs_user_phase(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    _stub_dispatch(monkeypatch)

    with session_local() as db:
        session = db.query(AgentSession).filter(AgentSession.id == session_id).one()
        _seed_live_runtime_state(db, session, phase="needs_user")
        row = create_session_input(
            db,
            session_id=session_id,
            text="answer needs user",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-needs-user-gate-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()
        db.commit()

    try:
        result = asyncio.run(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_needs_user",
                lock_scope_id=str(session_id),
            )
        )

        with session_local() as db:
            row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
            assert row.status == INPUT_STATUS_DELIVERED
        assert result.dispatched is True
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))


def test_concurrent_queue_wakes_dispatch_at_most_one_input(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    dispatch_calls = _stub_dispatch(monkeypatch)

    with session_local() as db:
        first = create_session_input(
            db,
            session_id=session_id,
            text="first concurrent",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-concurrent-1",
        )
        second = create_session_input(
            db,
            session_id=session_id,
            text="second concurrent",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-concurrent-2",
        )
        input_ids = [int(first.id), int(second.id)]
        db_bind = db.get_bind()

    async def run_wakes():
        return await asyncio.gather(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_concurrent_1",
                lock_scope_id=str(session_id),
            ),
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_concurrent_2",
                lock_scope_id=str(session_id),
            ),
        )

    try:
        results = asyncio.run(run_wakes())

        with session_local() as db:
            rows = db.query(SessionInput).filter(SessionInput.id.in_(input_ids)).order_by(SessionInput.id.asc()).all()
            statuses = [row.status for row in rows]
            assert statuses.count(INPUT_STATUS_DELIVERED) == 1
            assert statuses.count(INPUT_STATUS_QUEUED) == 1
        assert sum(1 for result in results if result.dispatched) == 1
        assert len(dispatch_calls) == 1
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))


def test_active_attempt_blocks_queue_readiness(tmp_path):
    from zerg.services.session_input_queue import evaluate_session_input_queue_readiness
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        session = db.query(AgentSession).filter(AgentSession.id == session_id).one()
        row = create_session_input(
            db,
            session_id=session_id,
            text="held by active lease",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-active-lease-1",
        )
        db.add(
            SessionInputDeliveryAttempt(
                session_input_id=int(row.id),
                session_id=session_id,
                thread_id=row.thread_id,
                owner_id=user_id,
                request_id="active-attempt-1",
                attempt_number=1,
                status="acquired",
                lease_owner="test",
                lease_expires_at=datetime.now(timezone.utc) + timedelta(minutes=5),
            )
        )
        db.commit()

        readiness = evaluate_session_input_queue_readiness(db, session=session, owner_id=user_id)

    assert readiness.ready is False
    assert readiness.reason == "lease_active"


def test_concurrent_queue_wakes_different_lock_scopes_create_one_attempt(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    dispatch_calls = _stub_dispatch(monkeypatch)

    with session_local() as db:
        first = create_session_input(
            db,
            session_id=session_id,
            text="first durable lease",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-durable-concurrent-1",
        )
        second = create_session_input(
            db,
            session_id=session_id,
            text="second durable lease",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-durable-concurrent-2",
        )
        input_ids = [int(first.id), int(second.id)]
        db_bind = db.get_bind()

    async def run_wakes():
        return await asyncio.gather(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_durable_concurrent_1",
                lock_scope_id=f"scope-a-{uuid4().hex}",
            ),
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_durable_concurrent_2",
                lock_scope_id=f"scope-b-{uuid4().hex}",
            ),
        )

    results = asyncio.run(run_wakes())

    with session_local() as db:
        rows = db.query(SessionInput).filter(SessionInput.id.in_(input_ids)).order_by(SessionInput.id.asc()).all()
        statuses = [row.status for row in rows]
        attempts = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_id == session_id).all()
        assert statuses.count(INPUT_STATUS_DELIVERED) == 1
        assert statuses.count(INPUT_STATUS_QUEUED) == 1
        assert len(attempts) == 1
        assert attempts[0].status == "accepted"
    assert sum(1 for result in results if result.dispatched) == 1
    assert len(dispatch_calls) == 1


def test_expired_attempt_allows_retry(monkeypatch, tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    _stub_dispatch(monkeypatch)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="retry expired lease",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_DELIVERING,
            client_request_id="ios-expired-attempt-1",
            delivery_request_id="expired-attempt",
        )
        expired = SessionInputDeliveryAttempt(
            session_input_id=int(row.id),
            session_id=session_id,
            thread_id=row.thread_id,
            owner_id=user_id,
            request_id="expired-attempt",
            attempt_number=1,
            status="acquired",
            lease_owner="expired",
            lease_expires_at=datetime.now(timezone.utc) - timedelta(seconds=1),
        )
        db.add(expired)
        db.commit()
        input_id = int(row.id)
        db_bind = db.get_bind()

    try:
        result = asyncio.run(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_expired_attempt",
                lock_scope_id=str(session_id),
            )
        )

        with session_local() as db:
            row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
            attempts = (
                db.query(SessionInputDeliveryAttempt)
                .filter(SessionInputDeliveryAttempt.session_input_id == input_id)
                .order_by(SessionInputDeliveryAttempt.id.asc())
                .all()
            )
            assert row.status == INPUT_STATUS_DELIVERED
            assert [attempt.status for attempt in attempts] == ["expired", "accepted"]
        assert result.dispatched is True
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))


def test_expired_steer_attempt_is_not_silently_requeued(tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="stale steer",
            owner_id=user_id,
            intent="steer",
            status=INPUT_STATUS_DELIVERING,
            client_request_id="ios-stale-steer-1",
            delivery_request_id="expired-steer-attempt",
        )
        db.add(
            SessionInputDeliveryAttempt(
                session_input_id=int(row.id),
                session_id=session_id,
                thread_id=row.thread_id,
                owner_id=user_id,
                request_id="expired-steer-attempt",
                attempt_number=1,
                status="acquired",
                lease_owner="expired",
                lease_expires_at=datetime.now(timezone.utc) - timedelta(seconds=1),
            )
        )
        db.commit()
        input_id = int(row.id)
        db_bind = db.get_bind()

    result = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_expired_steer",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        attempt = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_input_id == input_id).one()
        assert row.status == INPUT_STATUS_FAILED
        assert row.last_error == "steer delivery interrupted before accepted attempt"
        assert row.delivery_request_id == "expired-steer-attempt"
        assert attempt.status == "expired"
    assert result.dispatched is False
    assert result.reason == "no_queued_input"


def test_expired_attachment_attempt_is_failed_not_requeued(tmp_path):
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="stale attachment",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_DELIVERING,
            client_request_id="ios-stale-attachment-1",
            delivery_request_id="expired-attachment-attempt",
        )
        db.add(
            SessionInputAttachment(
                session_input_id=int(row.id),
                session_id=session_id,
                mime_type="image/png",
                byte_size=12,
                sha256="a" * 64,
                blob_path="/tmp/missing-attachment.png",
            )
        )
        db.add(
            SessionInputDeliveryAttempt(
                session_input_id=int(row.id),
                session_id=session_id,
                thread_id=row.thread_id,
                owner_id=user_id,
                request_id="expired-attachment-attempt",
                attempt_number=1,
                status="submitted",
                lease_owner="expired",
                lease_expires_at=datetime.now(timezone.utc) - timedelta(seconds=1),
            )
        )
        db.commit()
        input_id = int(row.id)
        db_bind = db.get_bind()

    result = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_expired_attachment",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        attempt = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_input_id == input_id).one()
        assert row.status == INPUT_STATUS_FAILED
        assert row.last_error == "attachment delivery interrupted before accepted attempt"
        assert row.delivery_request_id == "expired-attachment-attempt"
        assert attempt.status == "expired"
    assert result.dispatched is False
    assert result.reason == "no_queued_input"


def test_queue_drain_requeues_transient_machine_control_unavailable(monkeypatch, tmp_path):
    from fastapi.responses import JSONResponse

    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_UNAVAILABLE_ERROR
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_turns import SESSION_TURN_ERROR_SEND_FAILED

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="wait for control reconnect",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-drain-requeue-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()

    async def fake_dispatch(**_kwargs):
        return JSONResponse(
            status_code=424,
            content={
                "accepted": False,
                "error": MANAGED_CONTROL_UNAVAILABLE_ERROR,
                "error_code": SESSION_TURN_ERROR_SEND_FAILED,
            },
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_dispatch)

    result = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_transient_failure",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        assert row.status == INPUT_STATUS_QUEUED
        assert row.delivery_request_id is None
        assert row.last_error == MANAGED_CONTROL_UNAVAILABLE_ERROR
        assert row.attempt_count == 1
        assert row.next_attempt_at is not None
        attempt = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_input_id == input_id).one()
        assert attempt.status == "released"
        assert attempt.error_code == SESSION_TURN_ERROR_SEND_FAILED
    probe = asyncio.run(session_lock_manager.acquire(session_id=str(session_id), holder="probe", ttl_seconds=1))
    assert probe is not None
    asyncio.run(session_lock_manager.release(str(session_id), "probe"))
    assert result.dispatched is False
    assert result.reason == "transient_dispatch_failure"


@pytest.mark.parametrize("error_code", ["turn_active", "runtime_restarting", "control_unavailable"])
def test_queue_drain_requeues_the_shared_precondition_refusals(monkeypatch, tmp_path, error_code):
    """The cold-DB drain requeues the same refusals as the live drain, e.g. a turn that just started."""

    from fastapi.responses import JSONResponse

    from zerg.services.session_input_queue import DRAIN_REQUEUE_CODES
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    assert error_code in DRAIN_REQUEUE_CODES
    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)
    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="arrives at the boundary",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id=f"drain-requeue-{error_code}",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()

    async def fake_dispatch(**_kwargs):
        return JSONResponse(status_code=409, content={"accepted": False, "error": "not yet", "code": error_code})

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_dispatch)
    result = asyncio.run(wake_session_input_queue(db_bind=db_bind, session_id=session_id, reason="test", lock_scope_id=str(session_id)))
    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        assert row.status == INPUT_STATUS_QUEUED
        assert row.next_attempt_at is not None
    assert result.reason == "transient_dispatch_failure"


def test_next_attempt_at_is_respected_after_transient_failure(monkeypatch, tmp_path):
    from fastapi.responses import JSONResponse

    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_UNAVAILABLE_ERROR
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_turns import SESSION_TURN_ERROR_SEND_FAILED

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="respect retry time",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-next-attempt-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()

    async def fake_dispatch(*, lock_scope_id, request_id, **_kwargs):
        await session_lock_manager.release(lock_scope_id, request_id)
        return JSONResponse(
            status_code=424,
            content={
                "accepted": False,
                "error": MANAGED_CONTROL_UNAVAILABLE_ERROR,
                "error_code": SESSION_TURN_ERROR_SEND_FAILED,
            },
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_dispatch)

    first = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_next_attempt_first",
            lock_scope_id=str(session_id),
        )
    )
    second = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_next_attempt_second",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        attempts = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_input_id == input_id).all()
        assert row.status == INPUT_STATUS_QUEUED
        assert row.attempt_count == 1
        assert row.next_attempt_at is not None
        assert len(attempts) == 1
    assert first.reason == "transient_dispatch_failure"
    assert second.reason == "next_attempt_pending"


def test_attempt_count_increments_on_retry(monkeypatch, tmp_path):
    from fastapi.responses import JSONResponse

    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_UNAVAILABLE_ERROR
    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_turns import SESSION_TURN_ERROR_SEND_FAILED

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="retry then succeed",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-retry-count-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()

    async def fake_transient(*, lock_scope_id, request_id, **_kwargs):
        await session_lock_manager.release(lock_scope_id, request_id)
        return JSONResponse(
            status_code=424,
            content={
                "accepted": False,
                "error": MANAGED_CONTROL_UNAVAILABLE_ERROR,
                "error_code": SESSION_TURN_ERROR_SEND_FAILED,
            },
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_transient)
    asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_retry_count_first",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        db.query(SessionInput).filter(SessionInput.id == input_id).update(
            {"next_attempt_at": datetime.now(timezone.utc) - timedelta(seconds=1)},
            synchronize_session=False,
        )
        db.commit()

    async def fake_success(**_kwargs):
        return JSONResponse(
            status_code=200,
            content={
                "accepted": True,
                "session_id": str(session_id),
                "request_id": "retry-success",
            },
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_success)
    try:
        second = asyncio.run(
            wake_session_input_queue(
                db_bind=db_bind,
                session_id=session_id,
                reason="test_retry_count_second",
                lock_scope_id=str(session_id),
            )
        )

        with session_local() as db:
            row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
            attempts = (
                db.query(SessionInputDeliveryAttempt)
                .filter(SessionInputDeliveryAttempt.session_input_id == input_id)
                .order_by(SessionInputDeliveryAttempt.id.asc())
                .all()
            )
            assert row.status == INPUT_STATUS_DELIVERED
            assert row.attempt_count == 2
            assert [attempt.status for attempt in attempts] == ["released", "accepted"]
        assert second.dispatched is True
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))


def test_permanent_dispatch_failure_marks_input_and_attempt_failed(monkeypatch, tmp_path):
    from fastapi.responses import JSONResponse

    from zerg.services.session_input_queue import wake_session_input_queue
    from zerg.services.session_inputs import create_session_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="permanent failure",
            owner_id=user_id,
            intent="follow_up",
            status=INPUT_STATUS_QUEUED,
            client_request_id="ios-permanent-failure-1",
        )
        input_id = int(row.id)
        db_bind = db.get_bind()

    async def fake_permanent(*, lock_scope_id, request_id, **_kwargs):
        await session_lock_manager.release(lock_scope_id, request_id)
        return JSONResponse(
            status_code=424,
            content={
                "accepted": False,
                "error": "session is closed",
                "error_code": "session_closed",
            },
        )

    monkeypatch.setattr("zerg.services.session_chat_impl._dispatch_managed_local_text", fake_permanent)
    result = asyncio.run(
        wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="test_permanent_failure",
            lock_scope_id=str(session_id),
        )
    )

    with session_local() as db:
        row = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        attempt = db.query(SessionInputDeliveryAttempt).filter(SessionInputDeliveryAttempt.session_input_id == input_id).one()
        assert row.status == INPUT_STATUS_FAILED
        assert row.last_error == "session is closed"
        assert attempt.status == "failed"
        assert attempt.error_code == "session_closed"
    assert result.dispatched is False
    assert result.reason == "dispatch_failed"


def test_client_request_id_different_text_conflicts(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-conflict@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    first = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "original", "intent": "follow_up", "client_request_id": "live-conflict-1"},
        cookies=cookies,
    )
    second = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "edited", "intent": "follow_up", "client_request_id": "live-conflict-1"},
        cookies=cookies,
    )

    assert first.status_code == 200, first.text
    assert second.status_code == 409, second.text
    assert second.json()["detail"]["error_code"] == "input_conflict"
    detail = second.json()["detail"]
    assert detail["disposition"] == "accepted"
    assert detail["client_request_id"] == "live-conflict-1"
    assert detail["live_input_id"] == first.json()["live_input_id"]
    receipt = _live_catalog_receipt(
        live_catalog,
        owner_id=owner_id,
        session_id=session_id,
        client_request_id="live-conflict-1",
    )
    assert receipt["text"] == "original"


def test_retry_failed_input_rejects_terminal_rows(tmp_path):
    from zerg.services.session_inputs import retry_failed_input

    session_local = _make_db(tmp_path)
    session_id, user_id = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="already sent",
            owner_id=user_id,
            intent="auto",
            status=INPUT_STATUS_DELIVERED,
            client_request_id="ios-delivered-1",
            delivery_request_id="old-delivery",
        )
        input_id = int(row.id)

        retried = retry_failed_input(
            db,
            input_id,
            intent="auto",
            status=INPUT_STATUS_DELIVERING,
            delivery_request_id="new-delivery",
        )

        db.expire_all()
        refreshed = db.query(SessionInput).filter(SessionInput.id == input_id).one()
        assert retried is None
        assert refreshed.status == INPUT_STATUS_DELIVERED
        assert refreshed.client_request_id == "ios-delivered-1"
        assert refreshed.delivery_request_id == "old-delivery"


def test_intent_auto_locked_queues_the_live_receipt(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-auto-locked@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    # A control channel that would happily accept a send, so "nothing was
    # dispatched" below is a fact about the held lock, not about the machine.
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    # Pre-acquire the lock on the session scope.
    lock_scope_id = str(session_id)
    acquired = asyncio.run(session_lock_manager.acquire(session_id=lock_scope_id, holder="other", ttl_seconds=60))
    assert acquired

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "send if free", "intent": "auto", "client_request_id": "live-auto-locked-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "queued"
        assert body["intent"] == "auto"
        assert len(body["queued"]) == 1
        assert websocket.sent == []

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="live-auto-locked-1",
        )
        assert receipt["status"] == INPUT_STATUS_QUEUED
        assert receipt["intent"] == "auto"
    finally:
        asyncio.run(session_lock_manager.release(lock_scope_id, "other"))
        asyncio.run(_clear_machine_control_registry())


def test_antigravity_steer_intent_routes_to_the_hook_inbox_command(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-agy-steer@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="antigravity",
        device_id="antigravity-machine-control",
        activity_kind="running",
    )
    websocket = asyncio.run(
        _register_fake_machine_control(
            owner_id=owner_id,
            supports=["antigravity.send", "antigravity.steer"],
            device_id="antigravity-machine-control",
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "mid-turn change", "intent": "steer", "client_request_id": "agy-steer-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert len(websocket.sent) == 1
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.steer_text"
        assert frame["payload"]["provider"] == "antigravity"
        assert frame["payload"]["text"] == "mid-turn change"
        assert frame["payload"]["intent"] == "steer"
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="agy-steer-1",
        )
        assert receipt["status"] == INPUT_STATUS_DELIVERED
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_antigravity_steer_is_refused_when_the_machine_does_not_advertise_it(live_catalog, live_catalog_client):  # noqa: F811
    """Per-session grant gating stays: a machine without `antigravity.steer` gets nothing."""
    email = "live-agy-steer-gate@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="antigravity",
        device_id="antigravity-machine-control",
        activity_kind="running",
    )
    websocket = asyncio.run(
        _register_fake_machine_control(
            owner_id=owner_id,
            supports=["antigravity.send"],
            device_id="antigravity-machine-control",
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "mid-turn change", "intent": "steer", "client_request_id": "agy-steer-2"},
            cookies=cookies,
        )
        assert resp.status_code == 409, resp.text
        assert websocket.sent == []
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_intent_steer_acks_from_live_receipt_without_archive_row(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-steer@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    # A steer only exists inside a running turn: an idle session must be
    # refused rather than silently upgraded to a new turn.
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")
    # Steer routes on the steer capability alone; the send capability is not
    # advertised here so a steer that silently fell back to send would fail.
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.steer"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "redirect hot", "intent": "steer", "client_request_id": "live-steer-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent"
        assert body["intent"] == "steer"
        assert body["input_id"] is None
        assert body["live_input_id"]

        assert len(websocket.sent) == 1
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.steer_text"
        assert frame["payload"]["text"] == "redirect hot"
        assert frame["payload"]["intent"] == "steer"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="live-steer-1",
        )
        assert receipt["id"] == body["live_input_id"]
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["intent"] == "steer"
        assert receipt["client_request_id"] == "live-steer-1"
        # A steer is delivered straight from the catalog receipt; no archive
        # projection is enqueued for it.
        assert receipt["archive_session_input_id"] is None
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_codex_steer_intent_routes_through_machine_control(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-codex-steer@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="codex",
        device_id="codex-machine-control",
        activity_kind="running",
    )
    websocket = asyncio.run(
        _register_fake_machine_control(
            owner_id=owner_id,
            supports=["codex.steer"],
            device_id="codex-machine-control",
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "steer through codex bridge", "intent": "steer", "client_request_id": "codex-steer-1"},
            cookies=cookies,
        )

        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent"
        assert body["intent"] == "steer"
        assert len(websocket.sent) == 1
        frame = websocket.sent[0]
        assert frame["command_type"] == "session.steer_text"
        assert frame["session_id"] == session_id
        assert str(frame["command_id"]).startswith(f"managed-control:{session_id}:session.steer_text:")
        assert frame["payload"]["provider"] == "codex"
        assert frame["payload"]["text"] == "steer through codex bridge"
        assert frame["payload"]["intent"] == "steer"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="codex-steer-1",
        )
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["intent"] == "steer"
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_intent_steer_turn_ended_returns_structured_409(live_catalog, live_catalog_client):  # noqa: F811
    """A steer that lost the turn race is a typed 409, and the receipt keeps the loss."""

    email = "live-turn-ended@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    # The session still looks mid-turn to the projection; the engine answers
    # the steer command the way it answers one whose turn ended in the race.
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="codex",
        device_id="codex-machine-control",
        activity_kind="running",
    )
    websocket = _TurnEndedMachineWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id="codex-machine-control",
            machine_name="codex-machine-control",
            engine_build="test-engine",
            supports=["codex.steer"],
            websocket=websocket,
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "too late", "intent": "steer", "client_request_id": "codex-turn-ended-1"},
            cookies=cookies,
        )
        assert resp.status_code == 409, resp.text
        detail = resp.json()["detail"]
        assert detail["error_code"] == "turn_ended"
        assert detail["disposition"] == "accepted"
        assert detail["delivery_status"] == INPUT_STATUS_FAILED
        assert detail["client_request_id"] == "codex-turn-ended-1"
        # The receipt persists as failed for audit — no silent recovery.
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="codex-turn-ended-1",
        )
        assert receipt["status"] == INPUT_STATUS_FAILED
        assert "turn_ended" in str(receipt["error_json"])
        assert detail["live_input_id"] == receipt["id"]
        replay = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "too late", "intent": "steer", "client_request_id": "codex-turn-ended-1"},
            cookies=cookies,
        )
        assert replay.status_code == 409, replay.text
        replay_detail = replay.json()["detail"]
        assert replay_detail["disposition"] == "accepted"
        assert replay_detail["delivery_status"] == INPUT_STATUS_FAILED
        assert replay_detail["client_request_id"] == "codex-turn-ended-1"
        assert replay_detail["live_input_id"] == receipt["id"]
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_intent_steer_held_off_by_terminal_typing_answers_with_its_code(live_catalog, live_catalog_client):  # noqa: F811
    """An explicit steer the launcher refused because someone is typing in the
    terminal fails with the adapter's code, not its sentence, as the code."""

    email = "live-steer-typing@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="codex",
        device_id="codex-machine-control",
        activity_kind="running",
    )
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id="codex-machine-control",
            machine_name="codex-machine-control",
            engine_build="test-engine",
            supports=["codex.steer"],
            websocket=_TypingInTerminalMachineWebSocket(),
        )
    )
    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "while typing", "intent": "steer", "client_request_id": "steer-typing-1"},
            cookies=cookies,
        )
        assert resp.status_code == 409, resp.text
        assert resp.json()["detail"]["error_code"] == "input_not_claimed"
    finally:
        asyncio.run(_clear_machine_control_registry())


def _report_idle_activity(live: LiveCatalog, *, owner_id: int, session_id: str, device_id: str) -> None:
    """Re-apply one heartbeat whose activity fact reports the target at rest."""

    later = datetime.now(timezone.utc).replace(microsecond=0) + timedelta(seconds=30)
    live.rpc(
        "machine.heartbeat.apply.v2",
        {
            "heartbeat": _machine_heartbeat(device_id=device_id, now=later, raw_json=None),
            "machine_evidence": _machine_evidence(
                provider="omp",
                session_id=session_id,
                run_id=_live_run_id(live, session_id),
                now=later,
                activity_seq=2,
            ),
            "managed_leases": [
                {
                    "session_id": session_id,
                    "provider": "omp",
                    "machine_id": device_id,
                    "sequence": 2,
                    "state": "attached",
                    "bridge_status": "ready",
                    "thread_subscription_status": "subscribed",
                    "observed_at": later.isoformat(),
                    "lease_ttl_ms": 300_000,
                }
            ],
            "managed_leases_present": True,
            "owner_id": owner_id,
        },
    )


def _live_run_id(live: LiveCatalog, session_id: str) -> str:
    from zerg.catalogd.schema import initialize_catalog_schema  # noqa: F401

    snapshot = live.rpc("session.read.v2", {"session_id": session_id})
    return str(snapshot["facts"]["latest_run"]["id"])


def test_mid_turn_send_parks_durably_instead_of_provider_queue(live_catalog, live_catalog_client):  # noqa: F811
    """A SEND to a session that is already running a turn is not dispatched.

    The provider answers a mid-turn send from a queue it holds in memory, so a
    receipt marked delivered for it describes an acknowledgement, not a
    delivery: the text dies with the provider and the model never sees it. The
    durable receipt is the only honest destination, and the turn-boundary drain
    owns it from there.
    """

    email = "live-omp-midturn@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="omp",
        device_id="omp-machine-control",
        activity_kind="running",
    )
    websocket = asyncio.run(
        _register_fake_machine_control(
            owner_id=owner_id,
            supports=["omp.send"],
            device_id="omp-machine-control",
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "land it", "intent": "follow_up", "client_request_id": "omp-midturn-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        assert websocket.sent == [], "a mid-turn send must not reach the provider's volatile queue"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="omp-midturn-1",
        )
        assert receipt["status"] == INPUT_STATUS_QUEUED
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_mid_turn_auto_steers_the_running_turn(live_catalog, live_catalog_client):  # noqa: F811
    """`auto` is "now": a running turn takes it as a steer, decided on arrival.

    2026-11-29: the phone held stale state on a weak signal, sent `auto`, and the
    server parked it behind a running Antigravity turn. The client never picks
    the semantic; the server's observation of the turn does.
    """

    email = "live-auto-midturn@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")
    websocket = asyncio.run(
        _register_fake_machine_control(owner_id=owner_id, supports=["claude.send", "claude.steer"], device_id=LIVE_CATALOG_DEVICE_ID)
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "run this", "intent": "auto", "client_request_id": "auto-midturn-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent"
        assert body["intent"] == "steer", "the response names the semantic that was applied"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.steer_text"]

        receipt = _live_catalog_receipt(live_catalog, owner_id=owner_id, session_id=session_id, client_request_id="auto-midturn-1")
        assert receipt["status"] == INPUT_STATUS_DELIVERED
        assert receipt["intent"] == "steer"

        replay = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "run this", "intent": "auto", "client_request_id": "auto-midturn-1"},
            cookies=cookies,
        )
        assert replay.status_code == 200, replay.text
        assert replay.json()["live_input_id"] == body["live_input_id"]
        assert len(websocket.sent) == 1, "a replay of `auto` is the same operation, not a second steer"
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_mid_turn_auto_whose_steer_is_refused_waits_for_the_boundary(live_catalog, live_catalog_client):  # noqa: F811
    """The running turn refused the steer (someone is typing in the terminal): `auto`
    queues for the boundary, it never fails. A turn_ended refusal starts the next turn
    instead (``test_auto_whose_steer_met_a_finished_turn_starts_the_next_turn_at_once``)."""

    email = "live-auto-steer-refused@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="codex",
        device_id="codex-machine-control",
        activity_kind="running",
    )
    websocket = _TypingInTerminalMachineWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id="codex-machine-control",
            machine_name="codex-machine-control",
            engine_build="test-engine",
            supports=["codex.steer"],
            websocket=websocket,
        )
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "while typing", "intent": "auto", "client_request_id": "codex-auto-steer-refused-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.steer_text"]
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="codex-auto-steer-refused-1",
        )
        assert receipt["status"] == INPUT_STATUS_QUEUED
    finally:
        asyncio.run(_clear_machine_control_registry())


class _ClaudeTurnEndedSteerMachineWebSocket:
    """Fake Machine Agent with the engine's exact answers from the 2026-12-03 prove run.

    A steer that lands after Claude finished its turn is refused with
    ``turn_ended`` (``ok: false``); a send starts a turn and succeeds.
    """

    def __init__(self):
        self.sent: list[dict[str, object]] = []

    async def send_json(self, message):
        self.sent.append(message)
        if message["command_type"] == "session.steer_text":
            result = {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": False,
                "error": {"code": "turn_ended", "message": "Claude has no active turn to steer"},
            }
        else:
            result = {
                "type": "command_result",
                "command_id": message["command_id"],
                "ok": True,
                "result": {"exit_code": 0, "stdout": "", "stderr": "", "owner_input_turn_started": True},
            }
        await get_machine_control_channel_registry().complete_command(result)


def _register_claude_turn_ended_machine(owner_id: int) -> _ClaudeTurnEndedSteerMachineWebSocket:
    websocket = _ClaudeTurnEndedSteerMachineWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=LIVE_CATALOG_DEVICE_ID,
            machine_name=LIVE_CATALOG_DEVICE_ID,
            engine_build="test-engine",
            supports=["claude.send", "claude.steer"],
            websocket=websocket,
        )
    )
    return websocket


def test_auto_whose_steer_met_a_finished_turn_starts_the_next_turn_at_once(
    live_catalog,
    live_catalog_client,  # noqa: F811
):
    """2026-12-03 prove run (claude/helm:repeat_message): a second Send arrived as the
    first turn ended. The served state still read the turn as running, so the send was
    routed as a steer; Claude answered ``turn_ended``; the receipt was parked ``queued``
    and stayed there until the session was killed two minutes later. The drain and the
    previous send's turn-start lock both wait on that same served state.

    The engine's ``turn_ended`` is the boundary: `auto` starts the next turn with the
    message right away, as a send, exactly once, without the user doing anything.
    """

    from zerg.services.session_kernel_projection import session_lock_scope_id

    email = "live-auto-turn-ended-send@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    # Served state: a turn is running, and it does not catch up during the test.
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")
    websocket = _register_claude_turn_ended_machine(owner_id)
    # The previous send's watcher still holds the turn-start lock for the turn that ended.
    lock_scope_id = session_lock_scope_id(session_id)
    assert asyncio.run(session_lock_manager.acquire(session_id=lock_scope_id, holder="previous-send", ttl_seconds=300))

    try:
        request = {"text": "same words", "intent": "auto", "client_request_id": "claude-auto-turn-ended-1"}
        resp = live_catalog_client.post(f"/sessions/{session_id}/input", json=request, cookies=cookies)
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["outcome"] == "sent", body
        assert body["intent"] == "auto", "the response names what was applied: a send, not a steer"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.steer_text", "session.send_text"]
        assert websocket.sent[1]["payload"]["text"] == "same words"

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="claude-auto-turn-ended-1",
        )
        assert receipt["id"] == body["live_input_id"]
        assert receipt["status"] == INPUT_STATUS_DELIVERED

        replay = live_catalog_client.post(f"/sessions/{session_id}/input", json=request, cookies=cookies)
        assert replay.status_code == 200, replay.text
        assert replay.json()["live_input_id"] == body["live_input_id"]
        assert len(websocket.sent) == 2, "exactly once: a replay is the same operation"
    finally:
        asyncio.run(session_lock_manager.release(lock_scope_id))
        asyncio.run(_clear_machine_control_registry())


def test_auto_whose_steer_met_a_finished_turn_still_waits_behind_an_older_queued_message(
    live_catalog,
    live_catalog_client,  # noqa: F811
):
    """Turn starts stay in order: with an older message queued, the refused `auto`
    send waits for the drain behind it instead of overtaking it."""

    from zerg.services.session_kernel_projection import session_lock_scope_id

    email = "live-auto-turn-ended-order@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")
    websocket = _register_claude_turn_ended_machine(owner_id)

    try:
        older = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "first", "intent": "follow_up", "client_request_id": "claude-turn-ended-older"},
            cookies=cookies,
        )
        assert older.status_code == 200, older.text
        assert older.json()["outcome"] == "queued"

        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "second", "intent": "auto", "client_request_id": "claude-turn-ended-newer"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.steer_text"]
        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="claude-turn-ended-newer",
        )
        assert receipt["status"] == INPUT_STATUS_QUEUED
    finally:
        asyncio.run(session_lock_manager.release(session_lock_scope_id(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_mid_turn_auto_slash_command_still_waits_for_idle(live_catalog, live_catalog_client):  # noqa: F811
    """A slash command never enters a running turn, so `auto` parks it."""

    email = "live-auto-slash@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")
    websocket = asyncio.run(
        _register_fake_machine_control(owner_id=owner_id, supports=["claude.send", "claude.steer"], device_id=LIVE_CATALOG_DEVICE_ID)
    )

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "/compact", "intent": "auto", "client_request_id": "auto-slash-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        assert websocket.sent == []
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_send_to_an_idle_helm_session_whose_idle_observation_lapsed_starts_a_turn_at_once(
    live_catalog,
    live_catalog_client,  # noqa: F811
):
    """Case 2 of the 2026-10-01 phone report: "Stop it all" to an idle Claude session.

    The turn finished minutes earlier and the hook provider said nothing since, so
    the idle observation's own lease had lapsed while the control lease was live.
    The headline read "Idle"; the router read `unknown`, parked the message and
    the composer promised a turn boundary that never came (it was delivered when
    something unrelated happened to refresh the session). An idle session must
    start the turn now.
    """

    email = "live-lapsed-idle@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_age=timedelta(minutes=10))
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        observed = live_catalog.rpc("session.input.activity.read.v2", {"owner_id": owner_id, "session_id": session_id})
        assert observed["activity_state"] == "quiescent", observed

        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "Stop it all. I\u2019m going to sleep.", "intent": "auto", "client_request_id": "ios-lapsed-idle-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "sent"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.send_text"]

        receipt = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="ios-lapsed-idle-1",
        )
        assert receipt["status"] == INPUT_STATUS_DELIVERED
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_send_to_a_helm_session_whose_running_observation_lapsed_still_parks(live_catalog, live_catalog_client):  # noqa: F811
    """The same silence after a *running* phase is not a turn boundary.

    This provider advertises no steer, so `auto` waits for the boundary.
    """

    email = "live-lapsed-running@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        activity_kind="running",
        activity_age=timedelta(minutes=10),
    )
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "run this", "intent": "auto", "client_request_id": "auto-lapsed-running-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        assert websocket.sent == []
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_send_does_not_overtake_an_older_parked_receipt(live_catalog, live_catalog_client):  # noqa: F811
    """A direct dispatch is refused while an older SEND is still queued.

    SEND is ordered. Parking a message behind a running turn and then letting
    the next message use the provider's direct path once the target looks free
    would deliver them in the wrong order, which is what makes a peer reason
    about state it no longer has.
    """

    email = "live-order@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="omp",
        device_id="omp-order-control",
        activity_kind="running",
    )
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["omp.send"], device_id="omp-order-control"))

    try:
        first = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "first", "intent": "follow_up", "client_request_id": "order-1"},
            cookies=cookies,
        )
        assert first.status_code == 200, first.text
        assert first.json()["outcome"] == "queued"

        # The turn ends; the target now looks free, but the first message has
        # not been drained yet.
        _report_idle_activity(live_catalog, owner_id=owner_id, session_id=session_id, device_id="omp-order-control")
        observed = live_catalog.rpc(
            "session.input.activity.read.v2",
            {"owner_id": owner_id, "session_id": session_id},
        )
        assert observed["activity_state"] == "quiescent", observed

        second = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "second", "intent": "follow_up", "client_request_id": "order-2"},
            cookies=cookies,
        )
        assert second.status_code == 200, second.text
        assert second.json()["outcome"] == "queued"
        assert websocket.sent == [], "a newer SEND must not overtake an older queued receipt"
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_idle_omp_send_still_reaches_the_provider_directly(live_catalog, live_catalog_client):  # noqa: F811
    """A target at a turn boundary keeps the provider's prompt send path."""

    email = "live-omp-idle@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, provider="omp", device_id="omp-idle-control")
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["omp.send"], device_id="omp-idle-control"))

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "start work", "intent": "follow_up", "client_request_id": "omp-idle-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "sent"
        assert [frame["command_type"] for frame in websocket.sent] == ["session.send_text"]
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_steer_intent_requires_an_active_turn(live_catalog, live_catalog_client):  # noqa: F811
    """Steering is entering a running turn; an idle target must not become one."""

    email = "live-steer-idle@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    websocket = asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.steer"], device_id=LIVE_CATALOG_DEVICE_ID))

    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "redirect", "intent": "steer", "client_request_id": "steer-idle-1"},
            cookies=cookies,
        )
        assert resp.status_code == 409, resp.text
        detail = resp.json()["detail"]
        assert detail["error_code"] == "steer_requires_active_turn"
        # The caller is told how to get the message there instead of the
        # server guessing on its behalf.
        assert detail["retry_with_intent"] == "follow_up"
        assert websocket.sent == []
        rejected = live_catalog.rpc(
            "session.input.receipt.read.v2",
            {"owner_id": owner_id, "session_id": session_id, "client_request_id": "steer-idle-1"},
        )
        assert rejected["found"] is False
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_input_activity_read_reports_the_drain_predicate(live_catalog):  # noqa: F811
    """catalogd is the one authority on whether a turn is running."""

    owner_id = live_catalog.create_user("live-activity-read@test.local")
    idle_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    busy_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running", device_id="busy-control")
    other_owner_id = live_catalog.create_user("live-activity-other@test.local")

    def activity(session_id: str, requester_id: int) -> dict:
        return live_catalog.rpc(
            "session.input.activity.read.v2",
            {"owner_id": requester_id, "session_id": session_id},
        )

    assert activity(idle_id, owner_id)["activity_state"] == "quiescent"
    assert activity(busy_id, owner_id)["activity_state"] == "executing"
    assert activity(idle_id, other_owner_id)["found"] is False


def test_capability_includes_can_follow_up():
    from tests_lite._capability_test_helper import build_session_capabilities

    session = SimpleNamespace(
        execution_home="managed_local",
        managed_transport="claude_channel_bridge",
        continuation_kind=None,
        origin_label=None,
        environment=None,
    )
    caps = build_session_capabilities(session)
    assert caps.live_control_available is True
    assert caps.can_follow_up is True

    imported = SimpleNamespace(
        execution_home="unmanaged_local",
        managed_transport=None,
        continuation_kind=None,
        origin_label=None,
        environment=None,
    )
    caps2 = build_session_capabilities(imported)
    assert caps2.live_control_available is False
    assert caps2.can_follow_up is False


def test_parked_send_persists_under_the_ordering_lock(live_catalog, live_catalog_client):  # noqa: F811
    """The receipt is durable before the lock is given up.

    Releasing first would open a window where a newer SEND acquires the lock,
    finds no older queued receipt, and dispatches ahead of this one.
    """

    import zerg.routers.session_chat as router_module

    email = "live-park-order@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id, activity_kind="running")

    observed: dict[str, bool] = {}
    original = router_module._record_live_input_receipt_for_body

    async def spy(**kwargs):
        observed["locked_while_persisting"] = await session_lock_manager.is_locked(str(session_id))
        return await original(**kwargs)

    with patch.object(router_module, "_record_live_input_receipt_for_body", spy):
        queued = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "park behind the turn", "intent": "follow_up", "client_request_id": "park-order-1"},
            cookies=cookies,
        )

    assert queued.status_code == 200, queued.text
    assert queued.json()["outcome"] == "queued"
    assert observed["locked_while_persisting"] is True
    assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False


def test_queue_cap_rejection_does_not_hold_the_ordering_lock(live_catalog, live_catalog_client):  # noqa: F811
    """A rejected SEND must not leave the queue unable to drain."""

    from zerg.services.session_inputs import MAX_QUEUED_PER_SESSION

    email = "live-cap-lock@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    for index in range(MAX_QUEUED_PER_SESSION):
        queued = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": f"msg {index}", "intent": "follow_up", "client_request_id": f"cap-lock-{index}"},
            cookies=cookies,
        )
        assert queued.status_code == 200, queued.text

    over = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "one too many", "intent": "follow_up", "client_request_id": "cap-lock-over"},
        cookies=cookies,
    )

    assert over.status_code == 409, over.text
    assert over.json()["detail"]["error_code"] == "input_queue_full"
    assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False


def test_queue_cap_rejects_over_limit(live_catalog, live_catalog_client):  # noqa: F811
    from zerg.services.session_inputs import MAX_QUEUED_PER_SESSION

    email = "live-cap@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    for index in range(MAX_QUEUED_PER_SESSION):
        queued = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": f"msg {index}", "intent": "follow_up", "client_request_id": f"live-cap-{index}"},
            cookies=cookies,
        )
        assert queued.status_code == 200, queued.text
    over = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "one too many", "intent": "follow_up", "client_request_id": "live-cap-over"},
        cookies=cookies,
    )
    assert over.status_code == 409, over.text


def test_inputs_etag_returns_304_when_unchanged(live_catalog, live_catalog_client):  # noqa: F811
    email = "live-etag@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    # Seed one queued receipt so the list is non-trivial.
    queued = live_catalog_client.post(
        f"/sessions/{session_id}/input",
        json={"text": "etag test", "intent": "follow_up", "client_request_id": "live-etag-1"},
        cookies=cookies,
    )
    assert queued.status_code == 200, queued.text

    # First list call: full response + ETag header.
    first = live_catalog_client.get(f"/sessions/{session_id}/inputs", cookies=cookies)
    assert first.status_code == 200
    etag = first.headers.get("etag")
    assert etag, "expected ETag header on /inputs response"

    # Second call with If-None-Match presents the same etag → 304.
    second = live_catalog_client.get(
        f"/sessions/{session_id}/inputs",
        headers={"If-None-Match": etag},
        cookies=cookies,
    )
    assert second.status_code == 304, second.text
    assert second.headers.get("etag") == etag

    # Mutating state (cancel) invalidates the ETag.
    cancel = live_catalog_client.delete(
        f"/sessions/{session_id}/inputs/live/{queued.json()['live_input_id']}",
        cookies=cookies,
    )
    assert cancel.status_code == 200, cancel.text

    third = live_catalog_client.get(
        f"/sessions/{session_id}/inputs",
        headers={"If-None-Match": etag},
        cookies=cookies,
    )
    assert third.status_code == 200, "cancel should bust the ETag"
    assert third.headers.get("etag") != etag


@pytest.mark.asyncio
async def test_console_turn_state_change_invalidates_input_list_etag(monkeypatch):
    from starlette.responses import Response

    import zerg.routers.session_chat as route

    turn_state = "active"
    turn_fresh = True
    durable_event_id = None
    attachments = []
    source_session = SimpleNamespace(id="session-etag-console")

    monkeypatch.setattr(
        route,
        "_load_session_for_continuation",
        lambda *_args, **_kwargs: source_session,
    )

    async def summaries(session_id):
        assert session_id == source_session.id
        return [
            route.QueuedInputSummary(
                id=None,
                live_input_id="receipt-etag-console",
                client_request_id="console-etag-1",
                durable_event_id=durable_event_id,
                text="active image turn",
                intent="auto",
                status="delivered",
                disposition="accepted",
                delivery_status="delivered",
                attachments=attachments,
                turn=route.ConsoleTurnReceiptResponse(
                    turn_id="turn-etag-1",
                    receipt_id="receipt-etag-console",
                    run_id="run-etag-1",
                    state=turn_state,
                    is_fresh=turn_fresh,
                ),
            )
        ], 0

    monkeypatch.setattr(route, "_catalog_recent_input_summaries", summaries)

    first_response = Response()
    first_rows = await route.list_session_inputs_endpoint(
        session_id=source_session.id,
        request=SimpleNamespace(headers={}),
        response=first_response,
        client_request_id=None,
        db=None,
        current_user=SimpleNamespace(id=7),
    )
    assert len(first_rows) == 1
    first_etag = first_response.headers["ETag"]
    turn_fresh = False
    stale_response = Response()
    stale_rows = await route.list_session_inputs_endpoint(
        session_id=source_session.id,
        request=SimpleNamespace(headers={"If-None-Match": first_etag}),
        response=stale_response,
        client_request_id=None,
        db=None,
        current_user=SimpleNamespace(id=7),
    )
    assert stale_rows[0].turn.state == "active"
    assert stale_rows[0].turn.is_fresh is False
    assert stale_response.headers["ETag"] != first_etag
    stale_etag = stale_response.headers["ETag"]

    turn_state = "completed"
    turn_fresh = True
    completed_response = Response()
    completed_rows = await route.list_session_inputs_endpoint(
        session_id=source_session.id,
        request=SimpleNamespace(headers={"If-None-Match": stale_etag}),
        response=completed_response,
        client_request_id=None,
        db=None,
        current_user=SimpleNamespace(id=7),
    )
    assert len(completed_rows) == 1
    assert completed_rows[0].turn.state == "completed"
    assert completed_response.headers["ETag"] != first_etag
    completed_etag = completed_response.headers["ETag"]
    durable_event_id = "event-44"
    linked_response = Response()
    linked_rows = await route.list_session_inputs_endpoint(
        session_id=source_session.id,
        request=SimpleNamespace(headers={"If-None-Match": completed_etag}),
        response=linked_response,
        client_request_id=None,
        db=None,
        current_user=SimpleNamespace(id=7),
    )
    assert linked_rows[0].durable_event_id == "event-44"
    assert linked_response.headers["ETag"] != completed_etag
    linked_etag = linked_response.headers["ETag"]
    attachments.append(
        route.SessionInputAttachmentSummary(
            filename="reference.png",
            mime_type="image/png",
            byte_size=123,
        )
    )
    attachment_response = Response()
    attachment_rows = await route.list_session_inputs_endpoint(
        session_id=source_session.id,
        request=SimpleNamespace(headers={"If-None-Match": linked_etag}),
        response=attachment_response,
        client_request_id=None,
        db=None,
        current_user=SimpleNamespace(id=7),
    )
    assert attachment_rows[0].attachments == attachments
    assert attachment_response.headers["ETag"] != linked_etag


def test_startup_reconciliation_fails_stuck_steer_rows_instead_of_requeuing(tmp_path):
    from datetime import timedelta

    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_inputs import requeue_stuck_delivering

    session_local = _make_db(tmp_path)
    session_id, _ = _seed_live_session(session_local)

    with session_local() as db:
        steer_row = create_session_input(
            db,
            session_id=session_id,
            text="redirect now",
            intent="steer",
            status="delivering",
            client_request_id="crash-steer",
            delivery_request_id="crash-steer-delivery",
        )
        steer_row.updated_at = datetime.now(timezone.utc) - timedelta(seconds=300)
        auto_row = create_session_input(
            db,
            session_id=session_id,
            text="retryable",
            intent="auto",
            status="delivering",
            client_request_id="crash-auto",
            delivery_request_id="crash-auto-delivery",
        )
        auto_row.updated_at = datetime.now(timezone.utc) - timedelta(seconds=300)
        db.commit()

        requeued = requeue_stuck_delivering(db)
        # Only the auto row requeues; the steer row is failed so we do not
        # silently turn a corrective intent into a queued message.
        assert requeued == 1
        db.expire_all()
        steer_refreshed = db.query(SessionInput).filter(SessionInput.id == steer_row.id).one()
        auto_refreshed = db.query(SessionInput).filter(SessionInput.id == auto_row.id).one()
        assert steer_refreshed.status == INPUT_STATUS_FAILED
        assert steer_refreshed.last_error == "steer interrupted by restart"
        assert steer_refreshed.delivery_request_id == "crash-steer-delivery"
        assert auto_refreshed.status == INPUT_STATUS_QUEUED
        assert auto_refreshed.client_request_id == "crash-auto"
        assert auto_refreshed.delivery_request_id is None


def test_startup_reconciliation_rewinds_stuck_delivering(tmp_path):
    from datetime import timedelta

    from zerg.services.session_inputs import create_session_input
    from zerg.services.session_inputs import requeue_stuck_delivering

    session_local = _make_db(tmp_path)
    session_id, _ = _seed_live_session(session_local)

    with session_local() as db:
        row = create_session_input(
            db,
            session_id=session_id,
            text="stuck",
            intent="auto",
            status="delivering",
            client_request_id="old",
            delivery_request_id="old-delivery",
        )
        row.updated_at = datetime.now(timezone.utc) - timedelta(seconds=300)
        db.commit()
        requeued = requeue_stuck_delivering(db)
        assert requeued == 1
        db.expire_all()
        refreshed = db.query(SessionInput).filter(SessionInput.id == row.id).one()
        assert refreshed.status == INPUT_STATUS_QUEUED
        assert refreshed.client_request_id == "old"
        assert refreshed.delivery_request_id is None


def test_startup_reconciliation_returns_queued_sessions_for_boot_drain_idempotently(tmp_path):
    from zerg.services.session_inputs import reconcile_startup_session_inputs

    session_local = _make_db(tmp_path)
    queued_session_id, _ = _seed_live_session(session_local)
    retry_session_id, _ = _seed_live_session(session_local)
    steer_session_id, _ = _seed_live_session(session_local)
    delivered_session_id, _ = _seed_live_session(session_local)
    stale_at = datetime.now(timezone.utc) - timedelta(seconds=300)

    with session_local() as db:
        create_session_input(
            db,
            session_id=queued_session_id,
            text="already queued",
            intent="follow_up",
            status="queued",
            client_request_id="boot-queued",
        )
        retry_row = create_session_input(
            db,
            session_id=retry_session_id,
            text="retry at boot",
            intent="auto",
            status="delivering",
            client_request_id="boot-auto",
            delivery_request_id="boot-auto-delivery",
        )
        steer_row = create_session_input(
            db,
            session_id=steer_session_id,
            text="too late to steer",
            intent="steer",
            status="delivering",
            client_request_id="boot-steer",
            delivery_request_id="boot-steer-delivery",
        )
        create_session_input(
            db,
            session_id=delivered_session_id,
            text="already delivered",
            intent="auto",
            status="delivered",
            client_request_id="boot-delivered",
        )
        retry_row.updated_at = stale_at
        steer_row.updated_at = stale_at
        db.commit()

        first_boot = reconcile_startup_session_inputs(db)
        second_boot = reconcile_startup_session_inputs(db)

        expected = {str(queued_session_id), str(retry_session_id)}
        assert {str(session_id) for session_id in first_boot} == expected
        assert {str(session_id) for session_id in second_boot} == expected

        db.expire_all()
        retry_refreshed = db.query(SessionInput).filter(SessionInput.id == retry_row.id).one()
        steer_refreshed = db.query(SessionInput).filter(SessionInput.id == steer_row.id).one()
        assert retry_refreshed.status == INPUT_STATUS_QUEUED
        assert retry_refreshed.delivery_request_id is None
        assert steer_refreshed.status == INPUT_STATUS_FAILED
        assert steer_refreshed.last_error == "steer interrupted by restart"


def test_idle_send_parks_when_the_control_channel_drops_at_dispatch(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    """A channel that drops between the capability check and the dispatch makes
    the send late, never lost: the receipt parks for the drain."""

    from fastapi.responses import JSONResponse

    import zerg.routers.session_chat as route
    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_UNAVAILABLE_ERROR

    email = "live-idle-channel-drop@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    async def channel_dropped(**_kwargs):
        return JSONResponse(status_code=409, content={"error": MANAGED_CONTROL_UNAVAILABLE_ERROR})

    monkeypatch.setattr(route, "_build_managed_local_chat_response", channel_dropped)
    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "hello while reconnecting", "intent": "auto", "client_request_id": "idle-drop-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["outcome"] == "queued"
        receipt = live_catalog_client.get(
            f"/sessions/{session_id}/inputs",
            params={"client_request_id": "idle-drop-1"},
            cookies=cookies,
        ).json()
        assert receipt and receipt[0]["status"] == "queued", receipt
    finally:
        asyncio.run(_clear_machine_control_registry())


def test_input_custody_timeout_budget_hierarchy():
    """Engine claim wait, RPC timeout, HTTP route wait, ASGI middleware, and stale sweeper must nest strictly."""

    from zerg.middleware.request_timeout import DEFAULT_TIMEOUT_SECONDS
    from zerg.routers.session_chat import INPUT_ROUTE_WAIT_BUDGET_SECS
    from zerg.services.live_control_catalog import ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS
    from zerg.services.live_control_catalog import ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS
    from zerg.services.live_control_catalog import ANTIGRAVITY_STEER_CLAIM_WAIT_SECS
    from zerg.services.live_control_catalog import ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS
    from zerg.services.session_inputs import DELIVERING_STALE_AFTER_SECS

    assert 0.0 < ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS < ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS
    assert ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS <= INPUT_ROUTE_WAIT_BUDGET_SECS < DEFAULT_TIMEOUT_SECONDS
    assert INPUT_ROUTE_WAIT_BUDGET_SECS < ANTIGRAVITY_STEER_CLAIM_WAIT_SECS < ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS
    assert ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS < DELIVERING_STALE_AFTER_SECS


def test_antigravity_unclaimed_send_parks_in_queue_and_drains_on_retry(live_catalog, live_catalog_client):  # noqa: F811
    """Withdrawn unclaimed Antigravity sends return input_not_claimed, park as queued, and drain cleanly later."""

    from zerg.services.live_control_catalog import ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS
    from zerg.services.live_control_catalog import wake_next_live_catalog_input

    class _UnclaimedThenClaimedWebSocket:
        def __init__(self):
            self.sent: list[dict[str, object]] = []

        async def send_json(self, message):
            self.sent.append(message)
            if len(self.sent) == 1:
                await get_machine_control_channel_registry().complete_command(
                    {
                        "type": "command_result",
                        "command_id": message["command_id"],
                        "ok": False,
                        "error": {
                            "code": "input_not_claimed",
                            "message": "Timed out waiting for Antigravity hook inbox claim",
                        },
                    }
                )
                return
            await get_machine_control_channel_registry().complete_command(
                {
                    "type": "command_result",
                    "command_id": message["command_id"],
                    "ok": True,
                    "result": {"exit_code": 0, "stdout": "", "stderr": ""},
                }
            )

    email = "antigravity-unclaimed-park@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    device_id = "antigravity-test-host"
    session_id = _seed_live_catalog_session(
        live_catalog,
        owner_id=owner_id,
        provider="antigravity",
        device_id=device_id,
        launch_surface="test",
    )
    websocket = _UnclaimedThenClaimedWebSocket()
    asyncio.run(
        get_machine_control_channel_registry().register(
            owner_id=owner_id,
            device_id=device_id,
            machine_name=device_id,
            engine_build="test-engine",
            supports=["antigravity.send"],
            websocket=websocket,
        )
    )
    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "wake idle antigravity", "intent": "auto", "client_request_id": "ag-park-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["disposition"] == "accepted"
        assert body["outcome"] == "queued"
        assert len(websocket.sent) == 1
        assert websocket.sent[0]["payload"]["wait_claimed_secs"] == ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS

        parked = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="ag-park-1",
        )
        assert parked["status"] == INPUT_STATUS_QUEUED
        assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False

        drained = asyncio.run(wake_next_live_catalog_input(session_id))
        assert drained is True
        assert len(websocket.sent) == 2
        assert websocket.sent[1]["payload"]["wait_claimed_secs"] == ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS
        assert websocket.sent[1]["command_id"] != websocket.sent[0]["command_id"]

        settled = _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="ag-park-1",
        )
        assert settled["status"] == INPUT_STATUS_DELIVERED
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_slow_dispatch_returns_accepted_unknown_and_settles_in_shielded_task(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    """When dispatch outlives the HTTP route wait budget, the caller gets 200 outcome=unknown and the shielded task settles."""

    from fastapi.responses import JSONResponse

    import zerg.routers.session_chat as route

    email = "shielded-route-budget@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    monkeypatch.setattr(route, "INPUT_ROUTE_WAIT_BUDGET_SECS", 0.05)

    async def slow_dispatch(*, source_session, request_id, lock_scope_id, **_kwargs):
        await asyncio.sleep(0.2)
        await session_lock_manager.release(lock_scope_id, request_id)
        return JSONResponse(
            content={
                "accepted": True,
                "session_id": str(source_session.id),
                "request_id": request_id,
            }
        )

    monkeypatch.setattr(route, "_build_managed_local_chat_response", slow_dispatch)
    try:
        resp = live_catalog_client.post(
            f"/sessions/{session_id}/input",
            json={"text": "slow steer or send", "intent": "auto", "client_request_id": "slow-route-1"},
            cookies=cookies,
        )
        assert resp.status_code == 200, resp.text
        body = resp.json()
        assert body["disposition"] == "accepted"
        assert body["outcome"] == "unknown"
        assert body["client_request_id"] == "slow-route-1"

        async def _wait_settled():
            for _ in range(40):
                row = _live_catalog_receipt(
                    live_catalog,
                    owner_id=owner_id,
                    session_id=session_id,
                    client_request_id="slow-route-1",
                )
                if row and row["status"] == INPUT_STATUS_DELIVERED:
                    return row
                await asyncio.sleep(0.025)
            return None

        settled = asyncio.run(_wait_settled())
        assert settled is not None
        assert settled["status"] == INPUT_STATUS_DELIVERED
        assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_request_cancellation_mid_dispatch_still_settles_receipt_and_releases_lock(live_catalog, monkeypatch):  # noqa: F811
    """Cancelling the route coroutine (e.g. client disconnect or middleware timeout) cannot orphan a delivering receipt or session lock."""

    from fastapi.responses import JSONResponse

    import zerg.routers.session_chat as route
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response
    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    email = "cancelled-mid-dispatch@test.local"
    owner_id = live_catalog.create_user(email)
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)
    asyncio.run(_register_fake_machine_control(owner_id=owner_id, supports=["claude.send"], device_id=LIVE_CATALOG_DEVICE_ID))

    async def _exercise():
        dispatch_started = asyncio.Event()
        allow_finish = asyncio.Event()

        async def park_then_fail(*, lock_scope_id, request_id, **_kwargs):
            dispatch_started.set()
            await allow_finish.wait()
            await session_lock_manager.release(lock_scope_id, request_id)
            return JSONResponse(
                status_code=409,
                content={"accepted": False, "error": "Timed out waiting for inbox claim", "error_code": "input_not_claimed"},
            )

        monkeypatch.setattr(route, "_build_managed_local_chat_response", park_then_fail)
        source_session = load_live_control_session_snapshot(session_id, owner_id=owner_id)
        assert source_session is not None
        route_task = asyncio.create_task(
            _create_catalog_session_input_response(
                source_session=source_session,
                owner_id=owner_id,
                body=SessionInputRequest(
                    text="do not orphan me",
                    intent="auto",
                    client_request_id="cancel-mid-1",
                ),
                db=None,  # type: ignore[arg-type]
            )
        )
        await dispatch_started.wait()
        assert await session_lock_manager.is_locked(str(session_id)) is True

        route_task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await route_task

        allow_finish.set()
        for _ in range(40):
            row = _live_catalog_receipt(
                live_catalog,
                owner_id=owner_id,
                session_id=session_id,
                client_request_id="cancel-mid-1",
            )
            if row and row["status"] == INPUT_STATUS_QUEUED:
                break
            await asyncio.sleep(0.02)
        return _live_catalog_receipt(
            live_catalog,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id="cancel-mid-1",
        )

    try:
        settled = asyncio.run(_exercise())
        assert settled is not None
        assert settled["status"] == INPUT_STATUS_QUEUED
        assert asyncio.run(session_lock_manager.is_locked(str(session_id))) is False
    finally:
        asyncio.run(session_lock_manager.release(str(session_id)))
        asyncio.run(_clear_machine_control_registry())


def test_stale_delivering_sweeper_settles_abandoned_receipts_with_delivery_unknown(live_catalog, live_catalog_client):  # noqa: F811
    """Crashed or abandoned delivering rows older than 90s are swept to failed with code=delivery_unknown while fresh rows stay untouched."""

    import json
    import sqlite3

    from zerg.services.catalogd_supervisor import catalogd_paths

    email = "stale-delivering-sweep@test.local"
    owner_id = live_catalog.create_user(email)
    cookies = {"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email=email)}
    session_id = _seed_live_catalog_session(live_catalog, owner_id=owner_id)

    stale_created = live_catalog.rpc(
        "session.input.receipt.upsert.v2",
        {
            "receipt": {
                "owner_id": owner_id,
                "session_id": session_id,
                "provider": "antigravity",
                "text": "orphaned delivering send",
                "intent": "auto",
                "status": INPUT_STATUS_DELIVERING,
                "client_request_id": "stale-delivering-1",
                "device_id": LIVE_CATALOG_DEVICE_ID,
                "thread_id": None,
                "archive_session_input_id": None,
                "control_command_id": None,
                "delivery_request_id": "stale-req-1",
                "enqueue_archive_projection": False,
                "error": None,
                "expires_at": None,
            }
        },
    )["receipt"]["id"]

    fresh_created = live_catalog.rpc(
        "session.input.receipt.upsert.v2",
        {
            "receipt": {
                "owner_id": owner_id,
                "session_id": session_id,
                "provider": "antigravity",
                "text": "still actively delivering",
                "intent": "steer",
                "status": INPUT_STATUS_DELIVERING,
                "client_request_id": "fresh-delivering-1",
                "device_id": LIVE_CATALOG_DEVICE_ID,
                "thread_id": None,
                "archive_session_input_id": None,
                "control_command_id": None,
                "delivery_request_id": "fresh-req-1",
                "enqueue_archive_projection": False,
                "error": None,
                "expires_at": None,
            }
        },
    )["receipt"]["id"]

    stale_iso = (datetime.now(timezone.utc) - timedelta(seconds=120)).strftime("%Y-%m-%d %H:%M:%S.%f")
    live_database_path, _ = catalogd_paths()
    with sqlite3.connect(live_database_path) as conn:
        conn.execute(
            "UPDATE live_session_input_receipts SET created_at = ?, updated_at = ? WHERE id = ?",
            (stale_iso, stale_iso, stale_created),
        )
        conn.commit()

    listed = live_catalog.rpc("session.input.queued.list.v2", {"limit": 100})
    assert listed["stale_delivering_count"] == 1

    swept = live_catalog.rpc("session.input.sweep_stale.v2", {"limit": 100})
    assert swept["swept"] == 1

    after_list = live_catalog.rpc("session.input.queued.list.v2", {"limit": 100})
    assert after_list["stale_delivering_count"] == 0

    stale_row = _live_catalog_receipt(
        live_catalog,
        owner_id=owner_id,
        session_id=session_id,
        client_request_id="stale-delivering-1",
    )
    assert stale_row["status"] == INPUT_STATUS_FAILED
    error_payload = json.loads(stale_row["error_json"])
    assert error_payload["code"] == "delivery_unknown"
    assert error_payload["reason"] == "delivering_expired"

    fresh_row = _live_catalog_receipt(
        live_catalog,
        owner_id=owner_id,
        session_id=session_id,
        client_request_id="fresh-delivering-1",
    )
    assert fresh_row["id"] == fresh_created
    assert fresh_row["status"] == INPUT_STATUS_DELIVERING

    visible = live_catalog_client.get(f"/sessions/{session_id}/inputs", cookies=cookies).json()
    by_req = {row["client_request_id"]: row for row in visible}
    assert by_req["stale-delivering-1"]["status"] == "failed"
    assert "delivery_unknown" in (by_req["stale-delivering-1"]["last_error"] or "")
    assert by_req["fresh-delivering-1"]["status"] == "delivering"


def test_send_error_detail_carries_the_server_retry_verdict():
    from zerg.routers.session_chat import _input_error_detail

    signed_out = _input_error_detail("provider_auth_missing", "Codex has no login", disposition="accepted", delivery_status="failed")
    assert signed_out["retryable"] is True
    unknown = _input_error_detail("delivery_unknown", "control channel closed", disposition="unknown")
    assert unknown["retryable"] is False
