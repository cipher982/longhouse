"""Run-scoped execution mode: seamless Helm <-> Console continuity on one session."""

from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest
from sqlalchemy import text
from sqlalchemy.orm import Session

from zerg.catalogd.schema import CONSOLE_RUN_ORIGIN_GENERATION
from zerg.catalogd.schema import RECEIPT_ORIGIN_GENERATION
from zerg.catalogd.schema import _reconcile_console_run_origins
from zerg.catalogd.schema import _reconcile_receipt_origins
from zerg.catalogd.schema import catalog_meta
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.services.live_catalog_launch import attach_live_catalog_control
from zerg.services.live_catalog_timeline import project_catalog_session_facts
from zerg.services.live_control_catalog import load_live_control_session
from zerg.services.machine_control_channel import MachineControlChannelRegistry
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.session_state_facts_projector import project_served_session_state_facts


def _make_store(tmp_path) -> tuple[CatalogStore, object]:
    from zerg.models.live_store import LiveUser

    engine = create_catalog_engine(f"sqlite:///{tmp_path / 'run-scoped.db'}")
    initialize_catalog_schema(engine)
    with Session(bind=engine) as orm:
        orm.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        orm.commit()
    return CatalogStore(engine), engine


def _seed_helm_session(
    store: CatalogStore,
    *,
    owner_id: int = 1,
    provider: str = "antigravity",
    device_id: str = "cinder",
    cwd: str = "/Users/davidrose/git/zerg",
    provider_session_id: str | None = None,
    source_path: str | None = None,
    permission_mode: str = "provider_local",
    ended: bool = True,
    now: datetime | None = None,
) -> dict[str, str]:
    now = now or datetime.now(UTC)
    session_id = str(uuid4())
    native_id = provider_session_id if provider_session_id is not None else str(uuid4())
    created = store.create_local_launch(
        launch={
            "owner_id": owner_id,
            "git_repo": None,
            "git_branch": None,
            "started_at": now,
            "expires_at": now + timedelta(minutes=15),
            "plan": {
                "session_id": session_id,
                "provider": provider,
                "provider_session_id": native_id or None,
                "device_id": device_id,
                "cwd": cwd,
                "project": "zerg",
                "display_name": "ai",
                "managed_session_name": f"{provider}-helm-1",
                "permission_mode": permission_mode,
                "launch_actor": "human_shell",
                "launch_surface": "terminal",
                "managed_transport": f"{provider}_helm_channel",
                "attach_command": "",
                "provider_config": {"permission_mode": permission_mode},
            },
        }
    )
    assert created.get("created") is True
    run_id = str(created["run_id"])

    with Session(bind=store.engine) as orm:
        run = orm.get(LiveSessionRun, run_id)
        assert run is not None
        thread_id = str(run.thread_id)
        if source_path:
            orm.add(
                LiveSessionThreadAlias(
                    thread_id=thread_id,
                    provider=provider,
                    alias_kind="source_path",
                    alias_value=source_path,
                    first_seen_at=now,
                    last_seen_at=now,
                )
            )
        if not native_id:
            orm.query(LiveSessionThreadAlias).filter(
                LiveSessionThreadAlias.thread_id == thread_id,
                LiveSessionThreadAlias.alias_kind == "provider_session_id",
            ).delete()
        from zerg.models.live_store import LiveLaunchReadiness
        from zerg.models.live_store import LiveSessionConnection
        from zerg.models.live_store import LiveSessionLaunchAttempt

        for launch_row in orm.query(LiveLaunchReadiness).filter(LiveLaunchReadiness.session_id == session_id).all():
            launch_row.state = "ready"
            launch_row.updated_at = now + timedelta(seconds=1)
        for attempt_row in orm.query(LiveSessionLaunchAttempt).filter(LiveSessionLaunchAttempt.session_id == session_id).all():
            attempt_row.state = "completed"
            attempt_row.updated_at = now + timedelta(seconds=1)
        if ended:
            run.ended_at = now + timedelta(seconds=5)
            run.exit_status = "user_closed"
            for conn in orm.query(LiveSessionConnection).filter(LiveSessionConnection.run_id == run_id).all():
                conn.state = "ended"
                conn.released_at = now + timedelta(seconds=5)
        orm.commit()

    return {
        "session_id": session_id,
        "thread_id": thread_id,
        "run_id": run_id,
        "provider_session_id": native_id,
    }


def _register_online_machine(monkeypatch, *, owner_id: int = 1, device_id: str = "cinder", capabilities: list[str]):
    import asyncio

    from zerg.services.machine_control_channel import MachineControlConnectionInfo
    from zerg.services.machine_control_channel import _MachineControlConnection

    registry = MachineControlChannelRegistry()
    now = datetime.now(UTC)
    info = MachineControlConnectionInfo(
        owner_id=owner_id,
        device_id=device_id,
        machine_name=device_id,
        engine_build="test",
        supports=frozenset(capabilities),
        provider_readiness={},
        connected_at=now,
        last_seen_at=now,
    )
    registry._connections[(owner_id, device_id)] = _MachineControlConnection(
        info=info,
        websocket=None,  # type: ignore[arg-type]
        send_lock=asyncio.Lock(),
    )
    monkeypatch.setattr("zerg.services.live_catalog_timeline.get_machine_control_channel_registry", lambda: registry)
    return registry


def test_ended_helm_projects_idle_composer_enabled_and_stays_in_history(tmp_path, monkeypatch):
    store, _engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_helm_session(store, provider="antigravity", device_id="cinder", ended=True, now=now)
    _register_online_machine(
        monkeypatch,
        owner_id=1,
        device_id="cinder",
        capabilities=["antigravity.turn_start", "antigravity.turn_interrupt"],
    )

    snapshot = store.read_session(session_id=ids["session_id"], owner_id=1)
    assert snapshot["found"] is True
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=now + timedelta(seconds=10),
        canonical_heads=snapshot.get("heads") or [],
        commit_seq=int(snapshot.get("commit_seq") or 0),
    )

    # Stays Helm + History until the user actually sends (no Open-sidebar flood),
    # while exposing a live composer with honest auto-approve posture notice.
    assert response.session_state.mode == "helm"
    assert response.session_state.working_set == "history"
    assert response.session_state.control.actions.start_turn.state == "available", (
        f"start_turn={response.session_state.control.actions.start_turn!r} "
        f"owner_id={snapshot['facts'].get('owner_id')!r} "
        f"resume={snapshot['facts'].get('resume')!r} "
        f"run={response.session_state.run!r}"
    )
    assert response.session_state.presentation.primary is not None
    assert response.session_state.presentation.primary.key == "idle"
    assert response.capabilities.composer_enabled is True
    assert response.capabilities.input_mode == "console"
    assert response.capabilities.can_start_turn is True
    assert response.capabilities.target_machine_name == "cinder"
    assert response.capabilities.target_machine_online is True
    assert response.capabilities.continuation_escalates_approval is True

    # An ended Helm session that already ran in explicit bypass mode does not escalate.
    bypass_ids = _seed_helm_session(
        store,
        provider="antigravity",
        device_id="cinder",
        permission_mode="bypass",
        ended=True,
        now=now,
    )
    bypass_snapshot = store.read_session(session_id=bypass_ids["session_id"], owner_id=1)
    assert bypass_snapshot["found"] is True
    bypass_response = project_catalog_session_facts(
        bypass_snapshot["facts"],
        observed_at=now + timedelta(seconds=10),
        canonical_heads=bypass_snapshot.get("heads") or [],
        commit_seq=int(bypass_snapshot.get("commit_seq") or 0),
    )
    assert bypass_response.capabilities.composer_enabled is True
    assert bypass_response.capabilities.target_machine_name == "cinder"
    assert bypass_response.capabilities.target_machine_online is True
    assert bypass_response.capabilities.continuation_escalates_approval is False

    # Command routing resolves to console_turn for the ended Helm session.
    with Session(bind=store.engine) as db:
        live_ctrl = load_live_control_session(db, ids["session_id"])
        assert live_ctrl is not None
        assert live_ctrl.command_family == "console_turn"


def test_helm_to_console_turn_preserves_provenance_and_permissions_and_opens_sidebar(tmp_path, monkeypatch):
    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_helm_session(
        store,
        provider="claude",
        device_id="cinder",
        permission_mode="remote_approve",
        ended=True,
        now=now,
    )
    _register_online_machine(
        monkeypatch,
        owner_id=1,
        device_id="cinder",
        capabilities=["claude.turn_start", "claude.turn_interrupt", "claude.invocation_close"],
    )

    # Seed a stale queued Helm input that must be cancelled when Console takes over.
    stale_helm_receipt_id = str(uuid4())
    with Session(bind=engine) as orm:
        orm.add(
            LiveSessionInputReceipt(
                id=stale_helm_receipt_id,
                owner_id=1,
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                provider="claude",
                device_id="cinder",
                client_request_id=str(uuid4()),
                intent="follow_up",
                status="queued",
                text="stale helm message",
                created_at=now,
                updated_at=now,
            )
        )
        orm.commit()

    enqueued = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "Continue from web",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=10),
        }
    )
    assert enqueued["found"] is True
    assert enqueued["created"] is True
    turn = enqueued["turn"]
    assert turn["state"] == "starting"
    assert turn["resume_provider_thread_id"] == ids["provider_session_id"]
    assert "permission_mode" not in (turn.get("provider_config") or {})

    # Verify DB invariants: run stamped console_turn, birth provenance and Helm
    # permission_mode untouched, stale Helm queued receipt cancelled.
    with Session(bind=engine) as orm:
        cat = orm.get(LiveSessionCatalog, ids["session_id"])
        assert cat is not None
        assert cat.origin_kind is None
        assert cat.launch_actor == "human_shell"
        assert cat.launch_surface == "terminal"
        assert cat.permission_mode == "remote_approve"
        assert cat.permission_mode_source == "launch_plan"
        console_run = orm.get(LiveSessionRun, turn["run_id"])
        assert console_run is not None
        assert console_run.launch_origin == "console_turn"
        stale_receipt = orm.get(LiveSessionInputReceipt, stale_helm_receipt_id)
        assert stale_receipt is not None
        assert stale_receipt.status == "cancelled"

    # Served state immediately flips to Console + Open.
    snapshot = store.read_session(session_id=ids["session_id"], owner_id=1)
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=now + timedelta(seconds=12),
        canonical_heads=snapshot.get("heads") or [],
        commit_seq=int(snapshot.get("commit_seq") or 0),
    )
    assert response.session_state.mode == "console"
    assert response.session_state.working_set == "open"
    assert response.session_state.run is not None
    assert response.session_state.run.lifecycle == "starting"

    # Heartbeat lease attach refuses to attach Helm control onto the console_turn run.
    with Session(bind=engine) as orm:
        attached = attach_live_catalog_control(
            orm,
            session_id=ids["session_id"],
            provider="claude",
            device_id="cinder",
            state="attached",
            observed_at=now + timedelta(seconds=13),
        )
        assert attached is None

    # Settle the Console turn -> stamps last_console_result_at -> stays Open until Done.
    t_done = now + timedelta(seconds=20)
    with Session(bind=engine) as orm:
        from zerg.catalogd.store import _settle_console_turn

        turn_row = orm.get(LiveConsoleTurn, turn["turn_id"])
        assert turn_row is not None
        receipt_row = orm.get(LiveSessionInputReceipt, turn_row.receipt_id)
        _settle_console_turn(
            orm,
            turn_row,
            receipt_row,
            next_state="completed",
            error=None,
            error_code=None,
            now=t_done,
        )
        orm.commit()

    snapshot2 = store.read_session(session_id=ids["session_id"], owner_id=1)
    resp2 = project_catalog_session_facts(
        snapshot2["facts"],
        observed_at=t_done + timedelta(seconds=1),
        canonical_heads=snapshot2.get("heads") or [],
        commit_seq=int(snapshot2.get("commit_seq") or 0),
    )
    assert resp2.session_state.mode == "console"
    assert resp2.session_state.working_set == "open"
    assert resp2.session_state.unread is True

    # Mark Done -> moves to History.
    store.update_session_preferences(
        session_id=ids["session_id"],
        owner_id=1,
        done=True,
        done_through=t_done,
        observed_at=t_done + timedelta(seconds=2),
    )
    snapshot3 = store.read_session(session_id=ids["session_id"], owner_id=1)
    resp3 = project_catalog_session_facts(
        snapshot3["facts"],
        observed_at=t_done + timedelta(seconds=3),
        canonical_heads=snapshot3.get("heads") or [],
        commit_seq=int(snapshot3.get("commit_seq") or 0),
    )
    assert resp3.session_state.mode == "console"
    assert resp3.session_state.working_set == "history"
    assert resp3.capabilities.composer_enabled is True


def test_helm_to_console_refuses_live_or_unknown_helm_and_missing_native_thread(tmp_path):
    store, _engine = _make_store(tmp_path)
    now = datetime.now(UTC)

    # 1. Unended Helm run (e.g. sleeping laptop) must refuse Console enqueue.
    live_ids = _seed_helm_session(store, provider="claude", ended=False, now=now)
    res_live = store.enqueue_console_turn(
        data={
            "session_id": live_ids["session_id"],
            "owner_id": 1,
            "message": "should refuse",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=5),
        }
    )
    assert res_live["unavailable"] == "execution_owner_conflict"

    # 2. Missing native provider_session_id must refuse rather than spawn a blank thread.
    no_native_ids = _seed_helm_session(store, provider="antigravity", provider_session_id="", ended=True, now=now)
    res_missing = store.enqueue_console_turn(
        data={
            "session_id": no_native_ids["session_id"],
            "owner_id": 1,
            "message": "should refuse",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=5),
        }
    )
    assert res_missing["unavailable"] == "native_thread_missing"

    # 3. Pi/OMP without source_path alias must refuse with native_thread_missing.
    omp_no_path = _seed_helm_session(store, provider="omp", source_path=None, ended=True, now=now)
    res_omp = store.enqueue_console_turn(
        data={
            "session_id": omp_no_path["session_id"],
            "owner_id": 1,
            "message": "should refuse",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=5),
        }
    )
    assert res_omp["unavailable"] == "native_thread_missing"

    # 4. OMP with source_path succeeds and carries resume_session_file.
    omp_ok = _seed_helm_session(
        store,
        provider="omp",
        source_path="/tmp/omp/session-1.jsonl",
        ended=True,
        now=now,
    )
    res_omp_ok = store.enqueue_console_turn(
        data={
            "session_id": omp_ok["session_id"],
            "owner_id": 1,
            "message": "continue omp",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=5),
        }
    )
    assert res_omp_ok["created"] is True
    assert res_omp_ok["turn"]["resume_session_file"] == "/tmp/omp/session-1.jsonl"


def test_console_to_helm_roundtrip_blocks_active_console_turn_and_hands_back_ownership(tmp_path):
    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_helm_session(store, provider="claude", device_id="cinder", ended=True, now=now)

    # Start a Console turn on the ended Helm session.
    enq = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "Turn on phone",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=10),
        }
    )
    assert enq["created"] is True
    turn_id = enq["turn"]["turn_id"]

    # Attempting Helm resume while the Console turn is active/starting MUST be refused.
    resume_payload = {
        "session_id": ids["session_id"],
        "run_id": str(uuid4()),
        "provider": "claude",
        "device_id": "cinder",
        "cwd": "/Users/davidrose/git/zerg",
        "owner_id": 1,
        "provider_thread_id": ids["provider_session_id"],
        "resume_attempt_id": str(uuid4()),
        "command_id": str(uuid4()),
        "launch_actor": "human_shell",
        "launch_surface": "terminal",
        "started_at": now + timedelta(seconds=15),
        "expires_at": now + timedelta(minutes=20),
    }
    blocked = store.resume_local_launch(resume=resume_payload)
    assert blocked["conflict"] == "console_turn_active"

    # Settle the Console turn -> now Helm resume succeeds and flips mode back to helm.
    t_settle = now + timedelta(seconds=20)
    with Session(bind=engine) as orm:
        from zerg.catalogd.store import _settle_console_turn

        turn_row = orm.get(LiveConsoleTurn, turn_id)
        assert turn_row is not None
        receipt_row = orm.get(LiveSessionInputReceipt, turn_row.receipt_id)
        _settle_console_turn(
            orm,
            turn_row,
            receipt_row,
            next_state="completed",
            error=None,
            error_code=None,
            now=t_settle,
        )
        orm.commit()

    resume_payload["resume_attempt_id"] = str(uuid4())
    resume_payload["run_id"] = str(uuid4())
    resume_payload["started_at"] = t_settle + timedelta(seconds=5)
    resumed = store.resume_local_launch(resume=resume_payload)
    assert resumed.get("conflict") is None
    assert resumed["created"] is True

    # Verify done_at was bumped to last_console_result_at without touching last_read_at,
    # and served mode is back to "helm".
    with Session(bind=engine) as orm:
        cat = orm.get(LiveSessionCatalog, ids["session_id"])
        assert cat is not None
        assert cat.done_at is not None
        assert cat.last_console_result_at is not None
        assert cat.done_at >= cat.last_console_result_at
        assert cat.last_read_at is None

    snapshot = store.read_session(session_id=ids["session_id"], owner_id=1)
    resp = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=t_settle + timedelta(seconds=6),
        canonical_heads=snapshot.get("heads") or [],
        commit_seq=int(snapshot.get("commit_seq") or 0),
    )
    assert resp.session_state.mode == "helm"


def test_reconcile_console_run_origins_backfills_legacy_console_runs_and_index_exists(tmp_path):
    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)

    # Confirm the new partial index exists in SQLite.
    with engine.connect() as conn:
        indexes = {row[0] for row in conn.execute(text("SELECT name FROM sqlite_master WHERE type='index'")).all()}
        assert "ix_live_session_catalog_console_result_open" in indexes

    # Simulate a pre-migration legacy Console run with launch_origin='longhouse_spawned'.
    ids = _seed_helm_session(store, provider="codex", ended=True, now=now)
    enq = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "hello",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=5),
        }
    )
    run_id = enq["turn"]["run_id"]
    with engine.begin() as conn:
        conn.execute(
            text("UPDATE live_session_runs SET launch_origin = 'longhouse_spawned' WHERE id = :rid"),
            {"rid": run_id},
        )
        conn.execute(catalog_meta.update().where(catalog_meta.c.singleton == 1).values(console_run_origin_generation=None))

    _reconcile_console_run_origins(engine)

    with engine.connect() as conn:
        origin = conn.execute(
            text("SELECT launch_origin FROM live_session_runs WHERE id = :rid"),
            {"rid": run_id},
        ).scalar_one()
        gen = conn.execute(text("SELECT console_run_origin_generation FROM catalog_meta WHERE singleton = 1")).scalar_one()
        assert origin == "console_turn"
        assert gen == CONSOLE_RUN_ORIGIN_GENERATION


def test_reconcile_receipt_origins_backfills_null_origins_from_the_turn(tmp_path):
    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_helm_session(store, provider="codex", ended=True, now=now)
    user = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "hello",
            "client_request_id": "web-user-send",
            "created_at": now + timedelta(seconds=5),
        }
    )
    user_receipt_id = user["turn"]["receipt_id"]
    with Session(bind=engine) as orm:
        # A wake receipt whose turn says wake, and a wake with no turn at all.
        wake_receipt = LiveSessionInputReceipt(
            id=str(uuid4()),
            owner_id=1,
            session_id=ids["session_id"],
            provider="codex",
            client_request_id="wake:abc:1",
            intent="auto",
            status="delivered",
            text="Background task finished",
            created_at=now,
            updated_at=now,
        )
        bare_wake = LiveSessionInputReceipt(
            id=str(uuid4()),
            owner_id=1,
            session_id=ids["session_id"],
            provider="codex",
            client_request_id="wake:def:2",
            intent="auto",
            status="delivered",
            text="Background task finished",
            created_at=now,
            updated_at=now,
        )
        orm.add_all([wake_receipt, bare_wake])
        orm.flush()
        turn = orm.query(LiveConsoleTurn).filter_by(receipt_id=user_receipt_id).one()
        orm.add(
            LiveConsoleTurn(
                id=str(uuid4()),
                session_id=ids["session_id"],
                thread_id=turn.thread_id,
                receipt_id=wake_receipt.id,
                origin="wake",
                state="completed",
                provider="codex",
                device_id=turn.device_id,
                cwd=turn.cwd,
                created_at=now,
                updated_at=now,
            )
        )
        wake_id, bare_id = wake_receipt.id, bare_wake.id
        orm.commit()
    # Rows as they were written before receipts recorded their origin.
    with engine.begin() as conn:
        conn.execute(text("UPDATE live_session_input_receipts SET origin = NULL"))
        conn.execute(catalog_meta.update().where(catalog_meta.c.singleton == 1).values(receipt_origin_generation=None))

    _reconcile_receipt_origins(engine)

    with engine.connect() as conn:
        origins = dict(conn.execute(text("SELECT id, origin FROM live_session_input_receipts")).all())
        gen = conn.execute(text("SELECT receipt_origin_generation FROM catalog_meta WHERE singleton = 1")).scalar_one()
    assert origins[user_receipt_id] == "user"
    assert origins[wake_id] == "wake"
    assert origins[bare_id] == "wake"
    assert gen == RECEIPT_ORIGIN_GENERATION
    # Reads serve the receipt's own origin.
    served = {row["id"]: row["origin"] for row in store.list_session_input_receipts(session_id=ids["session_id"])["receipts"]}
    assert served[wake_id] == "wake" and served[bare_id] == "wake" and served[user_receipt_id] == "user"


def _seed_console_origin_session(
    store: CatalogStore,
    *,
    owner_id: int = 1,
    provider: str = "claude",
    device_id: str = "cinder",
    cwd: str = "/Users/davidrose/git/zerg",
    now: datetime | None = None,
) -> dict[str, str]:
    now = now or datetime.now(UTC)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    provider_session_id = f"native-{uuid4()}"
    created = store.create_console_session(
        data={
            "owner_id": owner_id,
            "session_id": session_id,
            "thread_id": thread_id,
            "provider": provider,
            "device_id": device_id,
            "cwd": cwd,
            "project": "zerg",
            "started_at": now,
        }
    )
    assert created["created"] is True
    enqueued = store.enqueue_console_turn(
        data={
            "session_id": session_id,
            "owner_id": owner_id,
            "message": "Initial console turn",
            "client_request_id": str(uuid4()),
            "created_at": now + timedelta(seconds=1),
        }
    )
    assert enqueued["created"] is True
    turn_id = enqueued["turn"]["turn_id"]
    with Session(bind=store.engine) as orm:
        from zerg.catalogd.store import _settle_console_turn

        orm.add(
            LiveSessionThreadAlias(
                thread_id=thread_id,
                provider=provider,
                alias_kind="provider_session_id",
                alias_value=provider_session_id,
                first_seen_at=now,
                last_seen_at=now,
            )
        )
        turn_row = orm.get(LiveConsoleTurn, turn_id)
        assert turn_row is not None
        receipt_row = orm.get(LiveSessionInputReceipt, turn_row.receipt_id)
        _settle_console_turn(
            orm,
            turn_row,
            receipt_row,
            next_state="completed",
            error=None,
            error_code=None,
            now=now + timedelta(seconds=2),
        )
        orm.commit()
    return {
        "session_id": session_id,
        "thread_id": thread_id,
        "provider_session_id": provider_session_id,
    }


def test_console_origin_session_respects_active_helm_run_and_connection(tmp_path, monkeypatch):
    """A Console-originated session resumed in Helm must route to live_control and block Console turns."""
    from types import SimpleNamespace

    from zerg.catalogd.store import _enqueue_console_wake_turn
    from zerg.models.live_store import LiveSessionConnection
    from zerg.models.live_store import LiveSessionLaunchAttempt
    from zerg.services.live_control_catalog import _resolve_command_family

    # Pure helper check: active Helm connection or open Helm run beats origin_kind == "console".
    assert (
        _resolve_command_family(
            origin_kind="console",
            closed_at=None,
            latest_run_launch_origin="console_turn",
            latest_run_ended_at=None,
            has_active_helm_connection=True,
        )
        == "live_control"
    )
    assert (
        _resolve_command_family(
            origin_kind="console",
            closed_at=None,
            latest_run_launch_origin="longhouse_continued",
            latest_run_ended_at=None,
            has_active_helm_connection=False,
        )
        == "live_control"
    )
    assert (
        _resolve_command_family(
            origin_kind="console",
            closed_at=None,
            latest_run_launch_origin="longhouse_continued",
            latest_run_ended_at=datetime.now(UTC),
            has_active_helm_connection=False,
        )
        == "console_turn"
    )

    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_console_origin_session(store, provider="claude", device_id="cinder", now=now)
    _register_online_machine(
        monkeypatch,
        owner_id=1,
        device_id="cinder",
        capabilities=["claude.turn_start", "claude.turn_interrupt"],
    )

    # Attach an active Helm run (`longhouse_continued` + `spawned_control` connection) onto the Console-originated session.
    t_resume = now + timedelta(seconds=10)
    helm_run_id = str(uuid4())
    with Session(bind=engine) as orm:
        orm.add(
            LiveSessionRun(
                id=helm_run_id,
                thread_id=ids["thread_id"],
                provider="claude",
                host_id="cinder",
                cwd="/Users/davidrose/git/zerg",
                launch_origin="longhouse_continued",
                started_at=t_resume,
            )
        )
        orm.flush()
        attached = attach_live_catalog_control(
            orm,
            session_id=ids["session_id"],
            provider="claude",
            device_id="cinder",
            state="attached",
            run_id=helm_run_id,
            provider_session_id=ids["provider_session_id"],
            launch_origin="longhouse_continued",
            observed_at=t_resume,
        )
        assert attached is not None
        orm.commit()

    # 1. With active Helm connection + pending launch + open longhouse_continued run:
    #    command_family is live_control, capabilities do not flip to console, and Console turns are refused.
    with Session(bind=engine) as db:
        live_ctrl = load_live_control_session(db, ids["session_id"])
        assert live_ctrl is not None
        assert live_ctrl.command_family == "live_control"

    snapshot = store.read_session(session_id=ids["session_id"], owner_id=1)
    assert snapshot["found"] is True
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=t_resume + timedelta(seconds=1),
        canonical_heads=snapshot.get("heads") or [],
        commit_seq=int(snapshot.get("commit_seq") or 0),
    )
    assert response.session_state.mode == "helm"
    assert response.capabilities.input_mode != "console"

    blocked_active = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "should conflict with live helm",
            "client_request_id": str(uuid4()),
            "created_at": t_resume + timedelta(seconds=2),
        }
    )
    assert blocked_active == {"found": True, "unavailable": "execution_owner_conflict"}

    # 2. Simulate a sleeping laptop / detached Helm connection (released_at set, attempt completed,
    #    but Helm run still open with ended_at IS NULL). Must STILL route to live_control and refuse Console turns & wakes.
    with Session(bind=engine) as orm:
        for conn in orm.query(LiveSessionConnection).filter(LiveSessionConnection.run_id == helm_run_id).all():
            conn.released_at = t_resume + timedelta(seconds=3)
            conn.state = "released"
        for attempt in orm.query(LiveSessionLaunchAttempt).filter(LiveSessionLaunchAttempt.session_id == ids["session_id"]).all():
            attempt.state = "completed"
        orm.commit()

    with Session(bind=engine) as db:
        live_ctrl_sleeping = load_live_control_session(db, ids["session_id"])
        assert live_ctrl_sleeping is not None
        assert live_ctrl_sleeping.command_family == "live_control"

    blocked_sleeping = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "should conflict with open unended helm run",
            "client_request_id": str(uuid4()),
            "created_at": t_resume + timedelta(seconds=4),
        }
    )
    assert blocked_sleeping == {"found": True, "unavailable": "execution_owner_conflict"}

    with Session(bind=engine) as orm:
        wake_result = _enqueue_console_wake_turn(
            orm,
            SimpleNamespace(
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                provider="claude",
                device_id="cinder",
                occurred_at=t_resume + timedelta(seconds=5),
                payload={
                    "wake_id": "wake-blocked-1",
                    "invocation_id": "inv-1",
                    "provider_thread_id": ids["provider_session_id"],
                    "trigger": {"kind": "task_completed", "summary": "done"},
                },
            ),
            observed_at=t_resume + timedelta(seconds=5),
        )
        assert wake_result is None
        orm.rollback()

    # 3. End the Helm run, then add a pending live_control launch attempt -> still refuses Console enqueue.
    with Session(bind=engine) as orm:
        helm_run = orm.get(LiveSessionRun, helm_run_id)
        assert helm_run is not None
        helm_run.ended_at = t_resume + timedelta(seconds=6)
        helm_run.exit_status = "user_closed"
        orm.add(
            LiveSessionLaunchAttempt(
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                run_id=str(uuid4()),
                provider="claude",
                host_id="cinder",
                owner_id=1,
                execution_lifetime="live_control",
                client_request_id=str(uuid4()),
                command_id=str(uuid4()),
                state="pending",
                expires_at=t_resume + timedelta(minutes=10),
                created_at=t_resume + timedelta(seconds=7),
                updated_at=t_resume + timedelta(seconds=7),
            )
        )
        orm.commit()

    blocked_pending = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "should conflict with pending helm launch",
            "client_request_id": str(uuid4()),
            "created_at": t_resume + timedelta(seconds=8),
        }
    )
    assert blocked_pending == {"found": True, "unavailable": "execution_owner_conflict"}

    # 4. Once the pending launch completes and the Helm run is ended, Console regains ownership cleanly.
    with Session(bind=engine) as orm:
        for attempt in orm.query(LiveSessionLaunchAttempt).filter(LiveSessionLaunchAttempt.session_id == ids["session_id"]).all():
            attempt.state = "completed"
        orm.commit()

    with Session(bind=engine) as db:
        live_ctrl_after = load_live_control_session(db, ids["session_id"])
        assert live_ctrl_after is not None
        assert live_ctrl_after.command_family == "console_turn"

    ok_after = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "back in console",
            "client_request_id": str(uuid4()),
            "created_at": t_resume + timedelta(seconds=10),
        }
    )
    assert ok_after["found"] is True
    assert ok_after["created"] is True


def test_console_origin_open_longhouse_spawned_run_agrees_across_all_surfaces(tmp_path, monkeypatch):
    """An open longhouse_spawned run on a Console-origin session is Helm-owned across all 4 surfaces."""
    from types import SimpleNamespace

    from zerg.catalogd.store import _enqueue_console_wake_turn
    from zerg.services.live_control_catalog import _resolve_command_family
    from zerg.services.live_control_catalog import is_helm_run_origin
    from zerg.services.live_control_catalog import session_has_active_helm_ownership

    assert is_helm_run_origin("longhouse_spawned") is True
    assert is_helm_run_origin("longhouse_continued") is True
    assert is_helm_run_origin("external_adopted") is True
    assert is_helm_run_origin("console_turn") is False
    assert is_helm_run_origin(None) is False
    assert (
        session_has_active_helm_ownership(
            latest_run_launch_origin="longhouse_spawned",
            latest_run_ended_at=None,
            has_active_helm_connection=False,
        )
        is True
    )
    assert (
        _resolve_command_family(
            origin_kind="console",
            closed_at=None,
            latest_run_launch_origin="longhouse_spawned",
            latest_run_ended_at=None,
            has_active_helm_connection=False,
        )
        == "live_control"
    )

    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_console_origin_session(store, provider="claude", device_id="cinder", now=now)
    _register_online_machine(
        monkeypatch,
        owner_id=1,
        device_id="cinder",
        capabilities=["claude.turn_start", "claude.turn_interrupt"],
    )

    # Seed an open longhouse_spawned run with NO active connection (detached / sleeping laptop).
    t_open = now + timedelta(seconds=10)
    with Session(bind=engine) as orm:
        orm.add(
            LiveSessionRun(
                id=str(uuid4()),
                thread_id=ids["thread_id"],
                provider="claude",
                host_id="cinder",
                cwd="/Users/davidrose/git/zerg",
                launch_origin="longhouse_spawned",
                started_at=t_open,
            )
        )
        orm.commit()

    # 1. Command routing (`load_live_control_session` / `_resolve_command_family`)
    with Session(bind=engine) as db:
        live_ctrl = load_live_control_session(db, ids["session_id"])
        assert live_ctrl is not None
        assert live_ctrl.command_family == "live_control"

    # 2. Timeline projection (`live_catalog_timeline.py`)
    snapshot = store.read_session(session_id=ids["session_id"], owner_id=1)
    assert snapshot["found"] is True
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=t_open + timedelta(seconds=1),
        canonical_heads=snapshot.get("heads") or [],
        commit_seq=int(snapshot.get("commit_seq") or 0),
    )
    assert response.session_state.mode == "helm"
    assert response.capabilities.input_mode != "console"
    assert response.capabilities.can_start_turn is False

    # 3. Console turn admission (`enqueue_console_turn`)
    blocked = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "should conflict with open longhouse_spawned run",
            "client_request_id": str(uuid4()),
            "created_at": t_open + timedelta(seconds=2),
        }
    )
    assert blocked == {"found": True, "unavailable": "execution_owner_conflict"}

    # 4. Console wake admission (`_enqueue_console_wake_turn`)
    with Session(bind=engine) as orm:
        wake_result = _enqueue_console_wake_turn(
            orm,
            SimpleNamespace(
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                provider="claude",
                device_id="cinder",
                occurred_at=t_open + timedelta(seconds=3),
                payload={
                    "wake_id": "wake-spawned-conflict-1",
                    "invocation_id": "inv-spawned-1",
                    "provider_thread_id": ids["provider_session_id"],
                    "trigger": {"kind": "task_completed", "summary": "done"},
                },
            ),
            observed_at=t_open + timedelta(seconds=3),
        )
        assert wake_result is None
        orm.rollback()


def test_null_expires_at_pending_launch_attempt_is_bounded_by_ttl(tmp_path):
    """A malformed/legacy pending live_control attempt with expires_at=None must expire after TTL."""
    from types import SimpleNamespace

    from zerg.catalogd.store import _CONTROL_LEASE_TTL
    from zerg.catalogd.store import _enqueue_console_wake_turn
    from zerg.models.live_store import LiveSessionLaunchAttempt

    store, engine = _make_store(tmp_path)
    now = datetime.now(UTC)
    ids = _seed_console_origin_session(store, provider="claude", device_id="cinder", now=now)

    # 1. Fresh expires_at=None attempt within TTL still blocks both Console enqueue and Console wake.
    attempt_id = None
    with Session(bind=engine) as orm:
        attempt = LiveSessionLaunchAttempt(
            session_id=ids["session_id"],
            thread_id=ids["thread_id"],
            run_id=str(uuid4()),
            provider="claude",
            host_id="cinder",
            owner_id=1,
            execution_lifetime="live_control",
            client_request_id=str(uuid4()),
            command_id=str(uuid4()),
            state="pending",
            expires_at=None,
            created_at=now - timedelta(minutes=2),
            updated_at=now - timedelta(minutes=2),
        )
        orm.add(attempt)
        orm.commit()
        attempt_id = attempt.id

    blocked = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "blocked while fresh null-expiry attempt is within TTL",
            "client_request_id": str(uuid4()),
            "created_at": now,
        }
    )
    assert blocked == {"found": True, "unavailable": "execution_owner_conflict"}

    with Session(bind=engine) as orm:
        wake_blocked = _enqueue_console_wake_turn(
            orm,
            SimpleNamespace(
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                provider="claude",
                device_id="cinder",
                occurred_at=now,
                payload={
                    "wake_id": "wake-null-expiry-fresh",
                    "invocation_id": "inv-null-expiry-1",
                    "provider_thread_id": ids["provider_session_id"],
                    "trigger": {"kind": "task_completed", "summary": "done"},
                },
            ),
            observed_at=now,
        )
        assert wake_blocked is None
        orm.rollback()

    # 2. Age the same expires_at=None row past _CONTROL_LEASE_TTL -> no longer blocks wake or Console turns.
    stale_created_at = now - _CONTROL_LEASE_TTL - timedelta(seconds=1)
    with Session(bind=engine) as orm:
        row = orm.get(LiveSessionLaunchAttempt, attempt_id)
        assert row is not None
        row.created_at = stale_created_at
        row.updated_at = stale_created_at
        orm.commit()

    with Session(bind=engine) as orm:
        wake_allowed = _enqueue_console_wake_turn(
            orm,
            SimpleNamespace(
                session_id=ids["session_id"],
                thread_id=ids["thread_id"],
                provider="claude",
                device_id="cinder",
                occurred_at=now,
                payload={
                    "wake_id": "wake-null-expiry-stale",
                    "invocation_id": "inv-null-expiry-2",
                    "provider_thread_id": ids["provider_session_id"],
                    "trigger": {"kind": "task_completed", "summary": "done"},
                },
            ),
            observed_at=now,
        )
        assert wake_allowed is not None
        assert wake_allowed["turn"]["state"] == "starting"
        orm.rollback()

    allowed = store.enqueue_console_turn(
        data={
            "session_id": ids["session_id"],
            "owner_id": 1,
            "message": "allowed once null-expiry attempt passes TTL",
            "client_request_id": str(uuid4()),
            "created_at": now,
        }
    )
    assert allowed["found"] is True
    assert allowed["created"] is True
