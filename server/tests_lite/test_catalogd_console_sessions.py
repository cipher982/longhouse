import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

from tests_lite._catalog_store_patch import patch_store_global

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.state_writer import read_typed_session_heads
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveUser
from zerg.services.console_turns import CatalogConsoleTurn
from zerg.services.live_catalog_timeline import project_catalog_session_facts
from zerg.services.live_session_inputs import count_stale_delivering_live_receipts
from zerg.services.live_session_inputs import sweep_stale_delivering_live_receipts
from zerg.services.session_runtime import RuntimeEventIngest


def test_catalog_console_session_is_idle_identity_not_launch(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    thread_id = uuid4()
    data = {
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "owner_id": 1,
        "provider": "codex",
        "device_id": "cinder",
        "cwd": "/tmp/longhouse",
        "project": "longhouse",
        "provider_config": {"permission_mode": "bypass"},
        "started_at": datetime.now(UTC),
    }

    result = CatalogStore(engine).create_console_session(data=data)

    assert result["created"] is True
    with Session(engine) as db:
        session = db.get(LiveSessionCatalog, str(session_id))
        thread = db.get(LiveSessionThread, str(thread_id))
        assert session.primary_thread_id == str(thread_id)
        # Empty/content admission is a timeline concern, not an origin bit.
        assert session.hidden_from_default_timeline == 0
        assert thread.device_id == "cinder"
        assert thread.cwd == "/tmp/longhouse"
        assert db.query(LiveSessionRun).count() == 0
        assert db.query(LiveSessionLaunchAttempt).count() == 0
        assert db.query(LiveArchiveOutbox).count() == 1

    replay = CatalogStore(engine).create_console_session(data=data)
    assert replay["created"] is False
    assert replay["exact_replay"] is True


def test_console_has_one_bypass_posture_and_drops_a_client_permission_mode(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-pi-console.db")
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    store = CatalogStore(engine)
    session_id = uuid4()
    thread_id = uuid4()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "pi",
            "device_id": "cinder",
            "cwd": "/tmp/pi-console",
            "project": "pi-console",
            "provider_config": {"permission_mode": "provider_local", "pi_provider": "openrouter"},
            "started_at": datetime.now(UTC),
        }
    )

    with Session(engine) as db:
        session = db.get(LiveSessionCatalog, str(session_id))
        thread = db.get(LiveSessionThread, str(thread_id))
        assert session.permission_mode == "bypass"
        assert json.loads(thread.provider_config_json) == {"pi_provider": "openrouter"}

    report_id = uuid4()
    turn = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "read the project file",
            "client_request_id": "pi-console-request-1",
            "report_id": str(report_id),
            "created_at": datetime.now(UTC),
        }
    )
    assert "permission_mode" not in turn["turn"]["provider_config"]
    assert turn["turn"]["report_id"] == str(report_id)


def test_console_replay_precedes_active_owner_guard(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-replay.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    session_id = uuid4()
    thread_id = uuid4()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "claude",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "started_at": datetime.now(UTC),
        }
    )

    request = {
        "session_id": str(session_id),
        "owner_id": 1,
        "message": "investigate the report",
        "client_request_id": "report-handoff-1",
        "created_at": datetime.now(UTC),
    }
    first = store.enqueue_console_turn(data=request)
    with Session(engine) as db:
        turn = db.get(LiveConsoleTurn, first["turn"]["turn_id"])
        assert turn is not None
        db.add(
            LiveSessionConnection(
                run_id=turn.run_id,
                control_plane="machine",
                acquisition_kind="spawned_control",
                acquired_at=datetime.now(UTC),
            )
        )
        db.commit()

    replay = store.enqueue_console_turn(data=request)

    assert replay["created"] is False
    assert replay["idempotency_conflict"] is False
    assert replay["turn"]["turn_id"] == first["turn"]["turn_id"]
    assert replay["turn"]["client_request_id"] == request["client_request_id"]
    assert replay["turn"]["message"] == request["message"]


def test_console_report_is_single_flight_across_request_ids(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-report-single-flight.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    session_id = uuid4()
    thread_id = uuid4()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "claude",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "started_at": datetime.now(UTC),
        }
    )
    report_id = uuid4()
    first = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "investigate the report",
            "client_request_id": "report-handoff-1",
            "report_id": str(report_id),
            "created_at": datetime.now(UTC),
        }
    )

    replay = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "investigate the report",
            "client_request_id": "report-handoff-2",
            "report_id": str(report_id),
            "created_at": datetime.now(UTC),
        }
    )

    assert replay["created"] is False
    assert replay["report_conflict"] is True
    assert replay["turn"]["turn_id"] == first["turn"]["turn_id"]
    assert replay["turn"]["client_request_id"] == "report-handoff-1"
    assert replay["turn"]["report_id"] == str(report_id)


def test_pi_console_continuation_forwards_exact_native_source_file(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-pi-continuation.db")
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    store = CatalogStore(engine)
    session_id = uuid4()
    thread_id = uuid4()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "pi",
            "device_id": "cinder",
            "cwd": "/tmp/pi-console",
            "project": "pi-console",
            "provider_config": {"permission_mode": "provider_local", "pi_provider": "openrouter"},
            "started_at": datetime.now(UTC),
        }
    )
    now = datetime.now(UTC)
    native_id = "019f6b93-edf6-7bd0-a757-b5195a61abdd"
    native_source = "/tmp/pi-console-native.jsonl"
    with Session(engine) as db:
        db.add_all(
            [
                LiveSessionThreadAlias(
                    thread_id=str(thread_id),
                    provider="pi",
                    alias_kind="provider_session_id",
                    alias_value=native_id,
                    first_seen_at=now,
                    last_seen_at=now,
                ),
                LiveSessionThreadAlias(
                    thread_id=str(thread_id),
                    provider="pi",
                    alias_kind="source_path",
                    alias_value=native_source,
                    first_seen_at=now,
                    last_seen_at=now,
                ),
            ]
        )
        db.commit()

    turn = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "continue from native history",
            "client_request_id": "pi-console-continuation-1",
            "created_at": now,
        }
    )

    assert turn["turn"]["resume_provider_thread_id"] == native_id
    assert turn["turn"]["resume_session_file"] == native_source


def test_catalog_test_console_session_retains_automation_provenance(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-automation.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    thread_id = uuid4()

    CatalogStore(engine).create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "codex",
            "device_id": "provider-factory-resume",
            "cwd": "/tmp/provider-factory",
            "project": "provider-console-codex",
            "launch_actor": "automation",
            "launch_surface": "test",
            "started_at": datetime.now(UTC),
        }
    )

    with Session(engine) as db:
        session = db.get(LiveSessionCatalog, str(session_id))
        assert session.environment == "test"
        assert session.origin_kind == "console"
        assert session.hidden_from_default_timeline == 1
        assert session.launch_actor == "automation"
        assert session.launch_surface == "test"


def test_console_create_outbox_is_exact_fail_closed_owner_evidence(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog-console-owner.db")
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    matched_id = str(uuid4())
    wrong_key_id = str(uuid4())
    non_console_id = str(uuid4())
    with Session(engine) as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@example.com", is_active=True),
                LiveUser(id=42, email="other@example.com", is_active=True),
                LiveSessionCatalog(
                    session_id=matched_id,
                    provider="codex",
                    environment="production",
                    origin_kind="console",
                    started_at=now,
                ),
                LiveSessionCatalog(
                    session_id=wrong_key_id,
                    provider="codex",
                    environment="production",
                    origin_kind="console",
                    started_at=now,
                ),
                LiveSessionCatalog(
                    session_id=non_console_id,
                    provider="codex",
                    environment="production",
                    origin_kind="local",
                    started_at=now,
                ),
                LiveArchiveOutbox(
                    idempotency_key=f"console_session_create.v1:{matched_id}",
                    kind="console_session_create.v1",
                    payload_json=json.dumps({"session": {"owner_id": 1}}),
                ),
                LiveArchiveOutbox(
                    idempotency_key=f"console_session_create.v1:{wrong_key_id}:wrong",
                    kind="console_session_create.v1",
                    payload_json=json.dumps({"session": {"owner_id": 1}}),
                ),
                LiveArchiveOutbox(
                    idempotency_key=f"console_session_create.v1:{non_console_id}",
                    kind="console_session_create.v1",
                    payload_json=json.dumps({"session": {"owner_id": 1}}),
                ),
            ]
        )
        db.commit()

    store = CatalogStore(engine)
    with engine.connect() as connection:
        assert store._session_explicitly_belongs_to_owner(connection, session_id=matched_id, owner_id=1) is True
        assert store._session_explicitly_belongs_to_owner(connection, session_id=matched_id, owner_id=42) is False
        assert store._session_explicitly_belongs_to_owner(connection, session_id=wrong_key_id, owner_id=1) is False
        assert store._session_explicitly_belongs_to_owner(connection, session_id=non_console_id, owner_id=1) is False


def test_catalog_console_turns_claim_and_wake_fifo(tmp_path, monkeypatch):
    engine = create_catalog_engine(tmp_path / "catalog-turns.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id = uuid4()
    thread_id = uuid4()
    with Session(engine) as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@example.com", is_active=True),
                LiveUser(id=42, email="other@example.com", is_active=True),
            ]
        )
        db.commit()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "codex",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": {"permission_mode": "bypass"},
            "started_at": datetime.now(UTC),
        }
    )
    turn_identity = {
        "owner_id": 1,
        "session_id": str(session_id),
        "thread_id": str(thread_id),
        "provider": "codex",
        "device_id": "cinder",
    }

    class _ConsoleRegistry:
        @staticmethod
        def is_online(*, owner_id, device_id):
            return owner_id == 1 and device_id == "cinder"

        @staticmethod
        def info(*, owner_id, device_id):
            return SimpleNamespace(machine_name="cinder") if owner_id == 1 and device_id == "cinder" else None

        @staticmethod
        def supports(*, owner_id, device_id, capability):
            return owner_id == 1 and device_id == "cinder" and capability == "codex.turn_start"

    monkeypatch.setattr(
        "zerg.services.live_catalog_timeline.get_machine_control_channel_registry",
        lambda: _ConsoleRegistry(),
    )
    empty_read = store.read_session(session_id=str(session_id), owner_id=1)
    empty_state = project_catalog_session_facts(
        empty_read["facts"], observed_at=datetime.fromisoformat(empty_read["observed_at"])
    ).session_state
    assert empty_state.transcript.convergence == "current"
    assert empty_state.presentation.access.key == "live_control"
    assert empty_state.control is not None
    assert empty_state.control.actions.start_turn.state == "available"
    unauthorized = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 42,
            "message": "not yours",
            "client_request_id": "wrong-owner",
            "created_at": datetime.now(UTC),
        }
    )
    assert unauthorized == {"found": False}
    first = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "first",
            "client_request_id": "request-1",
            "created_at": datetime.now(UTC),
        }
    )
    second = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "second",
            "client_request_id": "request-2",
            "created_at": datetime.now(UTC),
        }
    )
    assert first["turn"]["state"] == "starting"
    assert first["turn"]["run_id"]
    assert first["turn"]["client_request_id"] == "request-1"
    assert second["turn"]["state"] == "queued"
    assert second["turn"]["run_id"] is None
    assert second["turn"]["client_request_id"] == "request-2"
    starting = store.list_starting_console_turns_for_device(owner_id=1, device_id="cinder")
    assert [turn["run_id"] for turn in starting["turns"]] == [first["turn"]["run_id"]]
    assert store.list_starting_console_turns_for_device(owner_id=42, device_id="cinder")["turns"] == []
    assert store.list_starting_console_turns_for_device(owner_id=1, device_id="cube")["turns"] == []
    current = store.read_current_console_turn(session_id=str(session_id), owner_id=1)
    assert current["found"] is True
    assert current["turn"]["turn_id"] == first["turn"]["turn_id"]
    assert current["turn"]["message"] == "first"
    assert current["turn"]["client_request_id"] == "request-1"
    assert current["turn"]["provider_config"] == {}
    assert store.read_current_console_turn(session_id=str(session_id), owner_id=42) == {"found": False}
    facts = store.read_session(session_id=str(session_id), owner_id=1)["facts"]
    assert facts["latest_console_turn"]["state"] == "starting"
    starting_read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    starting_state = project_catalog_session_facts(
        starting_read["legacy_facts"],
        observed_at=datetime.fromisoformat(starting_read["observed_at"]),
        canonical_heads=starting_read["heads"],
        commit_seq=int(starting_read["commit_seq"]),
    ).session_state
    assert starting_state.activity.state == "unknown"
    assert starting_state.run is not None and starting_state.run.lifecycle == "starting"
    assert starting_state.working_set == "open"
    assert starting_state.presentation.primary is not None
    assert starting_state.presentation.primary.label == "Starting"
    assert starting_state.presentation.access.key == "live_control"

    mismatches = {
        "owner_id": 42,
        "session_id": str(uuid4()),
        "thread_id": str(uuid4()),
        "provider": "claude",
        "device_id": "cube",
    }
    for field, value in mismatches.items():
        refused = store.update_console_turn(
            data={
                **turn_identity,
                field: value,
                "turn_id": first["turn"]["turn_id"],
                "run_id": first["turn"]["run_id"],
                "state": "starting",
                "expected_state": "starting",
                "updated_at": datetime.now(UTC),
            }
        )
        assert refused == {"found": False}

    uncertain = store.update_console_turn(
        data={
            **turn_identity,
            "turn_id": first["turn"]["turn_id"],
            "run_id": first["turn"]["run_id"],
            "state": "starting",
            "expected_state": "starting",
            "error_code": "turn_start_outcome_unknown",
            "error": "Machine control channel disconnected",
            "updated_at": datetime.now(UTC),
        }
    )
    assert uncertain["turn"]["state"] == "starting"
    with Session(engine) as db:
        uncertain_turn = db.get(LiveConsoleTurn, first["turn"]["turn_id"])
        uncertain_receipt = db.get(LiveSessionInputReceipt, uncertain_turn.receipt_id)
        assert uncertain_receipt.status == "delivering"
        assert json.loads(uncertain_receipt.error_json) == {
            "code": "turn_start_outcome_unknown",
            "message": "Machine control channel disconnected",
        }
    # A starting turn owns its receipt however old it is: replay can still
    # deliver it, so the stale sweep must not report it undelivered.
    with Session(engine) as db:
        later = datetime.now(UTC) + timedelta(minutes=2)
        assert sweep_stale_delivering_live_receipts(db, now=later) == 0
        assert count_stale_delivering_live_receipts(db, now=later) == 0
    active = store.update_console_turn(
        data={
            **turn_identity,
            "turn_id": first["turn"]["turn_id"],
            "run_id": first["turn"]["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": datetime.now(UTC),
        }
    )
    assert active["turn"]["state"] == "active"
    with Session(engine) as db:
        active_turn = db.get(LiveConsoleTurn, first["turn"]["turn_id"])
        active_receipt = db.get(LiveSessionInputReceipt, active_turn.receipt_id)
        assert active_receipt.error_json is None
    pre_phase_read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    pre_phase_state = project_catalog_session_facts(
        pre_phase_read["legacy_facts"],
        observed_at=datetime.fromisoformat(pre_phase_read["observed_at"]),
        canonical_heads=pre_phase_read["heads"],
        commit_seq=int(pre_phase_read["commit_seq"]),
    ).session_state
    assert pre_phase_state.activity.state == "unknown"
    assert pre_phase_state.run is not None and pre_phase_state.run.lifecycle == "running"
    assert pre_phase_state.working_set == "open"
    assert pre_phase_state.presentation.primary is not None
    assert pre_phase_state.presentation.primary.label == "Working"
    assert pre_phase_state.presentation.access.key == "live_control"
    phase_at = datetime.now(UTC)
    runtime_result = store.apply_session_runtime(
        events=[
            RuntimeEventIngest(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                thread_id=thread_id,
                run_id=first["turn"]["run_id"],
                provider="codex",
                device_id="cinder",
                source="codex_exec",
                kind="phase_signal",
                phase="thinking",
                occurred_at=phase_at,
                dedupe_key=f"phase:{first['turn']['run_id']}:thinking",
            )
        ]
    )
    assert runtime_result["activity_facts"]["changed_heads"] == 1
    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN")
        _commit_seq, heads = read_typed_session_heads(connection, session_id=str(session_id))
        connection.rollback()
    activity = next(head for head in heads if head["family"] == "activity")
    assert json.loads(activity["value_json"])["kind"] == "thinking"
    assert json.loads(activity["value_json"])["run_id"] == first["turn"]["run_id"]
    active_read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    active_state = project_catalog_session_facts(
        active_read["legacy_facts"],
        observed_at=datetime.fromisoformat(active_read["observed_at"]),
        canonical_heads=active_read["heads"],
        commit_seq=int(active_read["commit_seq"]),
    ).session_state
    assert active_state.activity.state in {"thinking", "executing"}
    assert active_state.presentation.access.key == "live_control"
    assert active_state.control is not None
    assert active_state.control.actions.start_turn.state == "available"
    assert active_state.control.actions.interrupt.state == "unavailable"
    assert active_state.control.actions.interrupt.reason == "unsupported"
    provider_thread_id = "019f6b93-edf6-7bd0-a757-b5195a61abdd"
    store.apply_session_runtime(
        events=[
            RuntimeEventIngest(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                thread_id=thread_id,
                run_id=first["turn"]["run_id"],
                provider="codex",
                device_id="cinder",
                source="codex_exec",
                kind="binding_signal",
                occurred_at=datetime.now(UTC),
                dedupe_key=f"binding:{first['turn']['run_id']}",
                payload={"provider_session_id": provider_thread_id},
            )
        ]
    )
    with Session(engine) as db:
        db.add(
            LiveSessionConnection(
                run_id=first["turn"]["run_id"],
                control_plane="machine",
                acquisition_kind="spawned_control",
                acquired_at=datetime.now(UTC),
                state="attached",
                can_send_input=True,
                can_interrupt=True,
                can_terminate=True,
                can_tail_output=True,
                can_resume=True,
            )
        )
        db.commit()
    settled = store.update_console_turn(
        data={
            **turn_identity,
            "run_id": first["turn"]["run_id"],
            "state": "completed",
            "updated_at": datetime.now(UTC),
        }
    )
    with Session(engine) as db:
        connection_row = db.query(LiveSessionConnection).filter(LiveSessionConnection.run_id == first["turn"]["run_id"]).one()
        assert connection_row.state == "ended"
        assert connection_row.released_at is not None
        assert connection_row.can_send_input == 0
        assert connection_row.can_resume == 0
    assert settled["turn"]["state"] == "completed"
    assert settled["next_turn"]["turn_id"] == second["turn"]["turn_id"]
    assert settled["next_turn"]["state"] == "starting"
    assert settled["next_turn"]["run_id"]
    assert settled["next_turn"]["resume_provider_thread_id"] == provider_thread_id
    exact_replay = store.update_console_turn(
        data={
            **turn_identity,
            "run_id": first["turn"]["run_id"],
            "state": "completed",
            "updated_at": datetime.now(UTC),
        }
    )
    assert exact_replay["applied"] is False
    assert exact_replay["exact_replay"] is True
    assert exact_replay["next_turn"]["turn_id"] == settled["next_turn"]["turn_id"]
    assert exact_replay["next_turn"]["run_id"] == settled["next_turn"]["run_id"]
    conflicting_replay = store.update_console_turn(
        data={
            **turn_identity,
            "run_id": first["turn"]["run_id"],
            "state": "failed",
            "updated_at": datetime.now(UTC),
        }
    )
    assert conflicting_replay["applied"] is False
    assert conflicting_replay["stale"] is True
    assert conflicting_replay["next_turn"] is None
    idle_at = datetime.now(UTC)
    store.apply_session_runtime(
        events=[
            RuntimeEventIngest(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                thread_id=thread_id,
                run_id=settled["next_turn"]["run_id"],
                provider="codex",
                device_id="cinder",
                source="codex_exec",
                kind="phase_signal",
                phase="idle",
                occurred_at=idle_at,
                dedupe_key=f"phase:{settled['next_turn']['run_id']}:idle",
            )
        ]
    )
    queued_read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    queued_state = project_catalog_session_facts(
        queued_read["legacy_facts"],
        observed_at=datetime.fromisoformat(queued_read["observed_at"]),
        canonical_heads=queued_read["heads"],
        commit_seq=int(queued_read["commit_seq"]),
    ).session_state
    assert queued_state.activity.state == "quiescent"
    assert queued_state.presentation.access.key == "live_control"
    assert queued_state.control is not None
    assert queued_state.control.actions.start_turn.state == "available"
    stale_replay = store.update_console_turn(
        data={
            **turn_identity,
            "turn_id": first["turn"]["turn_id"],
            "run_id": first["turn"]["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": datetime.now(UTC),
        }
    )
    assert stale_replay["applied"] is False
    assert stale_replay["stale"] is True
    assert stale_replay["turn"]["state"] == "completed"

    ambiguous = store.update_console_turn(
        data={
            **turn_identity,
            "turn_id": settled["next_turn"]["turn_id"],
            "run_id": settled["next_turn"]["run_id"],
            "state": "starting",
            "expected_state": "starting",
            "error_code": "turn_start_ambiguous",
            "error": "Machine Agent still has an unresolved turn claim",
            "updated_at": datetime.now(UTC),
        }
    )
    assert ambiguous["turn"]["state"] == "starting"
    assert ambiguous["turn"]["error_code"] == "turn_start_ambiguous"
    with Session(engine) as db:
        ambiguous_turn = db.get(LiveConsoleTurn, settled["next_turn"]["turn_id"])
        ambiguous_run = db.get(LiveSessionRun, settled["next_turn"]["run_id"])
        receipt = db.get(LiveSessionInputReceipt, ambiguous_turn.receipt_id)
        assert ambiguous_run.ended_at is None
        assert json.loads(receipt.error_json) == {
            "code": "turn_start_ambiguous",
            "message": "Machine Agent still has an unresolved turn claim",
        }
    replay = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "second",
            "client_request_id": settled["next_turn"]["client_request_id"],
            "created_at": datetime.now(UTC),
        }
    )
    assert replay["turn"]["error_code"] == "turn_start_ambiguous"


@pytest.mark.asyncio
async def test_agents_console_turn_uses_catalog_without_cold_session(monkeypatch):
    from zerg.routers import agents_sessions

    session_id = uuid4()
    turn_id = uuid4()
    run_id = uuid4()
    dispatched = {}

    async def enqueue(**kwargs):
        dispatched.update(kwargs)
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state="active",
            created=True,
        )

    monkeypatch.setattr(agents_sessions, "enqueue_catalog_console_turn", enqueue)

    response = await agents_sessions.create_console_turn(
        session_id=session_id,
        body=agents_sessions.ConsoleTurnCreate(message="first message", client_request_id="request-1"),
        db=None,
        auth=SimpleNamespace(owner_id=1),
        _single=None,
    )

    assert response.turn_id == turn_id
    assert response.run_id == run_id
    assert response.state == "active"
    assert dispatched == {
        "owner_id": 1,
        "session_id": session_id,
        "message": "first message",
        "client_request_id": "request-1",
    }


def test_helm_launch_cannot_acquire_a_console_execution_owner(tmp_path):
    """Console dispatch cannot take execution ownership from a Helm session."""
    engine = create_catalog_engine(tmp_path / "catalog-launch-target.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id = uuid4()
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    now = datetime.now(UTC).replace(microsecond=0)
    created = store.create_local_launch(
        launch={
            "owner_id": 1,
            "git_repo": None,
            "git_branch": None,
            "started_at": now,
            "expires_at": (now + timedelta(minutes=5)),
            "plan": {
                "session_id": str(session_id),
                "provider": "pi",
                "provider_session_id": None,
                "device_id": "cinder",
                "cwd": "/tmp/pi-dogfood",
                "project": "pi-dogfood",
                "display_name": "ai",
                "managed_session_name": "pi-managed-1",
                "permission_mode": "provider_local",
                "launch_actor": "cli",
                "launch_surface": "qa",
                "managed_transport": "pi_helm_channel",
                "attach_command": "",
                "provider_config": {
                    "pi_provider": "openrouter",
                    "model": "deepseek/deepseek-v4-flash-0731",
                },
            },
        }
    )
    assert created["created"] is True
    turn = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "count to three",
            "client_request_id": "pi-turn-1",
            "created_at": now,
        }
    )
    assert turn == {"found": True, "unavailable": "execution_owner_conflict"}


def _seed_branch_parent(engine, *, owner_id: int = 1):
    """A Helm parent that has a provider thread to fork from."""

    now = datetime.now(UTC)
    parent_id = str(uuid4())
    parent_thread_id = str(uuid4())
    with Session(engine) as db:
        db.add_all(
            [
                LiveUser(id=owner_id, email="owner@example.com", is_active=True),
                LiveSessionCatalog(
                    session_id=parent_id,
                    provider="codex",
                    environment="production",
                    origin_kind="managed_local",
                    project="longhouse",
                    cwd="/tmp/longhouse",
                    device_id="cinder",
                    started_at=now,
                    last_activity_at=now,
                    primary_thread_id=parent_thread_id,
                    created_at=now,
                    updated_at=now,
                ),
                LiveSessionThread(
                    id=parent_thread_id,
                    session_id=parent_id,
                    provider="codex",
                    device_id="cinder",
                    cwd="/tmp/longhouse",
                    branch_kind="root",
                    is_primary=1,
                    created_at=now,
                    updated_at=now,
                ),
                # Ownership is durable evidence, not a catalog column: the
                # store fails closed unless a row explicitly binds the owner.
                LiveSession(
                    session_id=parent_id,
                    owner_id=owner_id,
                    provider="codex",
                    device_id="cinder",
                    started_at=now,
                ),
                LiveSessionThreadAlias(
                    thread_id=parent_thread_id,
                    provider="codex",
                    alias_kind="provider_session_id",
                    alias_value="parent-provider-thread",
                    first_seen_at=now,
                    last_seen_at=now,
                ),
            ]
        )
        db.commit()
    return parent_id, parent_thread_id, now


def _branch_request(parent_id, *, now, owner_id=1, client_request_id="branch-1", message="keep going"):
    return {
        "parent_session_id": parent_id,
        "session_id": str(uuid4()),
        "thread_id": str(uuid4()),
        "owner_id": owner_id,
        "message": message,
        "client_request_id": client_request_id,
        "created_at": now,
    }


def test_branch_create_persists_child_lineage_and_first_turn_together(tmp_path):
    """Create and first turn are one transaction, and the turn forks.

    They were two catalogd RPCs in two transactions, which left a window where
    the parent could be resumed between them -- changing the thread the fork
    would be taken from -- and a client that died in the gap would leave an
    empty session nobody asked for.
    """

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    parent_id, parent_thread_id, now = _seed_branch_parent(engine)

    request = _branch_request(parent_id, now=now)
    result = CatalogStore(engine).create_branch_session(data=request)

    assert result["created"] is True
    turn = result["turn"]
    # A branch's first turn forks and never resumes: the child owns no thread
    # yet, so a resume identity here would be the parent's and would continue it.
    assert turn["fork_from_provider_thread_id"] == "parent-provider-thread"
    assert turn["resume_provider_thread_id"] is None
    assert turn["state"] == "starting"

    with Session(engine) as db:
        child_thread = db.get(LiveSessionThread, request["thread_id"])
        assert child_thread.parent_thread_id == parent_thread_id
        assert child_thread.parent_session_id == parent_id
        assert child_thread.branch_kind == "fork"
        # Provider-tier lineage rides the non-routing alias kind; the routing
        # alias belongs to whichever thread owns that provider session, and the
        # child claims its own once the fork returns a new id.
        alias = db.query(LiveSessionThreadAlias).filter(LiveSessionThreadAlias.thread_id == request["thread_id"]).one()
        assert alias.alias_kind == "forked_from_provider_session_id"
        assert alias.alias_value == "parent-provider-thread"
        assert db.query(LiveConsoleTurn).count() == 1
        assert db.query(LiveSessionRun).count() == 1


def test_branch_runs_at_the_effort_its_parent_was_launched_with(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    parent_id, parent_thread_id, now = _seed_branch_parent(engine)
    with Session(engine) as db:
        db.get(LiveSessionThread, parent_thread_id).provider_config_json = '{"effort": "low", "model": "m"}'
        db.commit()

    request = _branch_request(parent_id, now=now)
    result = CatalogStore(engine).create_branch_session(data=request)

    assert result["turn"]["provider_config"]["effort"] == "low"
    with Session(engine) as db:
        assert '"effort": "low"' in db.get(LiveSessionThread, request["thread_id"]).provider_config_json


def test_branch_create_replay_is_keyed_on_the_parent(tmp_path):
    """A retry must not create a second branch.

    Replay cannot key on the child's own session id the way an ordinary console
    turn does: on a retry the child does not exist yet, so the parent plus the
    client request id is the only identity the request has.
    """

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    parent_id, _parent_thread_id, now = _seed_branch_parent(engine)
    store = CatalogStore(engine)

    first = store.create_branch_session(data=_branch_request(parent_id, now=now))
    replay = store.create_branch_session(data=_branch_request(parent_id, now=now))

    assert first["created"] is True
    assert replay["created"] is False
    assert replay["idempotency_conflict"] is False
    assert replay["session_id"] == first["session_id"]
    with Session(engine) as db:
        assert db.query(LiveSessionInputReceipt).count() == 1
        assert db.query(LiveConsoleTurn).count() == 1

    # Same key, different content is a conflict rather than a silent second
    # branch or a silently ignored edit.
    conflict = store.create_branch_session(data=_branch_request(parent_id, now=now, message="different"))
    assert conflict["created"] is False
    assert conflict["idempotency_conflict"] is True
    assert conflict["turn"] is None


def test_branch_create_refuses_a_parent_with_no_provider_thread(tmp_path):
    """Nothing to fork from is a typed refusal, not a half-made session."""

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    parent_id, parent_thread_id, now = _seed_branch_parent(engine)
    with Session(engine) as db:
        db.query(LiveSessionThreadAlias).filter(LiveSessionThreadAlias.thread_id == parent_thread_id).delete()
        db.commit()

    result = CatalogStore(engine).create_branch_session(data=_branch_request(parent_id, now=now))

    assert result == {"found": True, "unavailable": "provider_identity_missing"}
    with Session(engine) as db:
        assert db.query(LiveConsoleTurn).count() == 0
        assert db.query(LiveSessionCatalog).count() == 1


def test_branch_create_refuses_another_owners_session(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    parent_id, _parent_thread_id, now = _seed_branch_parent(engine)

    result = CatalogStore(engine).create_branch_session(data=_branch_request(parent_id, now=now, owner_id=42))

    assert result == {"found": False}


def test_console_run_terminal_settles_turn_run_and_fifo_in_one_runtime_transaction(tmp_path, monkeypatch):
    """The adapter's terminal_signal is the Console turn's only result.

    Before, the runtime batch ended the run in one catalog transaction and the
    HTTP route settled the turn in a second call, so a failure between them left
    an ended run under an `active` turn that also blocked the thread's FIFO.
    """

    engine = create_catalog_engine(tmp_path / "console-terminal.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id = uuid4()
    thread_id = uuid4()
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "omp",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "started_at": datetime.now(UTC),
        }
    )
    first = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "first",
            "client_request_id": "terminal-1",
            "created_at": datetime.now(UTC),
        }
    )["turn"]
    second = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "second",
            "client_request_id": "terminal-2",
            "created_at": datetime.now(UTC),
        }
    )["turn"]
    store.update_console_turn(
        data={
            "owner_id": 1,
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": "omp",
            "device_id": "cinder",
            "turn_id": first["turn_id"],
            "run_id": first["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": datetime.now(UTC),
        }
    )
    ended_at = datetime.now(UTC) + timedelta(seconds=1)
    terminal = RuntimeEventIngest(
        runtime_key=f"omp:{session_id}",
        session_id=session_id,
        thread_id=thread_id,
        run_id=first["run_id"],
        provider="omp",
        device_id="cinder",
        source="omp_print",
        kind="terminal_signal",
        occurred_at=ended_at,
        dedupe_key=f"omp-print:{session_id}:{first['run_id']}:terminal",
        payload={"terminal_state": "run_completed", "exit_code": 0},
    )

    # A failure anywhere in the batch commits none of the three.
    import zerg.catalogd.store as store_module

    real_settle = store_module._settle_console_turn

    def _crash(*args, **kwargs):
        raise RuntimeError("simulated catalog failure mid-settlement")

    patch_store_global(monkeypatch, "_settle_console_turn", _crash)
    with pytest.raises(RuntimeError):
        store.apply_session_runtime(events=[terminal])
    with Session(engine) as db:
        assert db.get(LiveConsoleTurn, first["turn_id"]).state == "active"
        assert db.get(LiveSessionRun, first["run_id"]).ended_at is None
    patch_store_global(monkeypatch, "_settle_console_turn", real_settle)

    applied = store.apply_session_runtime(events=[terminal])
    [claimed] = applied["console_next_turns"]
    assert claimed["owner_id"] == 1
    assert claimed["turn"]["turn_id"] == second["turn_id"]
    assert claimed["turn"]["state"] == "starting"
    with Session(engine) as db:
        turn = db.get(LiveConsoleTurn, first["turn_id"])
        run = db.get(LiveSessionRun, first["run_id"])
        catalog = db.get(LiveSessionCatalog, str(session_id))
        assert turn.state == "completed"
        # The reducer's exit status for the same signal is kept, not replaced
        # by the generic turn outcome.
        assert run.ended_at is not None and run.exit_status == "exit_0"
        assert catalog.last_console_result_outcome == "completed"
        assert db.get(LiveConsoleTurn, second["turn_id"]).run_id == claimed["turn"]["run_id"]

    read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    served = project_catalog_session_facts(
        read["legacy_facts"],
        observed_at=datetime.fromisoformat(read["observed_at"]),
        canonical_heads=read["heads"],
        commit_seq=int(read["commit_seq"]),
    ).session_state
    # The served run is the claimed next run; the settled one is history.
    assert served.run is not None and served.run.id == claimed["turn"]["run_id"]
    assert served.run.lifecycle == "starting"

    # Redelivery of the same terminal (the dispatch crashed) redispatches the
    # durable claim by its idempotent run_id instead of claiming a second one.
    replayed = store.apply_session_runtime(events=[terminal])
    assert [item["turn"]["run_id"] for item in replayed["console_next_turns"]] == [claimed["turn"]["run_id"]]

    # A conflicting outcome for a settled turn changes nothing.
    conflicting = terminal.model_copy(update={"payload": {"terminal_state": "run_failed"}, "dedupe_key": f"conflict:{first['run_id']}"})
    assert store.apply_session_runtime(events=[conflicting])["console_next_turns"] == []
    with Session(engine) as db:
        assert db.get(LiveConsoleTurn, first["turn_id"]).state == "completed"
        assert db.get(LiveSessionRun, first["run_id"]).exit_status == "exit_0"


@pytest.mark.parametrize(
    ("provider", "payload", "expected_error_code", "expected_error"),
    [
        # An untyped failure is classified from the provider's words: a 401 is a rejected credential.
        (
            "codex",
            {"terminal_state": "run_failed", "stderr_tail": "Codex turn ended with status failed: 401 Unauthorized"},
            "provider_auth_invalid",
            "run_failed: Codex turn ended with status failed: 401 Unauthorized",
        ),
        (
            "codex",
            {"terminal_state": "run_failed", "stderr_tail": "Codex turn ended with status failed: the frobnicator exploded"},
            None,
            "run_failed: Codex turn ended with status failed: the frobnicator exploded",
        ),
        (
            "codex",
            {"terminal_state": "run_failed", "terminal_reason": "provider_auth_invalid"},
            "provider_auth_invalid",
            "Codex rejected its OpenAI credential; run `codex login` on the selected machine.",
        ),
        (
            "omp",
            {"terminal_state": "run_failed", "terminal_reason": "provider_auth_missing"},
            "provider_auth_missing",
            "OMP has no OpenAI credential; run `omp /login` on the selected machine.",
        ),
        (
            "omp",
            {
                "terminal_state": "run_failed",
                "terminal_reason": "provider_auth_helper_failed",
                "stderr_tail": "omp-openai-key: target dev unavailable: credential helper timed out",
            },
            "provider_auth_helper_failed",
            "OMP's OpenAI credential helper failed on the selected machine; inspect its error there. "
            "Helper reported: omp-openai-key: target dev unavailable: credential helper timed out",
        ),
        (
            "claude",
            {"terminal_state": "run_failed", "terminal_reason": "provider_auth_required"},
            "provider_auth_required",
            "Claude requires authentication; sign in to Claude on the selected machine.",
        ),
    ],
)
def test_console_run_failure_keeps_typed_provider_reason(tmp_path, provider, payload, expected_error_code, expected_error):
    engine = create_catalog_engine(tmp_path / "console-failure.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id, thread_id = uuid4(), uuid4()
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": provider,
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "started_at": datetime.now(UTC),
        }
    )
    turn = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "hello",
            "client_request_id": "failure-1",
            "created_at": datetime.now(UTC),
        }
    )["turn"]
    store.update_console_turn(
        data={
            "owner_id": 1,
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": provider,
            "device_id": "cinder",
            "turn_id": turn["turn_id"],
            "run_id": turn["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": datetime.now(UTC),
        }
    )
    store.apply_session_runtime(
        events=[
            RuntimeEventIngest(
                runtime_key=f"{provider}:{session_id}",
                session_id=session_id,
                thread_id=thread_id,
                run_id=turn["run_id"],
                provider=provider,
                device_id="cinder",
                source=f"{provider}_console",
                kind="terminal_signal",
                occurred_at=datetime.now(UTC) + timedelta(seconds=1),
                dedupe_key=f"{provider}:{session_id}:{turn['run_id']}:terminal",
                payload=payload,
            )
        ]
    )
    with Session(engine) as db:
        settled = db.get(LiveConsoleTurn, turn["turn_id"])
        assert settled.state == "failed"
        assert settled.error == expected_error
        receipt = db.get(LiveSessionInputReceipt, settled.receipt_id)
        assert receipt.status == "failed"
        assert json.loads(receipt.error_json) == {"code": expected_error_code, "message": expected_error}


def _seed_console_wake_target(engine, store, *, session_id, thread_id, provider_thread_id="provider-thread-1"):
    now = datetime.now(UTC)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="wake-console@example.com", is_active=True))
        db.commit()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "claude",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "started_at": now,
        }
    )
    with Session(engine) as db:
        db.add(
            LiveSessionThreadAlias(
                thread_id=str(thread_id),
                provider="claude",
                alias_kind="provider_session_id",
                alias_value=provider_thread_id,
                first_seen_at=now,
                last_seen_at=now,
            )
        )
        db.commit()
    return provider_thread_id


def _console_runtime_terminal(*, session_id, thread_id, run_id, occurred_at, dedupe_key):
    return RuntimeEventIngest(
        runtime_key=f"claude:{session_id}",
        session_id=session_id,
        thread_id=thread_id,
        run_id=run_id,
        provider="claude",
        device_id="cinder",
        source="claude_console",
        kind="terminal_signal",
        occurred_at=occurred_at,
        dedupe_key=dedupe_key,
        payload={"terminal_state": "run_completed", "exit_code": 0},
    )


def _wake_console_session_state(store, session_id):
    read = store.read_shadow_session_state(session_id=str(session_id), owner_id=1)
    return project_catalog_session_facts(
        read["legacy_facts"],
        observed_at=datetime.fromisoformat(read["observed_at"]),
        canonical_heads=read["heads"],
        commit_seq=int(read["commit_seq"]),
    )


@pytest.mark.asyncio
async def test_console_wake_signal_is_idempotent_fifo_and_dispatches_wake_payload(tmp_path):
    from zerg.services.console_turns import dispatch_catalog_claimed_turn

    engine = create_catalog_engine(tmp_path / "console-wake.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id, thread_id = uuid4(), uuid4()
    provider_thread_id = _seed_console_wake_target(engine, store, session_id=session_id, thread_id=thread_id)
    now = datetime.now(UTC)
    first = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "the user turn",
            "client_request_id": "wake-test-user-1",
            "created_at": now,
        }
    )["turn"]
    store.update_console_turn(
        data={
            "owner_id": 1,
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": "claude",
            "device_id": "cinder",
            "turn_id": first["turn_id"],
            "run_id": first["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": now + timedelta(seconds=1),
        }
    )
    invocation_id = str(uuid4())
    wake_id = f"{invocation_id}:1"
    wake = RuntimeEventIngest(
        runtime_key=f"claude:{session_id}",
        session_id=session_id,
        thread_id=thread_id,
        provider="claude",
        device_id="cinder",
        source="claude_console",
        kind="wake_signal",
        occurred_at=now + timedelta(seconds=2),
        dedupe_key="claude-console-wake-1",
        payload={
            "invocation_id": invocation_id,
            "wake_id": wake_id,
            "provider_thread_id": provider_thread_id,
            "trigger": {
                "kind": "monitor_event",
                "task_ids": ["monitor-1"],
                "summary": "the branch is ready",
            },
        },
    )

    queued = store.apply_session_runtime(events=[wake])
    assert queued["console_next_turns"] == []
    duplicate = wake.model_copy(update={"occurred_at": now + timedelta(seconds=3), "dedupe_key": "claude-console-wake-duplicate"})
    assert store.apply_session_runtime(events=[duplicate])["console_next_turns"] == []
    with Session(engine) as db:
        wake_turns = db.query(LiveConsoleTurn).filter_by(session_id=str(session_id), origin="wake").all()
        assert len(wake_turns) == 1
        assert wake_turns[0].state == "queued"
        assert wake_turns[0].wake_id == wake_id
        assert wake_turns[0].invocation_id == invocation_id
        receipt = db.get(LiveSessionInputReceipt, wake_turns[0].receipt_id)
        assert receipt.text == "Monitor event: the branch is ready"
        # The receipt itself says it is a wake; reads no longer borrow the turn's.
        assert receipt.origin == "wake"

    terminal = _console_runtime_terminal(
        session_id=session_id,
        thread_id=thread_id,
        run_id=UUID(first["run_id"]),
        occurred_at=now + timedelta(seconds=4),
        dedupe_key="claude-console-user-turn-terminal",
    )
    [claimed] = store.apply_session_runtime(events=[terminal])["console_next_turns"]
    assert claimed["turn"]["origin"] == "wake"
    assert claimed["turn"]["resume_provider_thread_id"] == provider_thread_id

    class FakeCatalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.update.v2"
            return {
                "found": True,
                "applied": True,
                "turn": {**claimed["turn"], "state": "active"},
                "next_turn": None,
            }

    class FakeControl:
        command = None

        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    control = FakeControl()
    await dispatch_catalog_claimed_turn(
        owner_id=1,
        turn=claimed["turn"],
        client=FakeCatalog(),
        registry=control,
    )
    assert control.command["command_type"] == "session.turn.start"
    assert control.command["payload"]["origin"] == "wake"
    assert control.command["payload"]["wake_id"] == wake_id
    assert control.command["payload"]["invocation_id"] == invocation_id
    assert control.command["payload"]["message"] == "Monitor event: the branch is ready"
    assert control.command["payload"]["resume_provider_thread_id"] == provider_thread_id


@pytest.mark.asyncio
async def test_ended_console_run_serves_and_clears_delegation_then_accepts_user_turn(tmp_path, monkeypatch):
    from zerg.services.console_turns import dispatch_catalog_claimed_turn

    engine = create_catalog_engine(tmp_path / "console-parked.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    session_id, thread_id = uuid4(), uuid4()
    provider_thread_id = _seed_console_wake_target(engine, store, session_id=session_id, thread_id=thread_id)

    class OnlineRegistry:
        def is_online(self, **_kwargs):
            return True

        def info(self, **_kwargs):
            return SimpleNamespace(machine_name="cinder")

        def supports(self, **_kwargs):
            return True

    monkeypatch.setattr("zerg.services.live_catalog_timeline.get_machine_control_channel_registry", lambda: OnlineRegistry())

    now = datetime.now(UTC)
    first = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "start background work",
            "client_request_id": "parked-user-1",
            "created_at": now,
        }
    )["turn"]
    store.update_console_turn(
        data={
            "owner_id": 1,
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": "claude",
            "device_id": "cinder",
            "turn_id": first["turn_id"],
            "run_id": first["run_id"],
            "state": "active",
            "expected_state": "starting",
            "updated_at": now + timedelta(seconds=1),
        }
    )
    terminal = _console_runtime_terminal(
        session_id=session_id,
        thread_id=thread_id,
        run_id=UUID(first["run_id"]),
        occurred_at=now + timedelta(seconds=2),
        dedupe_key="claude-console-parked-terminal",
    )
    delegation = RuntimeEventIngest(
        runtime_key=f"claude:{session_id}",
        session_id=session_id,
        thread_id=thread_id,
        run_id=UUID(first["run_id"]),
        provider="claude",
        device_id="cinder",
        source="claude_console",
        kind="delegation_signal",
        occurred_at=now + timedelta(seconds=3),
        dedupe_key="claude-console-parked-snapshot",
        payload={
            "delegation": {
                "count": 1,
                "kinds": {"monitor": 1},
                "items": [{"id": "monitor-1", "kind": "monitor", "status": "running", "description": "watch the branch"}],
                "recent_items": [],
                "observed_at": (now + timedelta(seconds=3)).isoformat(),
            }
        },
    )
    store.apply_session_runtime(events=[terminal, delegation])
    parked = _wake_console_session_state(store, session_id)
    assert parked.session_state.run is not None and parked.session_state.run.lifecycle == "ended"
    assert parked.session_state.activity.state != "thinking"
    assert parked.session_state.delegation.state == "pending"
    assert parked.session_state.delegation.count == 1
    assert parked.session_state.control.actions.interrupt.state == "available"
    assert parked.session_state.presentation.primary.label == "1 monitor still running"
    assert parked.runtime_display.headline == "1 monitor still running"
    assert parked.capabilities.composer_enabled is True

    empty = delegation.model_copy(
        update={
            "occurred_at": now + timedelta(seconds=4),
            "dedupe_key": "claude-console-parked-empty",
            "payload": {
                "delegation": {
                    "count": 0,
                    "kinds": {},
                    "items": [],
                    "recent_items": [],
                    "observed_at": (now + timedelta(seconds=4)).isoformat(),
                }
            },
        }
    )
    store.apply_session_runtime(events=[empty])
    cleared = _wake_console_session_state(store, session_id)
    assert cleared.session_state.delegation.state == "none"
    assert cleared.session_state.delegation.items == []
    assert cleared.session_state.activity.state != "thinking"
    assert cleared.session_state.presentation.primary.label == "Idle"
    assert cleared.capabilities.composer_enabled is True

    user_turn = store.enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 1,
            "message": "continue while the monitor is parked",
            "client_request_id": "parked-user-2",
            "created_at": now + timedelta(seconds=5),
        }
    )["turn"]
    assert user_turn["state"] == "starting"
    assert user_turn["origin"] == "user"
    assert user_turn["resume_provider_thread_id"] == provider_thread_id

    class FakeCatalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.console.turn.update.v2"
            return {"found": True, "applied": True, "turn": {**user_turn, "state": "active"}, "next_turn": None}

    class FakeControl:
        command = None

        def supports(self, **_kwargs):
            return True

        async def send_command(self, **kwargs):
            self.command = kwargs
            return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)

    control = FakeControl()
    await dispatch_catalog_claimed_turn(owner_id=1, turn=user_turn, client=FakeCatalog(), registry=control)
    assert control.command["payload"]["origin"] == "user"
    assert control.command["payload"]["message"] == "continue while the monitor is parked"
    assert control.command["payload"]["resume_provider_thread_id"] == provider_thread_id
    assert "wake_id" not in control.command["payload"]
