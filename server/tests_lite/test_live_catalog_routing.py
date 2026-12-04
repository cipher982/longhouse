from __future__ import annotations

import asyncio
import os
from datetime import datetime
from datetime import timezone
from types import SimpleNamespace
from uuid import UUID

import pytest
from fastapi import HTTPException
from starlette.requests import Request

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.database as database_module
from zerg.auth.managed_session_tokens import ManagedSessionToken
from zerg.database import _live_database_enabled_for_process
from zerg.database import get_catalog_session_factory
from zerg.database import get_db
from zerg.database import initialize_live_database
from zerg.database import make_live_engine
from zerg.database import make_sessionmaker
from zerg.database import refresh_database_settings_from_env
from zerg.models.user import User
from zerg.routers.agents_sessions import DirectedInputCreate
from zerg.routers.agents_sessions import DirectedInputReply
from zerg.routers.agents_sessions import _attempt_directed_input_delivery
from zerg.routers.agents_sessions import create_directed_input
from zerg.routers.agents_sessions import patch_session_preferences
from zerg.routers.agents_sessions import wall_query
from zerg.services.session_views import SessionPreferencesUpdateRequest
from zerg.services.write_serializer import get_catalog_write_serializer
from zerg.services.write_serializer import get_live_write_serializer


def test_catalog_factory_uses_live_database_without_opening_archive(tmp_path, monkeypatch):
    live_engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(live_engine)
    LiveSession = make_sessionmaker(live_engine)
    with LiveSession() as live_db:
        live_db.add(User(id=23, email="live-only@example.com", role="USER"))
        live_db.commit()

    monkeypatch.setattr(database_module._settings, "live_database_url", str(live_engine.url))
    monkeypatch.setattr(database_module._settings, "testing", False)
    monkeypatch.setenv("TESTING", "0")
    monkeypatch.setattr(database_module, "get_live_session_factory", lambda: LiveSession)

    def fail_archive_factory():
        raise AssertionError("cold archive factory must not be opened")

    monkeypatch.setattr(database_module, "get_session_factory", fail_archive_factory)

    factory = get_catalog_session_factory()
    with factory() as catalog_db:
        assert catalog_db.query(User).one().email == "live-only@example.com"


def test_production_catalog_mode_does_not_construct_api_sqlite_engines(monkeypatch):
    settings = type("Settings", (), {"live_database_url": "sqlite:////data/longhouse-live.db", "testing": False})()
    monkeypatch.setenv("TESTING", "0")
    assert _live_database_enabled_for_process(settings) is False


def test_database_routing_refreshes_after_cli_sets_database_url(tmp_path, monkeypatch):
    monkeypatch.setattr(
        database_module,
        "_settings",
        SimpleNamespace(database_url="", live_database_url="", testing=False),
    )
    monkeypatch.setenv("DATABASE_URL", f"sqlite:///{tmp_path / 'longhouse.db'}")
    monkeypatch.delenv("TESTING", raising=False)

    refresh_database_settings_from_env()

    assert database_module._settings.database_url.endswith("longhouse.db")
    assert database_module._settings.live_database_url.endswith("longhouse-live.db")


def test_catalog_serializer_follows_catalog_owner(monkeypatch):
    assert get_catalog_write_serializer() is get_live_write_serializer()


def test_runtime_archive_dependency_returns_typed_degradation(monkeypatch):
    monkeypatch.setattr(database_module._settings, "live_database_url", "sqlite:///live.db")
    monkeypatch.setattr(database_module._settings, "database_url", "sqlite:///archive.db")
    monkeypatch.setattr(database_module._settings, "testing", False)
    monkeypatch.setenv("TESTING", "0")
    dependency = get_db()
    with pytest.raises(HTTPException) as error:
        next(dependency)
    assert error.value.status_code == 503
    assert error.value.detail["code"] == "archive_route_unavailable"


def test_session_preference_mutation_uses_catalog_rpc_without_sqlite(monkeypatch):
    session_id = "00000000-0000-0000-0000-000000000001"
    observed = {}

    async def update_preferences(target_session_id, **preferences):
        observed["session_id"] = str(target_session_id)
        observed.update(preferences)
        from zerg.services.session_preferences import SessionPreferences

        return SessionPreferences(notification_muted=True)

    monkeypatch.setattr("zerg.services.session_preferences.update_session_preferences", update_preferences)
    response = asyncio.run(
        patch_session_preferences(
            session_id=session_id,
            body=SessionPreferencesUpdateRequest(notification_muted=True),
            db=None,
            owner_id=7,
            _single=None,
        )
    )
    assert response.notification_muted is True
    assert observed == {
        "session_id": session_id,
        "owner_id": 7,
        "done": None,
        "done_through": None,
        "last_read_at": None,
        "user_hidden_from_timeline": None,
        "notification_muted": True,
    }


def _request_with_headers(**headers: str) -> Request:
    raw_headers = [(key.lower().replace("_", "-").encode(), value.encode()) for key, value in headers.items()]
    return Request({"type": "http", "method": "GET", "path": "/", "headers": raw_headers})


def test_catalog_wall_handles_empty_snapshot(monkeypatch):
    monkeypatch.setattr(
        "zerg.routers.agents_sessions.canonical_timeline_snapshot",
        lambda _params, *, owner_id: {"observed_at": datetime.now(timezone.utc).isoformat(), "rows": [], "total": 0},
    )

    response = asyncio.run(
        wall_query(
            repo=None,
            project=None,
            days=7,
            limit=50,
            include_automation=False,
            db=None,
            _auth=SimpleNamespace(owner_id=7),
            _single=None,
        )
    )
    assert response.total == 0
    assert response.sessions == []


def test_directed_input_models_reject_oversized_bodies():
    session_id = UUID("22222222-2222-2222-2222-222222222222")

    DirectedInputCreate(target_session_id=session_id, text="x" * 4000, client_request_id="req-size-ok")
    DirectedInputReply(text="x" * 4000, client_request_id="req-reply-size-ok")
    with pytest.raises(ValueError):
        DirectedInputCreate(target_session_id=session_id, text="x" * 4001, client_request_id="req-size-big")
    with pytest.raises(ValueError):
        DirectedInputReply(text="x" * 4001, client_request_id="req-reply-size-big")


def test_directed_input_create_uses_scoped_sender_and_catalog(monkeypatch):
    source_id = UUID("00000000-0000-0000-0000-000000000011")
    target_id = UUID("00000000-0000-0000-0000-000000000012")
    snapshots = {
        source_id: SimpleNamespace(id=source_id, device_id="device-7"),
        target_id: SimpleNamespace(id=target_id, device_id="device-7", catalog_facts={"latest_run": None, "connections": []}),
    }
    observed = {}

    monkeypatch.setattr(
        "zerg.services.live_control_catalog.load_live_control_session_snapshot",
        lambda session_id, *, owner_id=None: snapshots.get(UUID(str(session_id))) if owner_id == 7 else None,
    )

    async def catalog_call(method, params):
        observed["method"] = method
        observed["params"] = params
        return {
            "directed_input": {
                "id": 9,
                "source_session_id": str(source_id),
                "target_session_id": str(target_id),
                "text": params["text"],
                "reply_to_id": None,
                "input_receipt": None,
            }
        }

    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", catalog_call)
    response = asyncio.run(
        create_directed_input(
            request=_request_with_headers(x_longhouse_session_id=str(source_id)),
            payload=DirectedInputCreate(target_session_id=target_id, text="catalog native", client_request_id="req-catalog-native"),
            db=None,
            _auth=ManagedSessionToken(
                owner_id=7,
                session_id=str(source_id),
                device_id="device-7",
                scope="coordination",
            ),
            _single=None,
        )
    )

    assert response["id"] == 9
    assert observed["method"] == "directed_input.create.v2"
    assert observed["params"]["owner_id"] == 7
    assert observed["params"]["source_session_id"] == str(source_id)


@pytest.mark.parametrize("provider", ["codex", "opencode"])
def test_directed_input_delivery_links_real_input_receipt(monkeypatch, provider):
    sender_id = UUID("00000000-0000-0000-0000-000000000021")
    target_id = UUID("00000000-0000-0000-0000-000000000022")
    observed = {}

    async def create_input_response(**kwargs):
        observed["input"] = kwargs["body"]
        return SimpleNamespace(outcome="sent", live_input_id="00000000-0000-0000-0000-000000000099")

    async def catalog_call(method, params):
        observed["method"] = method
        observed["params"] = params
        return {
            "directed_input": {
                "id": 13,
                "input_receipt": {"id": params["input_receipt_id"], "status": "delivered"},
            }
        }

    monkeypatch.setattr("zerg.services.live_control_catalog.live_control_session_capability_available", lambda *_args, **_kwargs: True)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", catalog_call)
    response = asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=sender_id, device_name="clifford", device_id="device-7"),
            target_session=SimpleNamespace(
                id=target_id,
                provider=provider,
                catalog_facts={
                    "runtime": {"phase": "idle"},
                    "latest_run": {"id": "run-1", "ended_at": None},
                    "connections": [
                        {
                            "state": "attached",
                            "released_at": None,
                            "can_send_input": 1,
                        }
                    ],
                },
            ),
            directed_input={
                "id": 13,
                "text": "deliver me",
            },
        )
    )

    assert response["input_receipt"]["status"] == "delivered"
    assert observed["method"] == "directed_input.link_receipt.v2"
    assert observed["params"]["owner_id"] == 7
    # Regression: this previously asserted "auto" for an idle target, which is
    # the bug. `auto` dispatches live and fails terminally when the control
    # channel is down, so a message to an idle peer was dropped while the same
    # message to a busy peer was queued safely. Directed input is always
    # durable now; the target's phase decides when it lands, not whether it
    # survives.
    assert observed["input"].intent == "follow_up"
    assert '"type":"longhouse_directed_input"' in observed["input"].text


@pytest.mark.parametrize("provider", ["antigravity", "gemini"])
def test_directed_input_to_unsupported_provider_stays_durable_without_attempt(monkeypatch, provider):
    directed_input = {"id": 16, "text": "store only"}
    monkeypatch.setattr(
        "zerg.services.live_control_catalog.live_control_session_capability_available",
        lambda *_args, **_kwargs: pytest.fail("unsupported provider must not enter the delivery kernel"),
    )

    response = asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000041"), provider="claude"),
            target_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000042"), provider=provider),
            directed_input=directed_input,
        )
    )

    assert response is directed_input


def test_directed_input_delivery_links_failed_receipt_when_attempt_started(monkeypatch):
    target_id = UUID("00000000-0000-0000-0000-000000000023")
    receipt_id = "00000000-0000-0000-0000-000000000097"
    observed = {}

    async def create_input_response(**_kwargs):
        raise HTTPException(status_code=502, detail={"error_code": "provider_rejected"})

    async def load_receipt(**kwargs):
        observed["lookup"] = kwargs
        return SimpleNamespace(id=receipt_id, status="failed")

    async def catalog_call(method, params):
        observed["method"] = method
        observed["link"] = params
        return {"directed_input": {"id": 15, "input_receipt": {"id": receipt_id, "status": "failed"}}}

    monkeypatch.setattr("zerg.services.live_control_catalog.live_control_session_capability_available", lambda *_args, **_kwargs: True)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr(
        "zerg.services.live_session_inputs.load_live_input_receipt_by_client_request",
        load_receipt,
    )
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", catalog_call)

    response = asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000024")),
            target_session=SimpleNamespace(
                id=target_id,
                provider="codex",
                catalog_facts={"runtime": {"phase": "idle"}},
            ),
            directed_input={"id": 15, "text": "attempt me"},
        )
    )

    assert response["input_receipt"]["status"] == "failed"
    assert observed["lookup"]["client_request_id"] == "directed-input-15"
    assert observed["method"] == "directed_input.link_receipt.v2"
    assert observed["link"]["input_receipt_id"] == receipt_id


@pytest.mark.parametrize("target_phase", ["thinking", "running", "blocked", "stalled", ""])
def test_directed_input_delivery_queues_until_quiescent(monkeypatch, target_phase):
    sender_id = UUID("00000000-0000-0000-0000-000000000031")
    target_id = UUID("00000000-0000-0000-0000-000000000032")
    observed = {}

    async def create_input_response(**kwargs):
        observed["input"] = kwargs["body"]
        return SimpleNamespace(outcome="queued", live_input_id="00000000-0000-0000-0000-000000000098")

    async def catalog_call(method, params):
        observed["method"] = method
        observed["params"] = params
        return {"directed_input": {"id": 14, "input_receipt": {"status": "queued"}}}

    monkeypatch.setattr("zerg.services.live_control_catalog.live_control_session_capability_available", lambda *_args, **_kwargs: True)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", catalog_call)
    response = asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=sender_id, provider="claude", device_name="cinder"),
            target_session=SimpleNamespace(
                id=target_id,
                provider="codex",
                catalog_facts={
                    "runtime": {"phase": target_phase},
                    "latest_run": {"id": "run-1", "ended_at": None},
                    "connections": [
                        {
                            "state": "attached",
                            "released_at": None,
                            "can_send_input": 1,
                        }
                    ],
                },
            ),
            directed_input={
                "id": 14,
                "text": "queue me",
            },
        )
    )

    assert response["input_receipt"]["status"] == "queued"
    assert observed["input"].intent == "follow_up"
    assert observed["method"] == "directed_input.link_receipt.v2"


def _busy_target(target_id, provider="omp"):
    return SimpleNamespace(
        id=target_id,
        provider=provider,
        catalog_facts={
            "runtime": {"phase": "executing"},
            "latest_run": {"id": "run-1", "ended_at": None},
            "connections": [{"state": "attached", "released_at": None, "can_send_input": 1}],
        },
    )


def _patch_busy(monkeypatch, *, steerable=True):
    from zerg.services.session_state_contract import STEERABLE_ACTIVITY_STATES

    busy_state = sorted(STEERABLE_ACTIVITY_STATES)[0]

    async def activity(*_args, **_kwargs):
        return busy_state

    monkeypatch.setattr("zerg.services.live_control_catalog.live_control_session_activity_state", activity)
    monkeypatch.setattr("zerg.services.live_control_catalog.live_control_session_capability_available", lambda *_a, **_k: True)
    monkeypatch.setattr("zerg.routers.session_chat._provider_supports_steer", lambda _session: steerable)


def _linking_catalog(observed):
    async def catalog_call(method, params):
        observed.setdefault("links", []).append(params.get("input_receipt_id"))
        return {"directed_input": {"id": 31, "input_receipt": {"id": params["input_receipt_id"], "status": "delivered"}}}

    return catalog_call


def test_directed_input_to_a_busy_target_arrives_after_its_current_tool_call(monkeypatch):
    """A coworker reads a message between tasks: STEER, not wait for the turn to end."""

    observed = {"intents": []}

    async def create_input_response(**kwargs):
        observed["intents"].append((kwargs["body"].intent, kwargs["body"].client_request_id))
        return SimpleNamespace(outcome="delivered", live_input_id="steer-receipt")

    _patch_busy(monkeypatch)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", _linking_catalog(observed))
    asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000051"), device_name="cinder"),
            target_session=_busy_target(UUID("00000000-0000-0000-0000-000000000052")),
            directed_input={"id": 31, "text": "lint is red on main"},
        )
    )

    assert observed["intents"] == [("steer", "directed-input-31-steer")]
    assert observed["links"] == ["steer-receipt"]


def test_a_refused_peer_steer_falls_back_to_a_durable_send(monkeypatch):
    """The turn ended between observation and steer: the message is queued, never dropped."""

    observed = {"intents": []}

    async def create_input_response(**kwargs):
        observed["intents"].append(kwargs["body"].intent)
        if kwargs["body"].intent == "steer":
            raise HTTPException(status_code=409, detail={"code": "turn_ended", "delivery_status": "failed"})
        return SimpleNamespace(outcome="queued", live_input_id="queue-receipt")

    _patch_busy(monkeypatch)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", _linking_catalog(observed))
    asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000053")),
            target_session=_busy_target(UUID("00000000-0000-0000-0000-000000000054")),
            directed_input={"id": 31, "text": "lint is red on main"},
        )
    )

    assert observed["intents"] == ["steer", "follow_up"]
    assert observed["links"] == ["queue-receipt"]


def test_an_unknown_peer_steer_outcome_is_not_sent_twice(monkeypatch):
    observed = {"intents": []}

    async def create_input_response(**kwargs):
        observed["intents"].append(kwargs["body"].intent)
        raise HTTPException(status_code=502, detail={"code": "delivery_unknown"})

    async def receipt_for(owner_id, target_session, client_request_id):
        observed["lookup"] = client_request_id
        return "steer-receipt"

    _patch_busy(monkeypatch)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_receipt_for", receipt_for)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", _linking_catalog(observed))
    asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000055")),
            target_session=_busy_target(UUID("00000000-0000-0000-0000-000000000056")),
            directed_input={"id": 31, "text": "lint is red on main"},
        )
    )

    assert observed["intents"] == ["steer"]
    assert observed["lookup"] == "directed-input-31-steer"
    assert observed["links"] == ["steer-receipt"]


def test_a_busy_target_that_cannot_steer_gets_a_durable_send(monkeypatch):
    observed = {"intents": []}

    async def create_input_response(**kwargs):
        observed["intents"].append(kwargs["body"].intent)
        return SimpleNamespace(outcome="queued", live_input_id="queue-receipt")

    _patch_busy(monkeypatch, steerable=False)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", _linking_catalog(observed))
    asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000057")),
            target_session=_busy_target(UUID("00000000-0000-0000-0000-000000000058"), provider="opencode"),
            directed_input={"id": 31, "text": "lint is red on main"},
        )
    )

    assert observed["intents"] == ["follow_up"]


def test_an_unexpected_peer_steer_error_is_not_sent_twice(monkeypatch):
    observed = {"intents": []}

    async def create_input_response(**kwargs):
        observed["intents"].append(kwargs["body"].intent)
        raise RuntimeError("control channel dropped mid-steer")

    async def receipt_for(owner_id, target_session, client_request_id):
        observed["lookup"] = client_request_id
        return None

    _patch_busy(monkeypatch)
    monkeypatch.setattr("zerg.routers.session_chat._create_catalog_session_input_response", create_input_response)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_receipt_for", receipt_for)
    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", _linking_catalog(observed))
    directed_input = {"id": 31, "text": "lint is red on main"}
    response = asyncio.run(
        _attempt_directed_input_delivery(
            owner_id=7,
            sender_session=SimpleNamespace(id=UUID("00000000-0000-0000-0000-000000000059")),
            target_session=_busy_target(UUID("00000000-0000-0000-0000-000000000060")),
            directed_input=directed_input,
        )
    )

    assert observed["intents"] == ["steer"]
    assert observed["lookup"] == "directed-input-31-steer"
    assert response is directed_input
