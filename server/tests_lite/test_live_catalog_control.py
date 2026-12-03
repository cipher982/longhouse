from __future__ import annotations

import asyncio
import json
import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from uuid import uuid4

import pytest
from cryptography.fernet import Fernet
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import zerg.database as database_module
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.fact_reducer import ReducerFact
from zerg.catalogd.fact_reducer import canonical_evidence_hash
from zerg.catalogd.fact_reducer import reduce_fact_batch
from zerg.database import initialize_live_database
from zerg.database import make_live_engine
from zerg.database import make_sessionmaker
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveUser
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.routers.session_chat import PauseRequestResponseRequest
from zerg.routers.session_chat import SessionInputRequest
from zerg.routers.session_chat import _create_session_input_response
from zerg.routers.session_chat import _respond_to_live_pause_request
from zerg.services.live_control_catalog import live_control_capability_available
from zerg.services.live_control_catalog import live_session_input_block_reason
from zerg.services.live_control_catalog import load_live_control_session
from zerg.services.live_control_catalog import run_live_catalog_input_recovery_loop
from zerg.services.live_control_catalog import wake_next_live_catalog_input
from zerg.services.live_session_inputs import upsert_live_input_receipt
from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
from zerg.services.managed_control_dispatcher import ManagedControlDispatchResult
from zerg.services.session_kernel_projection import session_lock_scope_id
from zerg.services.session_locks import session_lock_manager


def _seed_live_control(db, *, provider: str = "codex"):
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    thread_id = uuid4()
    run_id = uuid4()
    db.add(LiveUser(id=7, email="owner@example.com", is_active=True))
    contract = contract_for_provider(provider)
    assert contract is not None
    capabilities = contract.connection_capabilities
    db.add(
        LiveSessionCatalog(
            session_id=str(session_id),
            provider=provider,
            environment="production",
            project="longhouse",
            device_id="cinder",
            cwd="/workspace/longhouse",
            started_at=now,
            last_activity_at=now,
            primary_thread_id=str(thread_id),
            created_at=now,
            updated_at=now,
        )
    )
    db.add(
        LiveSession(
            session_id=str(session_id),
            owner_id="7",
            provider=provider,
            device_id="cinder",
            state="attached",
            started_at=now,
            last_seen_at=now,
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
            host_id="cinder",
            cwd="/workspace/longhouse",
            launch_origin="longhouse_spawned",
            started_at=now,
        )
    )
    db.add(
        LiveSessionConnection(
            run_id=str(run_id),
            control_plane=contract.control_plane,
            acquisition_kind="spawned_control",
            state="attached",
            device_id="cinder",
            can_send_input=capabilities["can_send_input"],
            can_interrupt=capabilities["can_interrupt"],
            can_terminate=capabilities["can_terminate"],
            acquired_at=now,
            last_health_at=now,
        )
    )
    db.commit()
    return session_id


def _seed_canonical_idle_facts(db, session_id):
    now = datetime.now(timezone.utc)
    run = db.query(LiveSessionRun).filter(LiveSessionRun.ended_at.is_(None)).one()
    connection = db.query(LiveSessionConnection).filter(LiveSessionConnection.run_id == run.id).one()
    provider = db.query(LiveSessionCatalog.provider).filter(LiveSessionCatalog.session_id == str(session_id)).one()[0]
    connection.adapter_connection_id = f"connection-{session_id}"
    connection.lease_generation = f"lease-{session_id}"
    db.flush()
    activity = {
        "authority_class": "provider_runtime",
        "provider": provider,
        "session_id": str(session_id),
        "run_id": str(run.id),
        "kind": "idle",
        "raw_kind": "idle",
        "source": "provider_runtime",
        "observed_at": now.isoformat(),
        "valid_until": (now + timedelta(minutes=2)).isoformat(),
    }
    control = {
        "authority_class": "provider_control",
        "provider": provider,
        "session_id": str(session_id),
        "run_id": str(run.id),
        "connection_id": connection.adapter_connection_id,
        "lease_generation": connection.lease_generation,
        "granted_operations": ["send_input"],
        "state": "attached",
        "lease_ttl_ms": 120_000,
        "source": "provider_control",
        "observed_at": now.isoformat(),
    }
    reduce_fact_batch(
        db.connection(),
        [
            ReducerFact(
                family="activity",
                subject_key=f"run:{run.id}",
                source="provider_runtime",
                source_epoch=str(run.id),
                source_seq=1,
                dedupe_key="c" * 64,
                evidence_hash=canonical_evidence_hash(activity),
                value=activity,
                observed_at=now,
                session_id=str(session_id),
                valid_until=now + timedelta(minutes=2),
            ),
            ReducerFact(
                family="control",
                subject_key=f"connection:{connection.adapter_connection_id}:{connection.lease_generation}",
                source="provider_control",
                source_epoch=connection.lease_generation,
                source_seq=1,
                dedupe_key="d" * 64,
                evidence_hash=canonical_evidence_hash(control),
                value=control,
                observed_at=now,
                session_id=str(session_id),
                valid_until=now + timedelta(minutes=2),
            ),
        ],
        received_at=now,
    )
    db.commit()


def test_live_control_projection_never_needs_archive_models(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)
        session = load_live_control_session(db, session_id)
        assert session is not None
        assert session.id == session_id
        assert session.device_id == "cinder"
        assert live_control_capability_available(db, session_id=session_id, capability="send") is True
        assert live_control_capability_available(db, session_id=session_id, capability="interrupt") is True
        connection = db.query(LiveSessionConnection).one()
        connection.state = "degraded"
        db.commit()
        assert live_control_capability_available(db, session_id=session_id, capability="send") is False
        assert live_control_capability_available(db, session_id=session_id, capability="interrupt") is False
        assert live_control_capability_available(db, session_id=session_id, capability="terminate") is False

        # Missing renewal evidence is fail-closed during rollout. Creation now
        # stamps health, but legacy rows stay read-only until the next renewal.
        connection.state = "attached"
        connection.last_health_at = None
        db.commit()
        assert live_control_capability_available(db, session_id=session_id, capability="send") is False


def test_live_control_grant_never_uses_stale_or_observe_only_run(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live-run-isolation.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)
        thread = db.query(LiveSessionThread).one()
        old_run = db.query(LiveSessionRun).one()
        assert live_control_capability_available(db, session_id=session_id, capability="send") is True

        # A newer open run is authoritative even before its connection arrives;
        # the prior run must not authorize a command for it.
        now = datetime.now(timezone.utc)
        newer_run = LiveSessionRun(
            id=str(uuid4()),
            thread_id=thread.id,
            provider="codex",
            host_id="cinder",
            cwd="/workspace/longhouse",
            launch_origin="longhouse_continued",
            started_at=now,
        )
        db.add(newer_run)
        db.commit()
        assert live_control_capability_available(db, session_id=session_id, capability="send") is False
        db.add(
            LiveSessionConnection(
                run_id=newer_run.id,
                control_plane="log_tail",
                acquisition_kind="observe_only",
                state="attached",
                device_id="cinder",
                can_send_input=1,
                acquired_at=now,
                last_health_at=now,
            )
        )
        old_run.ended_at = now
        db.commit()
        assert live_control_capability_available(db, session_id=session_id, capability="send") is False


def test_catalog_input_block_reason_uses_disposition_and_latest_run_not_legacy_runtime():
    session = SimpleNamespace(
        closed_at=None,
        ended_at=datetime.now(timezone.utc),
        catalog_facts={
            "runtime": {"terminal_state": "session_ended"},
            "latest_run": {"ended_at": None},
        },
    )

    for legacy_terminal in ("session_ended", "process_gone", "host_expired"):
        session.catalog_facts["runtime"]["terminal_state"] = legacy_terminal
        assert live_session_input_block_reason(None, session) is None

    session.catalog_facts["latest_run"]["ended_at"] = datetime.now(timezone.utc).isoformat()
    assert live_session_input_block_reason(None, session) == "run_ended"

    session.catalog_facts["runtime"]["terminal_state"] = "user_closed"
    assert live_session_input_block_reason(None, session) == "session_closed"


@pytest.mark.asyncio
async def test_catalog_input_recovery_uses_background_read_budget(monkeypatch):
    calls = []

    class FakeCatalogClient:
        async def call(self, method, params, *, timeout_seconds):
            calls.append((method, params, timeout_seconds))
            return {"session_ids": []}

    sleep_count = 0

    async def fake_sleep(_interval):
        nonlocal sleep_count
        sleep_count += 1
        if sleep_count > 1:
            raise asyncio.CancelledError

    monkeypatch.setattr("zerg.services.live_control_catalog.asyncio.sleep", fake_sleep)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: FakeCatalogClient())

    with pytest.raises(asyncio.CancelledError):
        await run_live_catalog_input_recovery_loop()

    assert calls == [("session.input.queued.list.v2", {"limit": 100}, 5.0)]


@pytest.mark.asyncio
async def test_hot_pause_request_is_answerable_before_archive_convergence(tmp_path, monkeypatch):
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore

    engine = make_live_engine(f"sqlite:///{tmp_path / 'live-pause.db'}")
    initialize_live_database(engine)
    initialize_catalog_schema(engine)
    factory = make_sessionmaker(engine)
    catalog_store = CatalogStore(engine)

    class CatalogClient:
        async def call(self, method, params, **_kwargs):
            if method == "interaction.list.v2":
                return catalog_store.list_interactions(**params)
            if method == "interaction.resolve.v2":
                payload = {**params, "resolved_at": datetime.fromisoformat(params["resolved_at"])}
                return catalog_store.resolve_interaction(**payload)
            raise AssertionError(method)

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: CatalogClient())
    pause_id = str(uuid4())
    request_key = "codex:runtime:request-1"
    with factory() as db:
        session_id = _seed_live_control(db)
        session = load_live_control_session(db, session_id)
        assert session is not None
        db.add(
            LiveRuntimeState(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                provider="codex",
                device_id="cinder",
                phase="blocked",
                phase_source="codex_bridge",
                timeline_anchor_at=datetime.now(timezone.utc),
                runtime_version=1,
                pending_interaction_id=request_key,
                pending_interaction_kind="structured_question",
                pending_interaction_opened_at=datetime.now(timezone.utc),
                pending_interaction_updated_at=datetime.now(timezone.utc),
                pending_interaction_can_respond=1,
                pending_interaction_projection_json={
                    "id": pause_id,
                    "request_key": request_key,
                    "session_id": str(session_id),
                    "runtime_key": f"codex:{session_id}",
                    "kind": "structured_question",
                    "status": "pending",
                    "provider": "codex",
                    "can_respond": True,
                    "questions": [{"id": "choice", "question": "Choose", "options": []}],
                },
            )
        )
        db.commit()

        async def fake_answer(**kwargs):
            assert kwargs["request_key"] == request_key
            return SimpleNamespace(ok=True, response_data={"status": "resolved"}, error=None, exit_code=0)

        monkeypatch.setattr("zerg.routers.session_chat.answer_pause_request_on_managed_local_session", fake_answer)
        response = await _respond_to_live_pause_request(
            source_session=session,
            owner_id=7,
            pause_request_id=pause_id,
            body=PauseRequestResponseRequest(decision="answer", answers={"choice": "fast"}),
            db=db,
        )
        assert response.status == "resolved"
        db.expire_all()
        state = db.query(LiveRuntimeState).one()
        assert state.pending_interaction_id is None
        assert state.pending_interaction_projection_json is None


@pytest.mark.asyncio
async def test_catalog_input_dispatches_and_projects_live_receipt_only(tmp_path, monkeypatch):
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore

    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    initialize_catalog_schema(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)
        # A dispatch needs an observed turn boundary; without one the router
        # parks a durable receipt instead of handing the text to a provider
        # whose turn state is unknown.
        _seed_canonical_idle_facts(db, session_id)

    monkeypatch.setattr(database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr(database_module, "get_live_write_session_factory", lambda: factory)
    catalog_store = CatalogStore(engine)

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            if method == "session.input.receipt.read.v2":
                return catalog_store.read_input_receipt(**params)
            if method == "session.input.receipt.upsert.v2":
                receipt = dict(params["receipt"])
                if receipt["expires_at"] is not None:
                    receipt["expires_at"] = datetime.fromisoformat(receipt["expires_at"])
                return catalog_store.upsert_input_receipt(receipt=receipt)
            if method == "session.input.finish.v2":
                return catalog_store.finish_queued_input(**params)
            if method == "session.input.recent.list.v2":
                return catalog_store.list_recent_input_receipts(**params)
            if method == "session.input.activity.read.v2":
                return catalog_store.read_session_activity(**params)
            if method == "session.read.v2":
                return catalog_store.read_session(**params)
            raise AssertionError(method)

    import zerg.services.managed_control_dispatcher as dispatcher
    import zerg.services.session_chat_impl as chat_impl

    async def fake_dispatch(**_kwargs):
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            # The Machine Agent read back the transcript row the send became.
            data={"exit_code": 0, "turn_id": "turn-1", "transcript_event_id": "row-1"},
            command_id="managed-control:direct",
        )

    monkeypatch.setattr(dispatcher, "dispatch_managed_control_command", fake_dispatch)
    monkeypatch.setattr(chat_impl, "_schedule_catalog_lock_release", lambda **_kwargs: None)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _CatalogClient())
    monkeypatch.setattr(
        "zerg.services.catalog_read_gateway.session_snapshot",
        lambda value, *, owner_id: catalog_store.read_session(session_id=value, owner_id=owner_id),
    )

    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    with factory() as db:
        session = load_live_control_session_snapshot(session_id, owner_id=7)
        assert session is not None
        response = await _create_session_input_response(
            source_session=session,
            owner_id=7,
            body=SessionInputRequest(text="keep the hot loop alive", client_request_id="catalog-control-1"),
            db=db,
        )

    assert response.outcome == "sent"
    assert response.input_id is None
    with factory() as db:
        receipt = db.query(LiveSessionInputReceipt).one()
        assert receipt.status == "delivered"
        assert receipt.client_request_id == "catalog-control-1"
        assert receipt.archive_session_input_id is None
        # Linked by identity at delivery, before any transcript batch arrives.
        assert receipt.durable_event_id == "row-1"
        # A late result for this command could still name the row.
        assert receipt.control_command_id == "managed-control:direct"


@pytest.mark.asyncio
async def test_catalog_runtime_restarting_replay_keeps_operation_id_and_dispatches_once(tmp_path, monkeypatch):
    """A pending restart is retryable, but same-ID replays cannot dispatch twice."""
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore

    engine = make_live_engine(f"sqlite:///{tmp_path / 'runtime-restarting-input.db'}")
    initialize_live_database(engine)
    initialize_catalog_schema(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)
        # A dispatch needs an observed turn boundary; without one the router
        # parks a durable receipt instead of handing the text to a provider
        # whose turn state is unknown.
        _seed_canonical_idle_facts(db, session_id)

    monkeypatch.setattr(database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr(database_module, "get_live_write_session_factory", lambda: factory)
    catalog_store = CatalogStore(engine)

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            if method == "session.input.receipt.read.v2":
                return catalog_store.read_input_receipt(**params)
            if method == "session.input.receipt.upsert.v2":
                receipt = dict(params["receipt"])
                if receipt["expires_at"] is not None:
                    receipt["expires_at"] = datetime.fromisoformat(receipt["expires_at"])
                return catalog_store.upsert_input_receipt(receipt=receipt)
            if method == "session.input.finish.v2":
                return catalog_store.finish_queued_input(**params)
            if method == "session.input.recent.list.v2":
                return catalog_store.list_recent_input_receipts(**params)
            if method == "session.input.activity.read.v2":
                return catalog_store.read_session_activity(**params)
            raise AssertionError(method)

    class _Runtime:
        def __init__(self):
            self.calls = 0

        async def try_admit(self, *, path):
            del path
            self.calls += 1
            if self.calls == 1:
                return False, {
                    "code": "runtime_restarting",
                    "message": "Runtime is restarting",
                    "runtime_epoch": "epoch-1",
                    "retryable": True,
                }
            return True, {"runtime_epoch": "epoch-1"}

        async def release(self):
            return None

    runtime = _Runtime()
    entered_provider = asyncio.Event()
    release_provider = asyncio.Event()
    commands: list[dict[str, object]] = []

    import zerg.routers.session_chat as chat_router
    import zerg.services.managed_control_dispatcher as dispatcher
    import zerg.services.runtime_admission as admission_module
    import zerg.services.session_chat_impl as chat_impl

    ambiguous = {"value": False}

    async def fake_dispatch(**kwargs):
        commands.append(dict(kwargs))
        if ambiguous["value"]:
            return ManagedControlDispatchResult(
                ok=False,
                transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
                error="control response was lost",
                failure_reason="indeterminate",
            )
        entered_provider.set()
        await release_provider.wait()
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            data={"exit_code": 0, "turn_id": "turn-1"},
        )

    monkeypatch.setattr(admission_module, "runtime_admission", lambda: runtime)
    monkeypatch.setattr(dispatcher, "dispatch_managed_control_command", fake_dispatch)
    # Keep the existing session lock held through receipt finish so the
    # concurrent replay exercises the actual single-flight boundary.
    claim_started = asyncio.Event()
    allow_claim = asyncio.Event()
    mark_calls = {"count": 0}
    original_mark = chat_router._set_catalog_live_receipt_error

    async def mark_receipt_error(**kwargs):
        mark_calls["count"] += 1
        if mark_calls["count"] == 2:
            claim_started.set()
            await allow_claim.wait()
        return await original_mark(**kwargs)

    monkeypatch.setattr(chat_router, "_set_catalog_live_receipt_error", mark_receipt_error)
    monkeypatch.setattr(chat_impl, "_schedule_catalog_lock_release", lambda **_kwargs: None)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _CatalogClient())
    monkeypatch.setattr(
        "zerg.services.catalog_read_gateway.session_snapshot",
        lambda value, *, owner_id: catalog_store.read_session(session_id=value, owner_id=owner_id),
    )

    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    request_id = "runtime-restarting-replay-1"
    with factory() as db:
        session = load_live_control_session_snapshot(session_id, owner_id=7)
        assert session is not None
        with pytest.raises(HTTPException) as refused:
            await _create_session_input_response(
                source_session=session,
                owner_id=7,
                body=SessionInputRequest(text="late drain", client_request_id=request_id),
                db=db,
            )
        assert refused.value.status_code == 503
        assert refused.value.detail["error_code"] == "runtime_restarting"

    with factory() as db:
        receipt = db.query(LiveSessionInputReceipt).one()
        original_delivery_request_id = receipt.delivery_request_id
        assert receipt.status == "delivering"
        assert json.loads(receipt.error_json)["code"] == "runtime_restarting"
        assert original_delivery_request_id

    with factory() as db:
        first_replay = asyncio.create_task(
            _create_session_input_response(
                source_session=session,
                owner_id=7,
                body=SessionInputRequest(text="late drain", client_request_id=request_id),
                db=db,
            )
        )
        await claim_started.wait()
        second_replay = asyncio.create_task(
            _create_session_input_response(
                source_session=session,
                owner_id=7,
                body=SessionInputRequest(text="late drain", client_request_id=request_id),
                db=db,
            )
        )
        with pytest.raises(HTTPException) as concurrent_refusal:
            await asyncio.wait_for(second_replay, timeout=1)
        assert concurrent_refusal.value.status_code == 409
        assert concurrent_refusal.value.detail["error_code"] == "input_dispatch_in_flight"
        assert len(commands) == 0
        allow_claim.set()
        await entered_provider.wait()
        assert len(commands) == 1
        release_provider.set()
        first_response = await first_replay
        assert first_response.outcome == "sent"

        await session_lock_manager.release(
            session_lock_scope_id(session_id),
            str(original_delivery_request_id),
        )
        duplicate_response = await _create_session_input_response(
            source_session=session,
            owner_id=7,
            body=SessionInputRequest(text="late drain", client_request_id=request_id),
            db=db,
        )
        assert duplicate_response.outcome == "sent"

    assert len(commands) == 1
    assert commands[0]["request_id"] == original_delivery_request_id
    with factory() as db:
        receipt = db.query(LiveSessionInputReceipt).one()
        assert receipt.status == "delivered"
        assert receipt.delivery_request_id == original_delivery_request_id

    ambiguous["value"] = True
    with factory() as db:
        with pytest.raises(HTTPException) as uncertain:
            await _create_session_input_response(
                source_session=session,
                owner_id=7,
                body=SessionInputRequest(text="uncertain", client_request_id="uncertain-1"),
                db=db,
            )
        assert uncertain.value.status_code == 502
        assert uncertain.value.detail["error_code"] == "delivery_unknown"
        replayed_unknown = await _create_session_input_response(
            source_session=session,
            owner_id=7,
            body=SessionInputRequest(text="uncertain", client_request_id="uncertain-1"),
            db=db,
        )
        assert replayed_unknown.outcome == "unknown"
    assert len(commands) == 2


@pytest.mark.asyncio
async def test_pi_auto_and_queue_inputs_use_one_immediate_native_send_path(tmp_path, monkeypatch):
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore

    engine = make_live_engine(f"sqlite:///{tmp_path / 'pi-live.db'}")
    initialize_live_database(engine)
    initialize_catalog_schema(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db, provider="pi")
        _seed_canonical_idle_facts(db, session_id)

    monkeypatch.setattr(database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr(database_module, "get_live_write_session_factory", lambda: factory)
    catalog_store = CatalogStore(engine)
    commands: list[dict[str, object]] = []

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            if method == "session.input.receipt.read.v2":
                return catalog_store.read_input_receipt(**params)
            if method == "session.input.receipt.upsert.v2":
                receipt = dict(params["receipt"])
                if receipt["expires_at"] is not None:
                    receipt["expires_at"] = datetime.fromisoformat(receipt["expires_at"])
                return catalog_store.upsert_input_receipt(receipt=receipt)
            if method == "session.input.finish.v2":
                return catalog_store.finish_queued_input(**params)
            if method == "session.input.recent.list.v2":
                return catalog_store.list_recent_input_receipts(**params)
            if method == "session.input.activity.read.v2":
                return catalog_store.read_session_activity(**params)
            if method == "session.read.v2":
                return catalog_store.read_session(**params)
            raise AssertionError(method)

    import zerg.services.managed_control_dispatcher as dispatcher

    class _Registry:
        def supports(self, **_kwargs):
            return True

    async def fake_dispatch(**kwargs):
        commands.append(kwargs)
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            # Pi's extension read back the session entry each send became.
            data={"exit_code": 0, "transcript_event_id": f"entry-{len(commands)}"},
        )

    monkeypatch.setattr(dispatcher, "dispatch_managed_control_command", fake_dispatch)
    monkeypatch.setattr(dispatcher, "get_machine_control_channel_registry", lambda: _Registry())
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _CatalogClient())
    monkeypatch.setattr(
        "zerg.services.catalog_read_gateway.session_snapshot",
        lambda value, *, owner_id: catalog_store.read_session(session_id=value, owner_id=owner_id),
    )

    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    with factory() as db:
        session = load_live_control_session_snapshot(session_id, owner_id=7)
        assert session is not None
        auto = await _create_session_input_response(
            source_session=session,
            owner_id=7,
            body=SessionInputRequest(text="native idle send", client_request_id="pi-auto"),
            db=db,
        )
        # The direct send holds the one per-session lock until the turn it
        # started reaches a terminal phase, so a second SEND is ordered behind
        # it. Releasing here is what the terminal watcher does after the turn
        # ends, which is what lets the next one dispatch.
        await session_lock_manager.release(session_lock_scope_id(session_id))
        queued = await _create_session_input_response(
            source_session=session,
            owner_id=7,
            body=SessionInputRequest(text="native busy queue", intent="follow_up", client_request_id="pi-queue"),
            db=db,
        )

    assert auto.outcome == "sent"
    assert queued.outcome == "sent"
    assert [command["command_type"] for command in commands] == ["session.send_text", "session.send_text"]
    assert [command["payload"]["text"] for command in commands] == ["native idle send", "native busy queue"]
    with factory() as db:
        receipts = db.query(LiveSessionInputReceipt).order_by(LiveSessionInputReceipt.created_at.asc()).all()
        assert [receipt.status for receipt in receipts] == ["delivered", "delivered"]
        assert [receipt.intent for receipt in receipts] == ["auto", "follow_up"]
        # Each linked by identity at delivery, before any transcript batch arrives.
        assert [receipt.durable_event_id for receipt in receipts] == ["entry-1", "entry-2"]


@pytest.mark.asyncio
@pytest.mark.parametrize("indeterminate", [False, True])
async def test_catalog_terminal_wake_dispatches_next_live_receipt(tmp_path, monkeypatch, indeterminate):
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore

    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    initialize_catalog_schema(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)
        now = datetime.now(timezone.utc)
        db.add(
            LiveRuntimeState(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                provider="codex",
                device_id="cinder",
                phase="thinking",
                phase_source="test",
                timeline_anchor_at=now,
                runtime_version=1,
                updated_at=now,
            )
        )
        upsert_live_input_receipt(
            db,
            owner_id=7,
            session_id=session_id,
            provider="codex",
            text="queued after the current turn",
            intent="auto",
            status="queued",
            client_request_id="queued-1",
        )
        db.commit()
        _seed_canonical_idle_facts(db, session_id)

    catalog_store = CatalogStore(engine)

    class _CatalogClient:
        async def call(self, method, params, **_kwargs):
            if method == "session.input.claim.v2":
                return catalog_store.claim_queued_input(**params)
            if method == "session.input.finish.v2":
                return catalog_store.finish_queued_input(**params)
            raise AssertionError(method)

    import zerg.services.managed_control_dispatcher as dispatcher
    import zerg.services.session_chat_impl as chat_impl

    dispatch_count = 0

    async def fake_dispatch(**_kwargs):
        nonlocal dispatch_count
        dispatch_count += 1
        if indeterminate:
            return ManagedControlDispatchResult(
                ok=False,
                transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
                error="provider acknowledgement lost",
                failure_kind="transport",
                failure_reason="indeterminate",
            )
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            data={"exit_code": 0, "turn_id": "turn-queued", "transcript_event_id": "row-queued"},
            command_id="managed-control:queued",
        )

    monkeypatch.setattr(dispatcher, "dispatch_managed_control_command", fake_dispatch)
    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: _CatalogClient())
    monkeypatch.setattr(chat_impl, "_schedule_catalog_lock_release", lambda **_kwargs: None)

    assert await wake_next_live_catalog_input(session_id) is (not indeterminate)
    with factory() as db:
        receipt = db.query(LiveSessionInputReceipt).one()
        assert receipt.status == ("delivering" if indeterminate else "delivered")
        assert receipt.delivery_request_id
        # The row the Machine Agent read back links the queued send by identity.
        assert receipt.durable_event_id == (None if indeterminate else "row-queued")
        assert receipt.control_command_id == (None if indeterminate else "managed-control:queued")
    if indeterminate:
        assert await wake_next_live_catalog_input(session_id) is False
        assert dispatch_count == 1, "a lost ACK must not cause a second provider delivery"


@pytest.mark.asyncio
async def test_catalog_lock_timeout_releases_and_attempts_queue_recovery(tmp_path, monkeypatch):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)

    import zerg.services.live_control_catalog as live_control
    import zerg.services.session_chat_impl as chat_impl
    from zerg.services.session_kernel_projection import session_lock_scope_id
    from zerg.services.session_locks import session_lock_manager

    request_id = "timeout-holder"
    scope = session_lock_scope_id(session_id)
    assert await session_lock_manager.acquire(session_id=scope, holder=request_id, ttl_seconds=300)
    wakes: list[str] = []

    async def fake_wake(value):
        wakes.append(str(value))
        return False

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: object())
    monkeypatch.setattr(chat_impl, "MANAGED_LOCAL_LOCK_RELEASE_TIMEOUT_SECS", 0)
    monkeypatch.setattr(live_control, "wake_next_live_catalog_input", fake_wake)

    await chat_impl._release_catalog_lock_after_terminal(
        session_id=session_id,
        lock_scope_id=scope,
        request_id=request_id,
        dispatched_at=datetime.now(timezone.utc),
    )

    assert await session_lock_manager.get_lock_info(scope) is None
    assert wakes == [str(session_id)]


@pytest.mark.asyncio
async def test_catalog_lock_watcher_survives_transient_catalog_timeout(tmp_path, monkeypatch):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)

    import zerg.services.live_control_catalog as live_control
    import zerg.services.session_chat_impl as chat_impl
    from zerg.services.session_kernel_projection import session_lock_scope_id
    from zerg.services.session_locks import session_lock_manager

    request_id = "transient-timeout-holder"
    scope = session_lock_scope_id(session_id)
    dispatched_at = datetime.now(timezone.utc)
    observed_at = dispatched_at + timedelta(milliseconds=1)
    assert await session_lock_manager.acquire(session_id=scope, holder=request_id, ttl_seconds=300)

    class _CatalogClient:
        calls = 0

        async def call(self, method, params, **_kwargs):
            assert method == "session.read.v2"
            assert params == {"session_id": str(session_id)}
            self.calls += 1
            if self.calls == 1:
                raise CatalogUnavailable("transient deadline")
            return {
                "facts": {
                    "runtime": {
                        "phase": "idle",
                        "phase_started_at": observed_at.isoformat(),
                    }
                }
            }

    catalog = _CatalogClient()
    wakes: list[str] = []

    async def fake_wake(value):
        wakes.append(str(value))
        return False

    async def no_wait(_seconds):
        return None

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(chat_impl.asyncio, "sleep", no_wait)
    monkeypatch.setattr(live_control, "wake_next_live_catalog_input", fake_wake)

    await chat_impl._release_catalog_lock_after_terminal(
        session_id=session_id,
        lock_scope_id=scope,
        request_id=request_id,
        dispatched_at=dispatched_at,
    )

    assert catalog.calls == 2
    assert await session_lock_manager.get_lock_info(scope) is None
    assert wakes == [str(session_id)]


@pytest.mark.asyncio
async def test_catalog_lock_watcher_survives_catalog_read_lane_full(tmp_path, monkeypatch):
    """A busy catalog is a remote error, not an outage; it must not strand the SEND lock."""

    from types import SimpleNamespace

    from zerg.catalogd.client import CatalogRemoteError

    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)

    import zerg.services.live_control_catalog as live_control
    import zerg.services.session_chat_impl as chat_impl
    from zerg.services.session_kernel_projection import session_lock_scope_id
    from zerg.services.session_locks import session_lock_manager

    request_id = "lane-full-holder"
    scope = session_lock_scope_id(session_id)
    dispatched_at = datetime.now(timezone.utc)
    observed_at = dispatched_at + timedelta(milliseconds=1)
    assert await session_lock_manager.acquire(session_id=scope, holder=request_id, ttl_seconds=300)

    class _CatalogClient:
        calls = 0

        async def call(self, method, params, **_kwargs):
            self.calls += 1
            if self.calls == 1:
                raise CatalogRemoteError(
                    SimpleNamespace(
                        message="catalog read lane is full",
                        code="overloaded",
                        retryable=True,
                        retry_after_ms=None,
                        details=None,
                    )
                )
            return {"facts": {"runtime": {"phase": "idle", "phase_started_at": observed_at.isoformat()}}}

    catalog = _CatalogClient()
    wakes: list[str] = []

    async def fake_wake(value):
        wakes.append(str(value))
        return False

    async def no_wait(_seconds):
        return None

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(chat_impl.asyncio, "sleep", no_wait)
    monkeypatch.setattr(live_control, "wake_next_live_catalog_input", fake_wake)

    await chat_impl._release_catalog_lock_after_terminal(
        session_id=session_id,
        lock_scope_id=scope,
        request_id=request_id,
        dispatched_at=dispatched_at,
    )

    assert catalog.calls == 2
    assert await session_lock_manager.get_lock_info(scope) is None
    assert wakes == [str(session_id)]


@pytest.mark.asyncio
async def test_catalog_lock_watcher_releases_when_fast_turn_updates_last_runtime_signal_at(tmp_path, monkeypatch):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    with factory() as db:
        session_id = _seed_live_control(db)

    import zerg.services.live_control_catalog as live_control
    import zerg.services.session_chat_impl as chat_impl
    from zerg.services.session_kernel_projection import session_lock_scope_id
    from zerg.services.session_locks import session_lock_manager

    request_id = "fast-turn-holder"
    scope = session_lock_scope_id(session_id)
    dispatched_at = datetime.now(timezone.utc)
    prior_idle_at = dispatched_at - timedelta(milliseconds=500)
    latest_signal_at = dispatched_at + timedelta(milliseconds=10)
    assert await session_lock_manager.acquire(session_id=scope, holder=request_id, ttl_seconds=300)

    class _CatalogClient:
        calls = 0

        async def call(self, method, params, **_kwargs):
            assert method == "session.read.v2"
            assert params == {"session_id": str(session_id)}
            self.calls += 1
            return {
                "facts": {
                    "runtime": {
                        "phase": "idle",
                        "phase_started_at": prior_idle_at.isoformat(),
                        "last_runtime_signal_at": latest_signal_at.isoformat(),
                    }
                }
            }

    catalog = _CatalogClient()
    wakes: list[str] = []

    async def fake_wake(value):
        wakes.append(str(value))
        return False

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(live_control, "wake_next_live_catalog_input", fake_wake)

    await chat_impl._release_catalog_lock_after_terminal(
        session_id=session_id,
        lock_scope_id=scope,
        request_id=request_id,
        dispatched_at=dispatched_at,
    )

    assert catalog.calls == 1
    assert await session_lock_manager.get_lock_info(scope) is None
    assert wakes == [str(session_id)]
