from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from uuid import uuid4

import pytest

import zerg.services.console_sessions as console_sessions
from zerg.database import Base
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.models.agents import AgentSession
from zerg.services.console_sessions import create_empty_console_session
from zerg.services.console_turns import _console_turn_is_expired
from zerg.services.console_turns import _persist_native_binding_result
from zerg.services.console_turns import dispatch_catalog_claimed_turn
from zerg.services.console_turns import enqueue_catalog_console_turn
from zerg.services.console_turns import reconcile_starting_console_turns_for_device
from zerg.services.session_turns import SESSION_TURN_STATE_ACTIVE
from zerg.services.session_turns import SESSION_TURN_STATE_COMPLETED
from zerg.services.session_turns import SESSION_TURN_STATE_FAILED
from zerg.services.session_turns import SESSION_TURN_STATE_STARTING

pytest_plugins = ("tests_lite.live_catalog_harness",)


def _db(tmp_path):
    engine = make_engine(f"sqlite:///{tmp_path / 'console-turns.db'}")
    Base.metadata.create_all(bind=engine)
    return make_sessionmaker(engine)()


def _session(db):
    session = AgentSession(
        id=uuid4(),
        provider="codex",
        environment="test",
        project="longhouse",
        started_at=datetime.now(timezone.utc),
        user_messages=0,
        assistant_messages=0,
        tool_calls=0,
    )
    db.add(session)
    db.flush()
    return session


def test_console_starting_turn_expiry_uses_state_start_time():
    now = datetime(2026, 1, 1, 12, 0, tzinfo=timezone.utc)
    assert _console_turn_is_expired(
        {"created_at": "2026-01-01T11:00:00+00:00", "updated_at": "2026-01-01T11:54:59+00:00"},
        now=now,
    )
    assert not _console_turn_is_expired(
        {"created_at": "2026-01-01T11:00:00+00:00", "updated_at": "2026-01-01T11:55:01+00:00"},
        now=now,
    )
    assert not _console_turn_is_expired({"created_at": "not-a-date"}, now=now)


@pytest.mark.asyncio
async def test_create_empty_console_session_has_target_but_no_run(live_catalog):
    owner_id = live_catalog.create_user("console-target@test.local")

    created = await create_empty_console_session(
        None,
        owner_id=owner_id,
        provider="codex",
        device_id="cinder",
        cwd="/tmp/longhouse",
    )

    facts = live_catalog.rpc("session.read.v2", {"session_id": str(created.session_id)})["facts"]
    assert created.created is True
    assert facts["primary_thread"]["id"] == str(created.thread_id)
    assert facts["primary_thread"]["device_id"] == "cinder"
    assert facts["primary_thread"]["cwd"] == "/tmp/longhouse"
    # Identity first: a Console session exists and is addressable before any
    # provider run is started against it.
    assert facts["latest_run"] is None


def test_an_empty_console_session_reads_as_an_empty_session(live_catalog):
    """A Console session with no turn yet opens on web and iOS instead of 404.

    It has a catalog session and a thread but no transcript storage row until
    its first turn, and the turn index the web session page reads answered
    404 "Session ... not found" for it (2026-12-09).
    """

    email = "console-empty@test.local"
    owner_id = live_catalog.create_user(email)
    created = live_catalog.loop.run(
        create_empty_console_session(None, owner_id=owner_id, provider="codex", device_id="cinder", cwd="/tmp/longhouse")
    )
    session_id = str(created.session_id)

    with live_catalog.http_client() as client:
        client.cookies.set("longhouse_session", live_catalog.browser_cookie(owner_id=owner_id, email=email))
        for path in ("", "/workspace", "/mobile-tail", "/events", "/projection", "/thread", "/subagents"):
            response = client.get(f"/timeline/sessions/{session_id}{path}")
            assert response.status_code == 200, (path, response.text)
        turn_index = client.get(f"/timeline/sessions/{session_id}/turn-index")
        assert turn_index.status_code == 200, turn_index.text
        assert turn_index.json()["total_turns"] == 0
        assert turn_index.json()["turns"] == []
        # A session that does not exist still answers 404.
        assert client.get(f"/timeline/sessions/{uuid4()}/turn-index").status_code == 404


@pytest.mark.asyncio
async def test_console_steer_without_a_running_turn_is_refused_before_enqueueing(live_catalog):
    """STEER enters the running turn; with none running it is refused.

    Enqueuing here would create a new turn while answering a request to change
    the current one, so the intent is refused before any turn row exists.
    """
    from fastapi import HTTPException

    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_session_input_response
    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    owner_id = live_catalog.create_user("console-steer@test.local")
    created = await create_empty_console_session(
        None,
        owner_id=owner_id,
        provider="claude",
        device_id="cinder",
        cwd="/tmp/longhouse",
    )
    session = load_live_control_session_snapshot(created.session_id, owner_id=owner_id)
    assert session is not None

    with pytest.raises(HTTPException) as refused:
        await _create_session_input_response(
            source_session=session,
            owner_id=owner_id,
            body=SessionInputRequest(text="redirect hot", intent="steer", client_request_id="console-steer-1"),
            db=None,
        )

    assert refused.value.status_code == 409
    assert refused.value.detail["error_code"] == "steer_requires_active_turn"
    assert refused.value.detail["retry_with_intent"] == "follow_up"
    facts = live_catalog.rpc("session.read.v2", {"session_id": str(created.session_id)})["facts"]
    assert not facts.get("latest_console_turn")


@pytest.mark.asyncio
async def test_test_surface_console_session_is_automation_hidden(live_catalog):
    owner_id = live_catalog.create_user("console-automation@test.local")

    created = await create_empty_console_session(
        None,
        owner_id=owner_id,
        provider="codex",
        device_id="provider-factory-resume",
        cwd="/tmp/provider-factory",
        launch_surface="test",
    )

    catalog = live_catalog.rpc("session.read.v2", {"session_id": str(created.session_id)})["facts"]["catalog"]
    assert catalog["environment"] == "test"
    assert catalog["origin_kind"] == "console"
    assert catalog["hidden_from_default_timeline"] == 1
    assert catalog["launch_actor"] == "automation"
    assert catalog["launch_surface"] == "test"


@pytest.mark.asyncio
async def test_catalog_console_create_uses_human_facing_write_budget(monkeypatch):
    observed: dict[str, object] = {}

    class Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            observed.update(method=method, params=params, timeout_seconds=timeout_seconds)
            return {"created": True}

    monkeypatch.setattr(console_sessions, "get_catalogd_client", lambda: Catalog())

    created = await create_empty_console_session(
        None,
        owner_id=1,
        provider="codex",
        device_id="cinder",
        cwd="/tmp/longhouse",
    )

    assert created.created is True
    assert observed["method"] == "session.console.create.v2"
    assert observed["timeout_seconds"] == console_sessions.CONSOLE_CREATE_CATALOG_TIMEOUT_SECONDS


@pytest.mark.asyncio
async def test_native_console_binding_dedupe_key_is_bounded_without_truncating_identity():
    observed: dict[str, object] = {}

    class Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            observed.update(method=method, params=params, timeout_seconds=timeout_seconds)
            return {"accepted": True}

    source_path = "/tmp/provider/" + ("nested/" * 120) + "session.jsonl"
    run_id = uuid4()
    await _persist_native_binding_result(
        Catalog(),
        turn={
            "session_id": str(uuid4()),
            "thread_id": str(uuid4()),
            "run_id": str(run_id),
            "provider": "pi",
            "device_id": "provider-factory-resume",
        },
        response_message={
            "result": {
                "provider_thread_id": str(uuid4()),
                "session_file": source_path,
            }
        },
    )

    event = observed["params"]["events"][0]
    assert len(event["dedupe_key"]) <= 255
    assert event["dedupe_key"].startswith("console-binding:")
    assert event["payload"]["source_path"] == source_path


@pytest.mark.asyncio
async def test_console_enqueue_persists_attachment_refs_and_compares_their_digest(live_catalog):
    """Refs live on the turn row, so a replay returns them without re-storing
    blobs, and a same-id retry with different images is a conflict."""
    owner_id = live_catalog.create_user("console-attach@test.local")
    created = await create_empty_console_session(
        None,
        owner_id=owner_id,
        provider="claude",
        device_id="cinder",
        cwd="/tmp/longhouse",
    )
    ref = {
        "id": str(uuid4()),
        "mime_type": "image/png",
        "sha256": "ab" * 32,
        "blob_url": f"/api/agents/sessions/{created.session_id}/inputs/{uuid4()}/attachments/x/blob",
    }
    turn = {
        "session_id": str(created.session_id),
        "owner_id": owner_id,
        "message": "what color",
        "client_request_id": "console-attach-1",
        "report_id": None,
        "attachments": [ref],
        "attachments_digest": "digest-1",
        "created_at": datetime.now(timezone.utc).isoformat(),
    }

    first = live_catalog.rpc("session.console.turn.enqueue.v2", {"turn": turn})
    assert first["found"] is True and first["created"] is True
    assert first["turn"]["attachments"] == [ref]
    assert first["turn"]["is_fresh"] is True
    initial_turn = first["turn"]
    update = live_catalog.rpc(
        "session.console.turn.update.v2",
        {
            "turn": {
                "turn_id": initial_turn["turn_id"],
                "run_id": initial_turn["run_id"],
                "owner_id": owner_id,
                "session_id": str(created.session_id),
                "thread_id": str(created.thread_id),
                "provider": "claude",
                "device_id": "cinder",
                "state": "active",
                "expected_state": initial_turn["state"],
                "updated_at": datetime.now(timezone.utc).isoformat(),
            }
        },
    )
    assert update["applied"] is True
    recent = live_catalog.rpc("session.input.recent.list.v2", {"session_id": str(created.session_id)})
    receipt_row = next(row for row in recent["receipts"] if row["client_request_id"] == "console-attach-1")
    assert receipt_row["status"] == "delivered"
    assert receipt_row["turn"] == {
        "turn_id": initial_turn["turn_id"],
        "run_id": initial_turn["run_id"],
        "state": "active",
        "origin": "user",
        "is_fresh": True,
    }

    # Replay: same request id, no refs, same digest -> the stored turn.
    replay = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {"turn": {**turn, "attachments": [], "attachments_digest": "digest-1"}},
    )
    assert replay["created"] is False
    assert replay["idempotency_conflict"] is False
    assert replay["turn"]["turn_id"] == first["turn"]["turn_id"]
    assert replay["turn"]["attachments"] == [ref]

    # A text-only retry must not silently drop the already accepted images.
    # Missing digest means "no attachments", not "ignore the stored digest".
    text_only_replay = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {"turn": {**turn, "attachments": [], "attachments_digest": None}},
    )
    assert text_only_replay["created"] is False
    assert text_only_replay["idempotency_conflict"] is True
    assert text_only_replay["turn"] is None

    # Same request id with different images is a different input.
    conflict = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {"turn": {**turn, "attachments": [], "attachments_digest": "digest-2"}},
    )
    assert conflict["idempotency_conflict"] is True


@pytest.mark.asyncio
async def test_follow_up_enqueue_replays_current_starting_turn_while_connected(monkeypatch):
    session_id = uuid4()
    current_turn_id = uuid4()
    current_run_id = uuid4()
    queued_turn_id = uuid4()
    thread_id = uuid4()
    calls = []
    current_turn = {
        "turn_id": str(current_turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(current_run_id),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "claude",
        "device_id": "cinder",
        "cwd": "/tmp/longhouse",
        "message": "the first image turn",
        "client_request_id": "first-request",
        "provider_config": {"permission_mode": "bypass"},
        "updated_at": datetime.now(timezone.utc).isoformat(),
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            calls.append((method, params))
            if method == "session.console.turn.enqueue.v2":
                return {
                    "found": True,
                    "created": True,
                    "turn": {
                        "turn_id": str(queued_turn_id),
                        "session_id": str(session_id),
                        "thread_id": str(thread_id),
                        "run_id": None,
                        "state": "queued",
                        "provider": "claude",
                        "device_id": "cinder",
                        "cwd": "/tmp/longhouse",
                    },
                }
            if method == "session.console.turn.current.v2":
                return {"found": True, "turn": current_turn}
            assert method == "session.console.turn.update.v2"
            return {
                "found": True,
                "applied": True,
                "turn": {**current_turn, "state": SESSION_TURN_STATE_ACTIVE},
                "next_turn": None,
            }

    class Registry:
        command = None

        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    catalog = Catalog()
    registry = Registry()
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)

    outcome = await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=session_id,
        message="the follow-up",
        client_request_id="follow-up-request",
        registry=registry,
    )

    assert outcome.turn_id == queued_turn_id
    assert outcome.state == "queued"
    assert registry.command["command_id"] == str(current_run_id)
    assert registry.command["payload"]["message"] == "the first image turn"
    assert [method for method, _params in calls] == [
        "session.console.turn.enqueue.v2",
        "session.console.turn.current.v2",
        "session.console.turn.update.v2",
    ]


@pytest.mark.asyncio
@pytest.mark.parametrize("created", [True, False])
async def test_queued_console_turn_wakes_session_viewers_once(monkeypatch, created):
    """Another sender's queued turn changes only its receipt; without a wake a
    phone on a healthy stream never shows it. An idempotent replay is no change."""
    session_id = uuid4()

    class Catalog:
        async def call(self, method, params, **_kwargs):
            if method == "session.console.turn.enqueue.v2":
                return {
                    "found": True,
                    "created": created,
                    "turn": {"turn_id": str(uuid4()), "run_id": None, "state": "queued", "provider": "omp"},
                }
            assert method == "session.console.turn.current.v2"
            return {"found": True, "turn": None}

    wakes = []
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr(
        "zerg.services.session_pubsub.publish_session_input_queued",
        lambda **kwargs: wakes.append(kwargs),
    )

    outcome = await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=session_id,
        message="from another sender",
        client_request_id="machine-sender",
        registry=SimpleNamespace(),
    )

    assert outcome.state == "queued"
    assert wakes == ([{"session_id": str(session_id), "source": "console_turn_queued"}] if created else [])


@pytest.mark.asyncio
@pytest.mark.parametrize("created", [True, False])
async def test_console_turn_that_starts_at_once_wakes_session_viewers_once(monkeypatch, created):
    """The session is served as "Starting" from the enqueue commit and the provider's first event can be a second or
    more away; without a wake every viewer but the sender keeps the previous state. An idempotent replay is no change."""
    session_id = uuid4()

    class Catalog:
        async def call(self, method, params, **_kwargs):
            if method == "session.console.turn.enqueue.v2":
                return {
                    "found": True,
                    "created": created,
                    "turn": {
                        "turn_id": str(uuid4()),
                        "session_id": str(session_id),
                        "run_id": str(uuid4()),
                        "thread_id": str(uuid4()),
                        "state": "starting",
                        "provider": "omp",
                        "device_id": "cinder",
                        "cwd": "/tmp",
                    },
                }
            return {"found": True, "turn": None}

    wakes = []
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr(
        "zerg.services.session_pubsub.publish_session_runtime_update",
        lambda **kwargs: wakes.append(kwargs),
    )

    await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=session_id,
        message="start now",
        client_request_id="sender",
        # No adapter: the turn fails to launch after the wake, which is not what this test is about.
        registry=SimpleNamespace(supports=lambda **_kwargs: False),
    )

    starting = [wake for wake in wakes if wake.get("source") == "console_turn_starting"]
    assert starting == ([{"session_id": str(session_id), "provider": "omp", "source": "console_turn_starting"}] if created else [])


@pytest.mark.asyncio
async def test_control_reconnect_replays_live_catalog_turn_with_same_run_id(monkeypatch):
    session_id = uuid4()
    thread_id = uuid4()
    turn_id = uuid4()
    run_id = uuid4()
    calls = []
    turn = {
        "turn_id": str(turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(run_id),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "claude",
        "device_id": "cube",
        "cwd": "/tmp/longhouse",
        "message": "Continue after catalog reconnect",
        "client_request_id": "catalog-reconnect-request",
        "provider_config": {"permission_mode": "bypass"},
        "resume_provider_thread_id": None,
        "receipt_id": str(uuid4()),
        # Refs persisted on the turn ride the replayed dispatch too; a
        # reconnect after a restart must not deliver a text-only turn.
        "attachments": [{"id": str(uuid4()), "mime_type": "image/png", "sha256": "ab" * 32, "blob_url": "/api/agents/x"}],
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            calls.append((method, params))
            if method == "session.console.turn.starting_for_device.v2":
                return {"turns": [turn], "commit_seq": "7"}
            assert method == "session.console.turn.update.v2"
            assert params["turn"]["run_id"] == str(run_id)
            assert params["turn"]["expected_state"] == SESSION_TURN_STATE_STARTING
            return {
                "found": True,
                "applied": True,
                "stale": False,
                "turn": {**turn, "state": SESSION_TURN_STATE_ACTIVE},
                "next_turn": None,
                "commit_seq": "8",
            }

    class Registry:
        command = None

        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    catalog = Catalog()
    registry = Registry()
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)

    outcomes = await reconcile_starting_console_turns_for_device(
        None,
        owner_id=1,
        device_id="cube",
        registry=registry,
    )

    assert [outcome.state for outcome in outcomes] == [SESSION_TURN_STATE_ACTIVE]
    assert registry.command["command_id"] == str(run_id)
    assert registry.command["payload"]["run_id"] == str(run_id)
    assert registry.command["payload"]["attachments"] == turn["attachments"]
    assert [method for method, _params in calls] == [
        "session.console.turn.starting_for_device.v2",
        "session.console.turn.update.v2",
    ]


@pytest.mark.asyncio
async def test_reconnect_replays_terminal_machine_claim_as_completed_turn():
    session_id = uuid4()
    thread_id = uuid4()
    turn_id = uuid4()
    run_id = uuid4()
    turn = {
        "turn_id": str(turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(run_id),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "claude",
        "device_id": "cinder",
        "cwd": "/tmp/longhouse",
        "message": "replay the completed claim",
        "client_request_id": "terminal-replay",
        "provider_config": {"permission_mode": "bypass"},
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.update.v2"
            assert params["turn"]["state"] == "completed"
            assert params["turn"]["session_id"] == str(session_id)
            return {
                "found": True,
                "applied": True,
                "stale": False,
                "turn": {**turn, "state": SESSION_TURN_STATE_COMPLETED},
                "next_turn": None,
                "commit_seq": "8",
            }

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            assert kwargs["session_id"] == str(session_id)
            return SimpleNamespace(
                transport_ok=True,
                message={"ok": True, "result": {"terminal_state": "run_completed"}},
                error=None,
            )

    outcome = await dispatch_catalog_claimed_turn(
        owner_id=1,
        turn=turn,
        client=Catalog(),
        registry=Registry(),
    )

    assert outcome.state == SESSION_TURN_STATE_COMPLETED
    assert outcome.error is None


@pytest.mark.asyncio
async def test_terminal_machine_claim_surfaces_typed_auth_reason_to_the_receipt():
    session_id, thread_id, turn_id, run_id = uuid4(), uuid4(), uuid4(), uuid4()
    turn = {
        "turn_id": str(turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(run_id),
        "receipt_id": str(uuid4()),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "omp",
        "device_id": "cinder",
        "cwd": "/tmp/longhouse",
        "message": "hello",
        "client_request_id": "auth-refusal",
        "provider_config": {},
    }
    expected_error = "OMP has no OpenAI credential; run `omp /login` on the selected machine."

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.update.v2"
            assert params["turn"]["error_code"] == "provider_auth_missing"
            assert params["turn"]["error"] == expected_error
            return {
                "found": True,
                "applied": True,
                "turn": {**turn, "state": SESSION_TURN_STATE_FAILED, "error": expected_error},
                "next_turn": None,
            }

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(
                transport_ok=True,
                message={
                    "ok": True,
                    "result": {
                        "terminal_state": "run_failed",
                        "terminal_reason": "provider_auth_missing",
                        "stderr_tail": "No API key found for openai",
                    },
                },
                error=None,
            )

    result = await dispatch_catalog_claimed_turn(
        owner_id=1,
        turn=turn,
        client=Catalog(),
        registry=Registry(),
    )

    assert result.state == SESSION_TURN_STATE_FAILED
    assert result.error_code == "provider_auth_missing"
    assert result.error == expected_error


@pytest.mark.asyncio
async def test_reconcile_process_gone_completes_turn_as_failed(monkeypatch):
    session_id = uuid4()
    thread_id = uuid4()
    turn_id = uuid4()
    run_id = uuid4()
    turn = {
        "turn_id": str(turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(run_id),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "claude",
        "device_id": "cube",
        "cwd": "/tmp/longhouse",
        "message": "recover this turn",
        "client_request_id": "process-gone-recovery",
        "provider_config": {"permission_mode": "bypass"},
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            if method == "session.console.turn.starting_for_device.v2":
                return {"turns": [turn], "commit_seq": "7"}
            assert method == "session.console.turn.update.v2"
            assert params["turn"]["expected_state"] == SESSION_TURN_STATE_STARTING
            assert params["turn"]["error_code"] == "turn_start_process_gone"
            return {
                "found": True,
                "applied": True,
                "stale": False,
                "turn": {
                    **turn,
                    "state": SESSION_TURN_STATE_FAILED,
                    "error_code": "turn_start_process_gone",
                    "error": "spawned run is gone",
                },
                "next_turn": None,
                "commit_seq": "8",
            }

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(
                transport_ok=True,
                message={
                    "ok": False,
                    "error": {
                        "code": "turn_start_process_gone",
                        "message": "spawned run is gone",
                    },
                },
                error=None,
            )

    catalog = Catalog()
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)
    outcomes = await reconcile_starting_console_turns_for_device(
        None,
        owner_id=1,
        device_id="cube",
        registry=Registry(),
    )

    assert [outcome.state for outcome in outcomes] == [SESSION_TURN_STATE_FAILED]
    assert outcomes[0].error_code == "turn_start_process_gone"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("age_seconds", "error_code", "expected_state"),
    [
        (30, "attachment_stage_outcome_unknown", SESSION_TURN_STATE_STARTING),
        (600, "attachment_stage_outcome_unknown", SESSION_TURN_STATE_FAILED),
        # A claimed run may be executing, so its age alone never fails it.
        (600, "turn_start_ambiguous", SESSION_TURN_STATE_STARTING),
    ],
)
async def test_reconcile_fails_only_expired_unstaged_turns(monkeypatch, age_seconds, error_code, expected_state):
    started = datetime.now(timezone.utc) - timedelta(seconds=age_seconds)
    turn = {
        "turn_id": str(uuid4()),
        "session_id": str(uuid4()),
        "thread_id": str(uuid4()),
        "run_id": str(uuid4()),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "claude",
        "device_id": "cube",
        "cwd": "/tmp/longhouse",
        "message": "two images",
        "provider_config": {},
        "updated_at": started.isoformat(),
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            if method == "session.console.turn.starting_for_device.v2":
                return {"turns": [turn]}
            return {"applied": True, "turn": {**turn, "state": params["turn"]["state"]}, "next_turn": None}

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(
                transport_ok=True,
                message={"ok": False, "error": {"code": error_code, "message": "staging exceeded 8s"}},
                error=None,
            )

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())
    outcomes = await reconcile_starting_console_turns_for_device(None, owner_id=1, device_id="cube", registry=Registry())
    assert [outcome.state for outcome in outcomes] == [expected_state]


@pytest.mark.asyncio
async def test_catalog_dispatch_failure_releases_and_attempts_next_claimed_turn():
    first_run = uuid4()
    second_run = uuid4()
    first_turn = uuid4()
    second_turn = uuid4()
    session_id = uuid4()
    thread_id = uuid4()

    def payload(turn_id, run_id, message):
        return {
            "turn_id": str(turn_id),
            "run_id": str(run_id),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": "codex",
            "device_id": "offline",
            "cwd": "/tmp/longhouse",
            "message": message,
            "provider_config": {},
        }

    class Registry:
        def supports(self, **_kwargs):
            return False

    class Catalog:
        def __init__(self):
            self.calls = []

        async def call(self, _method, params, **_kwargs):
            self.calls.append(params["turn"])
            if len(self.calls) == 1:
                return {"next_turn": payload(second_turn, second_run, "second")}
            return {"next_turn": None}

    catalog = Catalog()
    result = await dispatch_catalog_claimed_turn(
        owner_id=1,
        turn=payload(first_turn, first_run, "first"),
        client=catalog,
        registry=Registry(),
    )

    assert result.state == SESSION_TURN_STATE_FAILED
    assert [call["run_id"] for call in catalog.calls] == [str(first_run), str(second_run)]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("stored", "expected_error_code", "expected_error"),
    [
        # A run that launched and was interrupted stores its terminal state in
        # `error` with no error_code. Replay must report the outcome, not a
        # launch failure (the HTTP route answers 502 whenever error is set).
        ({"state": "cancelled", "error_code": None, "error": "run_cancelled"}, None, None),
        ({"state": "failed", "error_code": None, "error": "run_failed"}, None, None),
        # Dispatch records launch failures with a code; replay keeps surfacing them.
        (
            {"state": "failed", "error_code": "provider_launch_failed", "error": "spawn failed"},
            "provider_launch_failed",
            "spawn failed",
        ),
    ],
)
async def test_replayed_terminal_turn_reports_launch_failures_only(monkeypatch, stored, expected_error_code, expected_error):
    from zerg.services.console_turns import enqueue_catalog_console_turn

    turn = {
        "turn_id": str(uuid4()),
        "session_id": str(uuid4()),
        "thread_id": str(uuid4()),
        "run_id": str(uuid4()),
        "provider": "claude",
        "device_id": "cube",
        **stored,
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.enqueue.v2"
            return {"found": True, "created": False, "turn": turn, "commit_seq": "9"}

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())

    replayed = await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=uuid4(),
        message="Use the shell tool to run `sleep 8`",
        client_request_id="console-interrupt-replay",
    )

    assert replayed.state == stored["state"]
    assert replayed.error_code == expected_error_code
    assert replayed.error == expected_error


@pytest.mark.asyncio
async def test_replayed_stale_nonterminal_turn_is_not_presented_as_current(monkeypatch):
    """An idempotent replay returns the stored row unchanged, so the POST
    response must carry catalogd's freshness verdict rather than claim fresh."""
    from zerg.routers.session_chat import _console_turn_response
    from zerg.services.console_turns import enqueue_catalog_console_turn

    turn = {
        "turn_id": str(uuid4()),
        "session_id": str(uuid4()),
        "thread_id": str(uuid4()),
        "run_id": str(uuid4()),
        "provider": "claude",
        "device_id": "cube",
        "state": "active",
        "is_fresh": False,
    }

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.enqueue.v2"
            return {"found": True, "created": False, "turn": turn, "commit_seq": "9"}

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())

    replayed = await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=uuid4(),
        message="hello",
        client_request_id="console-stale-replay",
    )

    assert replayed.is_fresh is False
    assert _console_turn_response(replayed).is_fresh is False


def _steer_catalog(turn):
    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.current.v2"
            return {"found": True, "turn": turn}

    return Catalog()


def _running_turn(provider="codex", state="active"):
    return {
        "turn_id": str(uuid4()),
        "run_id": str(uuid4()),
        "state": state,
        "provider": provider,
        "device_id": "cinder",
    }


@pytest.mark.asyncio
async def test_console_steer_enters_the_running_codex_turn(monkeypatch):
    from zerg.services.console_turns import console_steer_target
    from zerg.services.console_turns import steer_console_turn

    turn = _running_turn()
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))

    class Registry:
        command = None

        def supports(self, *, capability, **_kwargs):
            return capability == "codex.turn_steer"

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {"steered": True}}, error=None)

    registry = Registry()
    session_id = uuid4()
    target = await console_steer_target(owner_id=1, session_id=session_id, registry=registry)
    result = await steer_console_turn(
        target, owner_id=1, session_id=session_id, text="also check the logs", client_request_id="steer-1", registry=registry
    )

    assert result.failure is None
    assert result.outcome == "steered"
    assert registry.command["command_type"] == "session.turn.steer"
    assert registry.command["payload"] == {
        "provider": "codex",
        "run_id": turn["run_id"],
        "turn_id": turn["turn_id"],
        "text": "also check the logs",
        # The provider writes it with the steer, so the row links by identity.
        "client_request_id": "steer-1",
    }
    assert registry.command["command_id"] == f"{turn['run_id']}:steer:steer-1"


@pytest.mark.asyncio
async def test_console_steer_is_refused_for_a_provider_without_a_console_steer_adapter(monkeypatch):
    from zerg.services.console_turns import ConsoleTurnUnavailable
    from zerg.services.console_turns import console_steer_target

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(_running_turn(provider="cursor")))
    registry = SimpleNamespace(supports=lambda **_kwargs: True)
    with pytest.raises(ConsoleTurnUnavailable) as refused:
        await console_steer_target(owner_id=1, session_id=uuid4(), registry=registry)
    assert refused.value.code == "steer_unsupported"


@pytest.mark.asyncio
async def test_console_steer_reports_a_turn_that_ended_before_it_arrived(monkeypatch):
    from zerg.services.console_turns import console_steer_target
    from zerg.services.console_turns import steer_console_turn

    turn = _running_turn()
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(
                transport_ok=True,
                message={"ok": False, "error": {"code": "turn_not_steerable", "message": "gone"}},
                error=None,
            )

    registry = Registry()
    session_id = uuid4()
    target = await console_steer_target(owner_id=1, session_id=session_id, registry=registry)
    failure = await steer_console_turn(target, owner_id=1, session_id=session_id, text="x", client_request_id="c", registry=registry)
    assert failure.failure == ("turn_not_steerable", "gone")


@pytest.mark.asyncio
async def test_console_steer_says_when_the_text_started_a_new_turn_instead(monkeypatch):
    from zerg.services.console_turns import console_steer_target
    from zerg.services.console_turns import steer_console_turn

    turn = _running_turn(provider="opencode")
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            # OpenCode cannot refuse a steer once its turn ended; the Machine Agent says which happened.
            result = {"steered": False, "outcome": "started_new_turn", "transport": "opencode_run"}
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": result}, error=None)

    registry = Registry()
    session_id = uuid4()
    target = await console_steer_target(owner_id=1, session_id=session_id, registry=registry)
    result = await steer_console_turn(target, owner_id=1, session_id=session_id, text="x", client_request_id="c", registry=registry)
    assert result.failure is None
    assert result.outcome == "started_new_turn"


@pytest.mark.asyncio
async def test_console_steer_that_could_not_be_classified_is_delivery_unknown_never_steered(monkeypatch):
    from zerg.services.console_turns import console_steer_target
    from zerg.services.console_turns import steer_console_turn

    turn = _running_turn(provider="opencode")
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(
                transport_ok=True,
                message={"ok": False, "error": {"code": "steer_outcome_unknown", "message": "no proof"}},
                error=None,
            )

    registry = Registry()
    session_id = uuid4()
    target = await console_steer_target(owner_id=1, session_id=session_id, registry=registry)
    result = await steer_console_turn(target, owner_id=1, session_id=session_id, text="x", client_request_id="c", registry=registry)
    assert result.failure == ("delivery_unknown", "no proof")


def test_a_steer_receipt_carries_a_turn_only_when_the_steer_started_one():
    from zerg.routers.session_chat import _steer_receipt_turn
    from zerg.services.console_turns import ConsoleSteerTarget

    target = ConsoleSteerTarget(turn_id="turn-1", run_id="run-1", provider="opencode", device_id="cinder")
    # Entering the running turn is the plain steer receipt: no turn of its own.
    assert _steer_receipt_turn("steered", target) is None
    started = _steer_receipt_turn("started_new_turn", target)
    assert (started.turn_id, started.run_id, started.state) == ("turn-1", "run-1", "active")


@pytest.mark.asyncio
async def test_console_pause_answer_goes_to_the_machine_running_the_turn(monkeypatch):
    from zerg.services.console_turns import answer_console_pause_request

    turn = _running_turn(provider="antigravity")
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))
    pause_response = {"status": "resolved", "response_text": "b", "response_payload": {"action": "accept", "content": {"q1": "b"}}}

    class Registry:
        command = None

        def supports(self, *, capability, **_kwargs):
            return capability == "antigravity.answer_pause"

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {"pause_response": pause_response}}, error=None)

    registry = Registry()
    answered = await answer_console_pause_request(
        owner_id=1,
        session_id=uuid4(),
        run_id=turn["run_id"],
        request_key=f"antigravity-acp:{turn['run_id']}:7",
        provider_request_id="7",
        decision="answer",
        answers={"q1": ["b"]},
        content=None,
        message="Which path?: b",
        command_id="pause-1",
        registry=registry,
    )

    assert answered.failure is None
    assert answered.pause_response == pause_response
    assert registry.command["device_id"] == "cinder"
    assert registry.command["command_type"] == "session.answer_pause"
    assert registry.command["payload"] == {
        "provider": "antigravity",
        "run_id": turn["run_id"],
        "request_key": f"antigravity-acp:{turn['run_id']}:7",
        "decision": "answer",
        "answers": {"q1": ["b"]},
        "message": "Which path?: b",
        "provider_request_id": "7",
    }


@pytest.mark.asyncio
async def test_console_pause_answer_is_refused_once_the_asking_turn_is_gone(monkeypatch):
    from zerg.services.console_turns import answer_console_pause_request

    turn = _running_turn(provider="antigravity")
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _steer_catalog(turn))

    class Registry:
        def supports(self, **_kwargs):
            raise AssertionError("no command for an ended turn")

    answered = await answer_console_pause_request(
        owner_id=1,
        session_id=uuid4(),
        run_id=str(uuid4()),  # a newer turn is running; the asker is gone
        request_key="antigravity-acp:old:7",
        provider_request_id="7",
        decision="answer",
        answers={"q1": ["b"]},
        content=None,
        message=None,
        command_id="pause-1",
        registry=Registry(),
    )

    assert answered.failure is not None
    assert answered.failure[0] == "question_not_answerable"


@pytest.mark.asyncio
async def test_console_turn_enqueue_and_update_use_launch_catalog_timeout(monkeypatch):
    from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
    from zerg.services.console_turns import enqueue_catalog_console_turn

    session_id = uuid4()
    thread_id = uuid4()
    turn_id = uuid4()
    run_id = uuid4()
    receipt_id = uuid4()
    recorded_timeouts: list[tuple[str, float | None]] = []
    turn = {
        "turn_id": str(turn_id),
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "run_id": str(run_id),
        "receipt_id": str(receipt_id),
        "state": SESSION_TURN_STATE_STARTING,
        "provider": "codex",
        "device_id": "cube-ws",
        "cwd": "/Users/davidrose",
        "message": "Keep iterating",
        "client_request_id": "web-timeout-check",
        "provider_config": {"model": "gpt-6.3-astra", "effort": "high"},
        "origin": "user",
        "resume_provider_thread_id": "01a272b8-6760-7f80-bcd8-1265ee838a73",
    }

    class Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            recorded_timeouts.append((method, timeout_seconds))
            if method == "session.console.turn.enqueue.v2":
                return {"found": True, "created": True, "turn": turn, "commit_seq": "1"}
            assert method == "session.console.turn.update.v2"
            return {
                "found": True,
                "applied": True,
                "stale": False,
                "turn": {**turn, "state": SESSION_TURN_STATE_ACTIVE},
                "next_turn": None,
                "commit_seq": "2",
            }

    class Registry:
        def supports(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr("zerg.services.machine_control_channel.get_machine_control_channel_registry", lambda: Registry())

    result = await enqueue_catalog_console_turn(
        owner_id=1,
        session_id=session_id,
        message="Keep iterating",
        client_request_id="web-timeout-check",
    )

    assert result.state == SESSION_TURN_STATE_ACTIVE
    assert recorded_timeouts == [
        ("session.console.turn.enqueue.v2", MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS),
        ("session.console.turn.update.v2", MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS),
    ]
