from __future__ import annotations

import hashlib
import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import uuid4

import pytest
from sqlalchemy import event
from sqlalchemy.exc import DBAPIError
from sqlalchemy.exc import SQLAlchemyError

from tests_lite._catalog_store_patch import patch_store_global

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.catalogd.store as catalog_store
from zerg.catalogd import server as catalog_server
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import FactHead
from zerg.catalogd.models import FactParityDelta
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store_mixins.machines import HEARTBEAT_CLEAR_WINDOW
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import validate_machine_evidence_identities
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.routers.heartbeat import ManagedSessionLeaseIn
from zerg.provider_contract.managed_provider_contracts import require_contract_for_provider


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-heartbeat-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _heartbeat(*, device_id: str, received_at: datetime, digest: str) -> dict:
    return {
        "device_id": device_id,
        "received_at": received_at.isoformat(),
        "version": "engine-test",
        "last_ship_at": None,
        "last_ship_attempt_at": None,
        "last_ship_result": "ok",
        "last_ship_latency_ms": 12,
        "last_ship_http_status": 200,
        "spool_pending": 0,
        "spool_dead": 0,
        "parse_errors_1h": 0,
        "ship_attempts_1h": 2,
        "ship_successes_1h": 2,
        "ship_rate_limited_1h": 0,
        "ship_server_errors_1h": 0,
        "ship_payload_rejections_1h": 0,
        "ship_payload_too_large_1h": 0,
        "ship_retryable_client_errors_1h": 0,
        "ship_connect_errors_1h": 0,
        "ship_latency_p50_ms_1h": 10,
        "ship_latency_p95_ms_1h": 20,
        "disk_free_bytes": 1_000_000,
        "is_offline": 0,
        "raw_json": "{}",
        "sessions_digest": digest,
        "sessions_sequence": 9,
    }


def _lease(
    *,
    session_id: str,
    observed_at: datetime,
    provider: str = "codex",
    state: str = "attached",
) -> dict:
    return {
        "session_id": session_id,
        "provider": provider,
        "machine_id": "cinder",
        "sequence": 4,
        "state": state,
        "bridge_status": "ready",
        "thread_subscription_status": "subscribed",
        "observed_at": observed_at.isoformat(),
        "lease_ttl_ms": 900_000,
    }


def test_catalogd_managed_lease_contract_matches_heartbeat_schema():
    assert catalog_server._MANAGED_LEASE_FIELDS == set(ManagedSessionLeaseIn.model_fields)


def _schema_v3_evidence(*, session_id: str, run_id: str, observed_at: datetime) -> dict:
    fact = {
        "authority_class": "provider_runtime",
        "provider": "codex",
        "session_id": session_id,
        "run_id": run_id,
        "kind": "idle",
        "raw_kind": "idle",
        "source": "phase_ledger",
        "observed_at": observed_at.isoformat(),
        "valid_until": (observed_at + timedelta(minutes=2)).isoformat(),
    }
    evidence_hash = canonical_evidence_hash(fact)
    return {
        "schema_version": 3,
        "activity": [fact],
        "identities": [
            {
                "fact_family": "activity",
                "fact_index": 0,
                "subject_key": f"run:{run_id}",
                "source": "phase_ledger",
                "source_epoch": run_id,
                "source_seq": 1,
                "sequenced": True,
                "dedupe_key": hashlib.sha256(f"{run_id}:1".encode()).hexdigest(),
                "evidence_hash": evidence_hash,
            }
        ],
    }


def _schema_v3_control_evidence(
    *,
    session_id: str,
    observed_at: datetime,
    run_id: str | None = None,
    connection_id: str | None = None,
    lease_generation: str | None = None,
    provider: str = "codex",
) -> dict:
    connection_id = connection_id or str(uuid4())
    lease_generation = lease_generation or str(uuid4())
    fact = {
        "authority_class": "provider_control",
        "provider": provider,
        "session_id": session_id,
        "provider_session_id": f"provider-{session_id}",
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "run_id": run_id or str(uuid4()),
        "granted_operations": [],
        "ownership": "managed",
        "state": "attached",
        "bridge_status": "ready",
        "thread_subscription_status": "subscribed",
        "lease_ttl_ms": 900_000,
        "source": "provider_control_scan",
        "observed_at": observed_at.isoformat(),
    }
    evidence_hash = canonical_evidence_hash(fact)
    return {
        "schema_version": 3,
        "control": [fact],
        "identities": [
            {
                "fact_family": "control",
                "fact_index": 0,
                "subject_key": f"connection:{connection_id}:{lease_generation}",
                "source": "provider_control_scan",
                "source_epoch": lease_generation,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": hashlib.sha256(f"{connection_id}:{lease_generation}".encode()).hexdigest(),
                "evidence_hash": evidence_hash,
            }
        ],
    }


def _schema_v3_run_terminal_evidence(*, session_id: str, run_id: str, observed_at: datetime) -> dict:
    fact = {
        "authority_class": "exact_process_exit",
        "provider": "claude",
        "session_id": session_id,
        "run_id": run_id,
        "state": "ended",
        "end_reason": "process_gone",
        "process_role": "provider",
        "pid": 43123,
        "process_start_time": "2026-07-29T20:45:00Z",
        "boot_id": "boot-cinder",
        "source": "claude_channel_scan",
        "observed_at": observed_at.isoformat(),
    }
    return {
        "schema_version": 3,
        "run": [fact],
        "process_snapshot_scopes": [
            {
                "scope": "managed_state_files",
                "complete": True,
                "captured_at": observed_at.isoformat(),
                "machine_boot_id": "boot-cinder",
                "source": "managed_provider_scan",
                "failure_reason": None,
            }
        ],
        "identities": [
            {
                "fact_family": "run",
                "fact_index": 0,
                "subject_key": f"run:{run_id}",
                "source": "claude_channel_scan",
                "source_epoch": run_id,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": hashlib.sha256(f"{run_id}:process-gone".encode()).hexdigest(),
                "evidence_hash": canonical_evidence_hash(fact),
            }
        ],
    }


def test_schema_v2_evidence_is_retained_but_not_shadow_reduced():
    evidence = _schema_v3_evidence(session_id=str(uuid4()), run_id=str(uuid4()), observed_at=datetime.now(UTC))
    evidence["schema_version"] = 2

    status, facts = catalog_store._shadow_facts_from_heartbeat(machine_evidence=evidence)

    assert status == "unsupported_schema"
    assert facts == []


def test_schema_v3_run_terminal_requires_complete_same_boot_process_snapshot():
    evidence = _schema_v3_run_terminal_evidence(
        session_id=str(uuid4()),
        run_id=str(uuid4()),
        observed_at=datetime.now(UTC),
    )
    evidence["process_snapshot_scopes"][0]["complete"] = False

    with pytest.raises(ValueError, match="complete managed-process snapshot"):
        validate_machine_evidence_identities(evidence)


@pytest.mark.asyncio
async def test_machine_health_read_is_owner_scoped_latest_and_privacy_bounded(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert(),
            [
                {
                    "id": "owner-token",
                    "owner_id": 7,
                    "device_id": "cinder",
                    "token_hash": "a" * 64,
                    "created_at": now,
                },
                {
                    "id": "other-token",
                    "owner_id": 8,
                    "device_id": "other",
                    "token_hash": "b" * 64,
                    "created_at": now,
                },
            ],
        )
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(minutes=2),
                    "version": "old",
                    "raw_json": "{}",
                },
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(minutes=1),
                    "version": "current",
                    "raw_json": json.dumps(
                        {
                            "archive_backlog": {"padding": "x" * (200 * 1024)},
                            "history_import": {"state": "unavailable"},
                            "ship_attempts_10m": 4,
                            "private_source_path": "/private/source.jsonl",
                        }
                    ),
                },
                {
                    "device_id": "other",
                    "received_at": now,
                    "version": "other-owner",
                    "raw_json": "{}",
                },
            ],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call(
            "machine.health.list.v2",
            {
                "owner_id": 7,
                "device_id": None,
                "recent_after": (now - timedelta(hours=1)).isoformat(),
                "limit": 100,
                "include_tokenless": False,
            },
        )
        assert len(result["heartbeats"]) == 1
        heartbeat = result["heartbeats"][0]
        assert heartbeat["device_id"] == "cinder"
        assert heartbeat["version"] == "current"
        projected_raw = json.loads(heartbeat["raw_json"])
        assert len(heartbeat["raw_json"].encode("utf-8")) <= 32 * 1024
        assert projected_raw == {
            "history_import": {"state": "unavailable"},
            "ship_attempts_10m": 4,
        }
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_heartbeat_apply_is_atomic_replay_safe_and_reconciles_snapshot(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    current_id = str(uuid4())
    missing_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(minutes=1),
                    "sessions_digest": "old-digest",
                },
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(days=31),
                    "sessions_digest": "stale",
                },
                {
                    "device_id": "other",
                    "received_at": now - timedelta(days=31),
                    "sessions_digest": "other-stale",
                },
            ],
        )
        connection.execute(
            LiveControlLease.__table__.insert().values(
                session_id=missing_id,
                provider="codex",
                device_id="cinder",
                state="attached",
                heartbeat_at=now - timedelta(minutes=1),
            )
        )
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id=missing_id,
                provider="codex",
                device_id="cinder",
                state="attached",
                last_seen_at=now - timedelta(minutes=1),
                updated_at=now - timedelta(minutes=1),
            )
        )
    engine.dispose()

    params = {
        "heartbeat": _heartbeat(device_id="cinder", received_at=now, digest="new-digest"),
        "managed_leases": [_lease(session_id=current_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = await client.call("machine.heartbeat.apply.v2", params)
        replay = await client.call("machine.heartbeat.apply.v2", params)
        assert first["previous_sessions_digest"] == "old-digest"
        assert first["exact_replay"] is False
        assert first["commit_seq"] == "1"
        assert set(first["touched_session_ids"]) == {current_id, missing_id}
        assert replay == {**first, "exact_replay": True}

        changed = {**params, "heartbeat": {**params["heartbeat"], "version": "different"}}
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("machine.heartbeat.apply.v2", changed)
        assert exc_info.value.code == "conflict"
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        stamps = (
            connection.execute(LiveHeartbeatStamp.__table__.select().order_by(LiveHeartbeatStamp.device_id, LiveHeartbeatStamp.received_at))
            .mappings()
            .all()
        )
        # The heartbeat no longer sweeps stamps past retention; maintenance does.
        assert [(row["device_id"], row["sessions_digest"]) for row in stamps] == [
            ("cinder", "stale"),
            ("cinder", "old-digest"),
            ("cinder", "new-digest"),
            ("other", "other-stale"),
        ]
        assert CatalogStore(engine).prune_heartbeat_stamps()["deleted"] == 2
        assert connection.execute(LiveArchiveOutbox.__table__.select()).first() is None
        current_stamp = next(row for row in stamps if row["sessions_digest"] == "new-digest")
        assert len(current_stamp["request_sha256"]) == 64
        assert json.loads(current_stamp["catalog_result_json"])["commit_seq"] == "1"
        leases = {row["session_id"]: row["state"] for row in connection.execute(LiveControlLease.__table__.select()).mappings()}
        sessions = {row["session_id"]: row["state"] for row in connection.execute(LiveSession.__table__.select()).mappings()}
        assert leases == {current_id: "attached", missing_id: "missing"}
        assert sessions == {current_id: "attached", missing_id: "missing"}
    engine.dispose()


@pytest.mark.asyncio
async def test_heartbeat_apply_rejects_unbounded_or_malformed_contract(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    now = datetime.now(UTC).replace(microsecond=0)
    try:
        params = {
            "heartbeat": _heartbeat(device_id="cinder", received_at=now, digest="digest"),
            "managed_leases": [],
            "managed_leases_present": True,
            "owner_id": 7,
        }
        params["heartbeat"]["unexpected"] = True
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("machine.heartbeat.apply.v2", params)
        assert exc_info.value.code == "invalid_request"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_shadow_reducer_uses_heartbeat_transaction_and_one_commit_sequence(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    run_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=run_id, observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="digest-1")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = await client.call("machine.heartbeat.apply.v2", params)
        replay = await client.call("machine.heartbeat.apply.v2", params)
        duplicate_params = {
            **params,
            "heartbeat": {
                **heartbeat,
                "received_at": (now + timedelta(seconds=1)).isoformat(),
                "sessions_digest": "digest-2",
            },
        }
        duplicate = await client.call("machine.heartbeat.apply.v2", duplicate_params)
    finally:
        await client.close()
        await daemon.close()

    assert first["commit_seq"] == "1"
    assert first["shadow_reducer"] == {
        "status": "applied",
        "changed_heads": 1,
        # The route wakes these sessions' viewers: the state label is computed
        # from the head this heartbeat just replaced.
        "changed_session_ids": [session_id],
        "duplicates": 0,
        "coalesced_renewals": 0,
        "stale": 0,
        "conflicts": 0,
        "identity_binding": {"bound": 0, "matched": 0, "unbound": 0, "mismatched": 0},
        "run_terminal": {"ended": 0, "already_ended": 0, "unbound": 0},
    }
    assert replay == {**first, "exact_replay": True}
    assert duplicate["commit_seq"] == "2"
    assert duplicate["shadow_reducer"]["changed_heads"] == 0
    assert duplicate["shadow_reducer"]["changed_session_ids"] == []
    assert duplicate["shadow_reducer"]["duplicates"] == 1

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        head = connection.execute(FactHead.__table__.select()).mappings().one()
        assert head["subject_key"] == f"run:{run_id}"
        assert head["session_id"] == session_id
        assert head["updated_commit_seq"] == 1
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).fetchall()
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_reducer_ends_exact_run_from_execution_owner_process_exit(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    database_path, socket_path = daemon_paths
    started_at = datetime.now(UTC).replace(microsecond=0) - timedelta(minutes=5)
    observed_at = started_at + timedelta(minutes=4)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="claude",
                environment="production",
                device_id="cinder",
                started_at=started_at,
                primary_thread_id=thread_id,
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="claude",
                branch_kind="root",
                is_primary=1,
                created_at=started_at,
                updated_at=started_at,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="claude",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=started_at,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                control_plane="claude_channel",
                acquisition_kind="spawned_control",
                state="detached",
                device_id="cinder",
                can_send_input=1,
                can_interrupt=1,
                can_terminate=1,
                can_tail_output=1,
                can_resume=1,
                acquired_at=started_at,
                last_health_at=started_at,
            )
        )
    engine.dispose()

    evidence = _schema_v3_run_terminal_evidence(
        session_id=session_id,
        run_id=run_id,
        observed_at=observed_at,
    )
    heartbeat = _heartbeat(device_id="cinder", received_at=observed_at, digest="run-terminal")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [],
        "managed_leases_present": True,
        "owner_id": 7,
    }
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
        replay = await client.call(
            "machine.heartbeat.apply.v2",
            {
                **params,
                "heartbeat": {
                    **heartbeat,
                    "received_at": (observed_at + timedelta(seconds=1)).isoformat(),
                    "sessions_digest": "run-terminal-replay",
                },
            },
        )
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_reducer"]["run_terminal"] == {"ended": 1, "already_ended": 0, "unbound": 0}
    assert replay["shadow_reducer"]["run_terminal"] == {"ended": 0, "already_ended": 1, "unbound": 0}
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        run = connection.execute(LiveSessionRun.__table__.select()).mappings().one()
        control = connection.execute(LiveSessionConnection.__table__.select()).mappings().one()
    engine.dispose()
    assert run["ended_at"].replace(tzinfo=UTC) == observed_at
    assert run["exit_status"] == "process_gone"
    assert control["state"] == "ended"
    assert control["released_at"].replace(tzinfo=UTC) == observed_at
    assert control["last_health_at"].replace(tzinfo=UTC) == observed_at
    assert {control[key] for key in ("can_send_input", "can_interrupt", "can_terminate", "can_tail_output", "can_resume")} == {0}


def _seed_open_managed_run(
    connection,
    *,
    session_id: str,
    thread_id: str,
    run_id: str,
    started_at: datetime,
    origin_kind: str | None = None,
    connection_state: str = "detached",
    connection_health_at: datetime | None = None,
) -> None:
    """Seed one open managed run the way catalogd's launch transaction leaves it."""

    connection.execute(
        LiveSessionCatalog.__table__.insert().values(
            session_id=session_id,
            provider="claude",
            environment="development",
            device_id="cinder",
            started_at=started_at,
            primary_thread_id=thread_id,
            origin_kind=origin_kind,
        )
    )
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id,
            session_id=session_id,
            provider="claude",
            branch_kind="root",
            is_primary=1,
            created_at=started_at,
            updated_at=started_at,
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id,
            thread_id=thread_id,
            provider="claude",
            host_id="cinder",
            launch_origin="longhouse_spawned",
            started_at=started_at,
        )
    )
    connection.execute(
        LiveSessionConnection.__table__.insert().values(
            run_id=run_id,
            # The provider's real control plane: guessing one makes an absent
            # snapshot attach a second connection and stops testing the shape.
            control_plane=require_contract_for_provider("claude").control_plane,
            acquisition_kind="spawned_control",
            state=connection_state,
            device_id="cinder",
            can_send_input=1,
            can_interrupt=1,
            can_terminate=1,
            can_tail_output=1,
            can_resume=1,
            acquired_at=started_at,
            last_health_at=connection_health_at or started_at,
        )
    )
    connection.execute(
        LiveSession.__table__.insert().values(
            session_id=session_id,
            provider="claude",
            device_id="cinder",
            state="attached",
            last_seen_at=started_at,
            updated_at=started_at,
        )
    )
    connection.execute(
        LiveControlLease.__table__.insert().values(
            session_id=session_id,
            provider="claude",
            device_id="cinder",
            state="attached",
            heartbeat_at=started_at,
        )
    )


def _seed_long_absent_run(connection, *, session_id: str, run_id: str, thread_id: str, started_at, missing_since) -> None:
    _seed_open_managed_run(
        connection,
        session_id=session_id,
        thread_id=thread_id,
        run_id=run_id,
        started_at=started_at,
        origin_kind=None,
    )
    connection.execute(
        LiveSession.__table__.update()
        .where(LiveSession.__table__.c.session_id == session_id)
        .values(state="missing", updated_at=missing_since)
    )
    connection.execute(
        # The absence clock is this lease stamp: when the omission was accepted.
        LiveControlLease.__table__.update()
        .where(LiveControlLease.__table__.c.session_id == session_id)
        .values(state="missing", heartbeat_at=missing_since)
    )


@pytest.mark.asyncio
async def test_heartbeat_absence_never_ends_a_run_even_when_it_is_old(daemon_paths):
    """Accepted absence is recorded; it is never a run termination.

    A machine that stops enumerating a session has said nothing about whether the
    execution ended -- it may be asleep with a live provider. The session and
    lease record the omission; `ended_at` waits for terminal evidence, which is
    what keeps "one execution owner" rested on evidence rather than on silence.
    """

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        _seed_long_absent_run(
            connection,
            session_id=session_id,
            thread_id=thread_id,
            run_id=run_id,
            started_at=now - timedelta(days=2),
            missing_since=now - timedelta(hours=25),
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "machine.heartbeat.apply.v2",
            {
                "heartbeat": _heartbeat(device_id="cinder", received_at=now, digest="old-absence"),
                "managed_leases": [],
                "managed_leases_present": True,
                "owner_id": 7,
            },
        )
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        run = connection.execute(LiveSessionRun.__table__.select()).mappings().one()
        session = connection.execute(LiveSession.__table__.select()).mappings().one()
    engine.dispose()

    assert session["state"] == "missing"
    assert run["ended_at"] is None
    assert run["exit_status"] is None


@pytest.mark.asyncio
async def test_shadow_reducer_binds_control_identity_in_heartbeat_transaction(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="codex",
                environment="production",
                device_id="cinder",
                started_at=now,
                primary_thread_id=thread_id,
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="codex",
                branch_kind="root",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="codex",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                control_plane="codex_bridge",
                acquisition_kind="spawned_control",
                state="attached",
                device_id="cinder",
                acquired_at=now,
                last_health_at=now,
            )
        )
    engine.dispose()

    evidence = _schema_v3_control_evidence(session_id=session_id, run_id=run_id, observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="control-identity")
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call(
            "machine.heartbeat.apply.v2",
            {
                "heartbeat": heartbeat,
                "machine_evidence": evidence,
                "managed_leases": [_lease(session_id=session_id, observed_at=now)],
                "managed_leases_present": True,
                "owner_id": 7,
            },
        )
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_reducer"]["identity_binding"] == {
        "bound": 1,
        "matched": 0,
        "unbound": 0,
        "mismatched": 0,
    }
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        stored = connection.execute(LiveSessionConnection.__table__.select()).mappings().one()
    assert stored["adapter_connection_id"] == evidence["control"][0]["connection_id"]
    assert stored["lease_generation"] == evidence["control"][0]["lease_generation"]
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_reducer_rebinds_only_new_same_run_generation(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="pi",
                environment="production",
                device_id="cinder",
                started_at=now,
                primary_thread_id=thread_id,
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="pi",
                branch_kind="root",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="pi",
                host_id="cinder",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                control_plane="pi_helm_channel",
                acquisition_kind="spawned_control",
                state="attached",
                device_id="cinder",
                acquired_at=now,
                last_health_at=now,
            )
        )
    engine.dispose()

    first = _schema_v3_control_evidence(session_id=session_id, run_id=run_id, observed_at=now, provider="pi")
    first_pair = (first["control"][0]["connection_id"], first["control"][0]["lease_generation"])
    rotated_at = now + timedelta(seconds=10)
    second = _schema_v3_control_evidence(session_id=session_id, run_id=run_id, observed_at=rotated_at, provider="pi")
    second_pair = (second["control"][0]["connection_id"], second["control"][0]["lease_generation"])
    stale_at = now + timedelta(seconds=5)
    stale = _schema_v3_control_evidence(
        session_id=session_id,
        run_id=run_id,
        observed_at=stale_at,
        connection_id=first_pair[0],
        lease_generation=first_pair[1],
        provider="pi",
    )

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for index, (observed_at, evidence) in enumerate(((now, first), (rotated_at, second), (stale_at, stale)), start=1):
            result = await client.call(
                "machine.heartbeat.apply.v2",
                {
                    "heartbeat": {
                        **_heartbeat(device_id="cinder", received_at=observed_at, digest=f"rotation-{index}"),
                        "raw_json": "{}",
                    },
                    "machine_evidence": evidence,
                    "managed_leases": [_lease(session_id=session_id, observed_at=observed_at, provider="pi")],
                    "managed_leases_present": True,
                    "owner_id": 7,
                },
            )
            if index == 2:
                assert result["shadow_reducer"]["identity_binding"]["bound"] == 1
            if index == 3:
                assert result["shadow_reducer"]["identity_binding"]["mismatched"] == 1
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        stored = connection.execute(LiveSessionConnection.__table__.select()).mappings().one()
    engine.dispose()
    assert (stored["adapter_connection_id"], stored["lease_generation"]) == second_pair


@pytest.mark.asyncio
async def test_shadow_reducer_validation_failure_preserves_legacy_heartbeat(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "true")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    evidence["identities"][0]["evidence_hash"] = "0" * 64
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="invalid-evidence")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["commit_seq"] == "1"
    assert result["shadow_reducer"] == {"status": "failed", "reason": "invalid_evidence"}
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactHead.__table__.select()).first() is None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is not None
        assert connection.execute(LiveControlLease.__table__.select()).first() is not None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_reducer_statement_failure_aborts_the_whole_observation(daemon_paths, monkeypatch):
    """A database failure inside reduction must take the heartbeat with it.

    This previously asserted the opposite: the reducer swallowed the error, and
    the heartbeat stamp, the lease reconciliation and a `database_error` receipt
    all committed without the reduction. That was defensible while fact heads
    were diagnostic.

    They are served now -- `live_catalog_timeline` raises `invalid_catalog_snapshot`
    without them -- so committing a heartbeat whose reduction rolled back leaves
    served session state diverged from the evidence that produced it, durably and
    with no signal. Losing one heartbeat is recoverable; silently serving state
    that never happened is not.
    """

    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    original_reduce = catalog_store.reduce_fact_batch_setwise

    def fail_after_reducer_writes(*args, **kwargs):
        original_reduce(*args, **kwargs)
        raise SQLAlchemyError("forced reducer statement failure")

    patch_store_global(monkeypatch, "reduce_fact_batch_setwise", fail_after_reducer_writes)
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="statement-failure")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError):
            await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactHead.__table__.select()).first() is None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is None, (
            "the heartbeat must not commit without the reduction it carried"
        )
        assert connection.execute(LiveControlLease.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_unusable_evidence_still_lets_the_heartbeat_commit(daemon_paths, monkeypatch):
    """Malformed evidence is a different failure from a broken database.

    The machine sent something unusable; the catalog is healthy. Refusing the
    whole heartbeat would let one bad payload suppress a machine's liveness, so
    the evidence is rejected and the heartbeat still lands. This is the boundary
    the abort policy above must not swallow.
    """

    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")

    def reject_evidence(*_args, **_kwargs):
        raise ValueError("unusable machine evidence")

    patch_store_global(monkeypatch, "reduce_fact_batch_setwise", reject_evidence)
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="invalid-evidence")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_reducer"] == {"status": "failed", "reason": "invalid_evidence"}
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactHead.__table__.select()).first() is None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is not None, (
            "a machine with bad evidence must still register as alive"
        )
        assert connection.execute(LiveControlLease.__table__.select()).first() is not None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_reducer_invalidated_connection_aborts_outer_heartbeat(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")

    def fail_with_invalidated_connection(*_args, **_kwargs):
        raise DBAPIError(
            "forced",
            {},
            RuntimeError("connection lost"),
            connection_invalidated=True,
        )

    patch_store_global(monkeypatch, "reduce_fact_batch_setwise", fail_with_invalidated_connection)
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="invalidated")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError):
            await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactHead.__table__.select()).first() is None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is None
        assert connection.execute(LiveControlLease.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_reducer_has_no_source_disable_kill_switch(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_DISABLED_SOURCES", "phase_ledger")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="disabled-source")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["commit_seq"] == "1"
    assert result["shadow_reducer"]["changed_heads"] == 1
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactHead.__table__.select()).first() is not None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is not None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_parity_is_independent_and_upserts_bounded_candidate_delta(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.delenv("LONGHOUSE_SHADOW_PARITY_ENABLED", raising=False)
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_control_evidence(session_id=session_id, observed_at=now)
    evidence["control"][0]["state"] = "degraded"
    evidence["identities"][0]["evidence_hash"] = canonical_evidence_hash(evidence["control"][0])
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="parity-seed")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        seeded = await client.call("machine.heartbeat.apply.v2", params)
        monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "true")
        compared_params = {
            **params,
            "heartbeat": {
                **heartbeat,
                "received_at": (now + timedelta(seconds=1)).isoformat(),
                "sessions_digest": "parity-compare",
            },
        }
        compared = await client.call("machine.heartbeat.apply.v2", compared_params)
        repeated_params = {
            **compared_params,
            "heartbeat": {
                **compared_params["heartbeat"],
                "received_at": (now + timedelta(seconds=2)).isoformat(),
                "sessions_digest": "parity-repeat",
            },
        }
        repeated = await client.call("machine.heartbeat.apply.v2", repeated_params)
        stale_evidence = json.loads(json.dumps(evidence))
        stale_evidence["control"][0]["state"] = "attached"
        stale_evidence["control"][0]["observed_at"] = (now - timedelta(seconds=1)).isoformat()
        stale_evidence["identities"][0]["dedupe_key"] = hashlib.sha256(b"stale-position").hexdigest()
        stale_evidence["identities"][0]["evidence_hash"] = canonical_evidence_hash(stale_evidence["control"][0])
        stale_params = {
            **params,
            "heartbeat": {
                **heartbeat,
                "received_at": (now + timedelta(seconds=3)).isoformat(),
                "sessions_digest": "parity-stale",
            },
            "machine_evidence": stale_evidence,
        }
        stale = await client.call("machine.heartbeat.apply.v2", stale_params)
        exact_replay = await client.call("machine.heartbeat.apply.v2", stale_params)
    finally:
        await client.close()
        await daemon.close()

    assert seeded["shadow_reducer"]["changed_heads"] == 1
    assert seeded["shadow_parity"] == {"status": "disabled"}
    assert compared["shadow_reducer"]["status"] == "applied"
    assert compared["shadow_reducer"]["duplicates"] == 1
    assert compared["shadow_parity"] == {
        "status": "compared",
        "compared_axes": 3,
        "deltas": 1,
        "missing_heads": 0,
        "unsupported_families": [],
    }
    assert repeated["shadow_parity"]["deltas"] == 0
    assert stale["shadow_reducer"]["stale"] == 1
    assert stale["shadow_parity"]["deltas"] == 0
    assert exact_replay == {**stale, "exact_replay": True}

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        delta = connection.execute(FactParityDelta.__table__.select()).mappings().one()
        assert delta["family"] == "control"
        assert delta["subject_key"] == evidence["identities"][0]["subject_key"]
        assert delta["source"] == "provider_control_scan"
        assert delta["source_epoch"] == evidence["identities"][0]["source_epoch"]
        assert delta["axis"] == "state"
        assert delta["reason"] == "value_mismatch"
        assert delta["commit_seq"] == 2
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_parity_uses_normalized_legacy_control_rows(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_control_evidence(session_id=session_id, observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="normalized-parity")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [
            _lease(
                session_id=session_id,
                observed_at=now,
                provider=" CoDeX ",
                state=" ATTACHED ",
            )
        ],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_parity"] == {
        "status": "compared",
        "compared_axes": 3,
        "deltas": 0,
        "missing_heads": 0,
        "unsupported_families": [],
    }
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactParityDelta.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
@pytest.mark.parametrize("candidate_count", [3, 256])
async def test_shadow_parity_keeps_candidate_and_device_boundaries(daemon_paths, monkeypatch, candidate_count):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    evidence = {"schema_version": 3, "control": [], "identities": []}
    leases = []
    for index in range(candidate_count):
        session_id = str(uuid4())
        provider = "codex" if index % 2 == 0 else "claude"
        candidate = _schema_v3_control_evidence(session_id=session_id, observed_at=now, provider=provider)
        candidate["identities"][0]["fact_index"] = index
        evidence["control"].extend(candidate["control"])
        evidence["identities"].extend(candidate["identities"])
        leases.append(_lease(session_id=session_id, observed_at=now, provider=provider))
    leases[0]["state"] = "degraded"
    foreign_lease = {**leases[-1], "machine_id": "cube"}
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "machine.heartbeat.apply.v2",
            {
                "heartbeat": _heartbeat(device_id="cube", received_at=now, digest="foreign-lease"),
                "managed_leases": [foreign_lease],
                "managed_leases_present": True,
                "owner_id": 7,
            },
        )
        result = await client.call(
            "machine.heartbeat.apply.v2",
            {
                "heartbeat": _heartbeat(device_id="cinder", received_at=now, digest="mixed-parity"),
                "machine_evidence": evidence,
                "managed_leases": leases[:-1],
                "managed_leases_present": True,
                "owner_id": 7,
            },
        )
    finally:
        await client.close()
        await daemon.close()
    assert result["shadow_parity"] == {
        "status": "compared",
        "compared_axes": 3 * (candidate_count - 1) + 1,
        "deltas": 2,
        "missing_heads": 0,
        "unsupported_families": [],
    }
    engine = create_catalog_engine(database_path)
    try:
        with engine.connect() as connection:
            deltas = connection.execute(FactParityDelta.__table__.select()).mappings().all()
        assert {(row["subject_key"], row["axis"], row["reason"]) for row in deltas} == {
            (evidence["identities"][0]["subject_key"], "state", "value_mismatch"),
            (evidence["identities"][-1]["subject_key"], "managed_lease", "legacy_missing"),
        }
    finally:
        engine.dispose()


@pytest.mark.asyncio
async def test_shadow_parity_skips_when_legacy_snapshot_is_unavailable(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_control_evidence(session_id=session_id, observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="snapshot-seed")
    seed = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call("machine.heartbeat.apply.v2", seed)
        monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "0")
        monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")
        unavailable = await client.call(
            "machine.heartbeat.apply.v2",
            {
                **seed,
                "heartbeat": {
                    **heartbeat,
                    "received_at": (now + timedelta(seconds=1)).isoformat(),
                    "sessions_digest": "snapshot-unavailable",
                },
                "managed_leases": [],
                "managed_leases_present": False,
            },
        )
    finally:
        await client.close()
        await daemon.close()

    assert unavailable["shadow_parity"] == {"status": "legacy_unavailable"}
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactParityDelta.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_parity_failure_rolls_back_only_parity_savepoint(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")

    original_record_delta = catalog_store._record_shadow_parity_delta

    def fail_after_delta_insert(*args, **kwargs):
        original_record_delta(*args, **kwargs)
        raise SQLAlchemyError("forced parity write failure")

    patch_store_global(monkeypatch, "_record_shadow_parity_delta", fail_after_delta_insert)
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_control_evidence(session_id=session_id, observed_at=now)
    evidence["control"][0]["state"] = "degraded"
    evidence["identities"][0]["evidence_hash"] = canonical_evidence_hash(evidence["control"][0])
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="parity-failure")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_reducer"]["changed_heads"] == 1
    assert result["shadow_parity"] == {"status": "failed", "reason": "database_error"}
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactParityDelta.__table__.select()).first() is None
        assert connection.execute(FactHead.__table__.select()).first() is not None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is not None
        assert connection.execute(LiveControlLease.__table__.select()).first() is not None
    engine.dispose()


@pytest.mark.asyncio
async def test_outer_rollback_does_not_advance_shadow_parity_count_cache(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_control_evidence(session_id=session_id, observed_at=now)
    evidence["control"][0]["state"] = "degraded"
    evidence["identities"][0]["evidence_hash"] = canonical_evidence_hash(evidence["control"][0])
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="outer-rollback")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._engine is not None

    def fail_result_receipt(_connection, _cursor, statement, _parameters, _context, _executemany):
        if statement.startswith("UPDATE live_heartbeat_stamps SET catalog_result_json"):
            raise SQLAlchemyError("forced outer rollback")

    event.listen(daemon._engine, "before_cursor_execute", fail_result_receipt)
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError):
            await client.call("machine.heartbeat.apply.v2", params)
        assert daemon._store is not None
        assert daemon._store._shadow_parity_delta_count is None
    finally:
        await client.close()
        event.remove(daemon._engine, "before_cursor_execute", fail_result_receipt)
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactParityDelta.__table__.select()).first() is None
        assert connection.execute(FactHead.__table__.select()).first() is None
        assert connection.execute(LiveHeartbeatStamp.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_shadow_parity_explicitly_reports_activity_as_unsupported(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "1")
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    evidence = _schema_v3_evidence(session_id=session_id, run_id=str(uuid4()), observed_at=now)
    heartbeat = _heartbeat(device_id="cinder", received_at=now, digest="activity-unsupported")
    params = {
        "heartbeat": heartbeat,
        "machine_evidence": evidence,
        "managed_leases": [_lease(session_id=session_id, observed_at=now)],
        "managed_leases_present": True,
        "owner_id": 7,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("machine.heartbeat.apply.v2", params)
    finally:
        await client.close()
        await daemon.close()

    assert result["shadow_parity"] == {
        "status": "compared",
        "compared_axes": 0,
        "deltas": 0,
        "missing_heads": 0,
        "unsupported_families": [{"family": "activity", "reason": "canonical_projector_unavailable"}],
    }
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(FactParityDelta.__table__.select()).first() is None
    engine.dispose()


def test_shadow_parity_deltas_are_globally_bounded(tmp_path, monkeypatch):
    patch_store_global(monkeypatch, "_MAX_PARITY_DELTAS", 2)
    engine = create_catalog_engine(tmp_path / "bounded-parity.db")
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    with engine.begin() as connection:
        for index in range(3):
            catalog_store._record_shadow_parity_delta(
                connection,
                fact=SimpleNamespace(
                    family="activity",
                    subject_key=f"run:{index}",
                    source="phase_ledger",
                    source_epoch=f"epoch-{index}",
                ),
                head_hash=hashlib.sha256(f"head-{index}".encode()).hexdigest(),
                axis="phase",
                legacy_value="idle",
                reason="value_mismatch",
                received_at=now + timedelta(seconds=index),
                commit_seq=index + 1,
            )
        retained = catalog_store._prune_shadow_parity_deltas(connection, known_delta_count=3)
        assert retained == 2

    with engine.connect() as connection:
        rows = connection.execute(FactParityDelta.__table__.select().order_by(FactParityDelta.commit_seq)).mappings()
        assert [row["commit_seq"] for row in rows] == [2, 3]
    engine.dispose()


@pytest.mark.asyncio
async def test_heartbeat_retention_runs_in_maintenance_not_in_the_heartbeat(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    now = datetime(2026, 10, 22, 12, 0, tzinfo=UTC)
    try:
        for offset_minutes, digest in ((0, "d0"), (30, "d30"), (65, "d65")):
            hb = {
                **_heartbeat(device_id="cinder", received_at=now + timedelta(minutes=offset_minutes), digest=digest),
                "raw_json": json.dumps({"digest": digest, "pad": "x" * 2048}),
            }
            await client.call(
                "machine.heartbeat.apply.v2",
                {"heartbeat": hb, "managed_leases": [], "managed_leases_present": True, "owner_id": 1},
            )
        # A heartbeat 40 days later must not sweep the old stamps itself.
        late = {**_heartbeat(device_id="cinder", received_at=now + timedelta(days=40), digest="late"), "raw_json": None}
        await client.call(
            "machine.heartbeat.apply.v2",
            {"heartbeat": late, "managed_leases": [], "managed_leases_present": True, "owner_id": 1},
        )
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        rows = list(connection.execute(LiveHeartbeatStamp.__table__.select().order_by(LiveHeartbeatStamp.received_at.asc())).mappings())
    assert len(rows) == 4
    assert all(row["raw_json"] is not None for row in rows[:3])

    store = CatalogStore(engine)
    first = store.prune_heartbeat_stamps(now=now + timedelta(minutes=65))
    assert first == {"deleted": 0, "raw_cleared": 1, "backlog": 0}
    with engine.connect() as connection:
        rows = list(connection.execute(LiveHeartbeatStamp.__table__.select().order_by(LiveHeartbeatStamp.received_at.asc())).mappings())
    assert [row["raw_json"] is None for row in rows[:3]] == [True, False, False]
    assert rows[0]["catalog_result_json"] is not None

    # Later passes catch newly aged rows as each crosses the cutoff.
    assert store.prune_heartbeat_stamps(now=now + timedelta(minutes=95))["raw_cleared"] == 1
    assert store.prune_heartbeat_stamps(now=now + timedelta(minutes=130))["raw_cleared"] == 1
    third = store.prune_heartbeat_stamps(now=now + timedelta(days=40, minutes=1))
    assert third["deleted"] == 3 and third["backlog"] == 0
    with engine.connect() as connection:
        remaining = list(connection.execute(LiveHeartbeatStamp.__table__.select()).mappings())
    assert len(remaining) == 1 and remaining[0]["sessions_digest"] == "late"
    engine.dispose()


def test_heartbeat_retention_deletes_in_bounded_batches(tmp_path):
    engine = create_catalog_engine(tmp_path / "retention.db")
    initialize_catalog_schema(engine)
    stamp = LiveHeartbeatStamp.__table__
    now = datetime(2026, 11, 11, 12, 0, tzinfo=UTC)
    with engine.begin() as connection:
        connection.execute(
            stamp.insert(),
            [{"device_id": "cinder", "received_at": now - timedelta(days=31, seconds=i), "raw_json": None} for i in range(25)],
        )
    store = CatalogStore(engine)
    first = store.prune_heartbeat_stamps(now=now, batch_size=10)
    assert first["deleted"] == 10 and first["backlog"] == 1
    assert store.prune_heartbeat_stamps(now=now, batch_size=10)["deleted"] == 10
    last = store.prune_heartbeat_stamps(now=now, batch_size=10)
    assert last["deleted"] == 5 and last["backlog"] == 0
    engine.dispose()


def test_default_retention_transaction_is_small(tmp_path):
    """Each stamp freed costs ~100 ms on a cold catalog; one transaction must not hold the writer for long."""
    engine = create_catalog_engine(tmp_path / "retention-default.db")
    initialize_catalog_schema(engine)
    now = datetime(2026, 11, 11, 12, 0, tzinfo=UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [{"device_id": "cinder", "received_at": now - timedelta(days=8, seconds=i), "raw_json": None} for i in range(30)],
        )
    first = CatalogStore(engine).prune_heartbeat_stamps(now=now)
    assert first["deleted"] == 25 and first["backlog"] == 1
    engine.dispose()


def test_raw_json_clear_is_bounded_without_process_state(tmp_path):
    """A fresh store (a restart) reads only the clear window before each cutoff, by index.

    The floor used to live in memory, so the first pass after each restart
    read every stamp under the writer: 11 s to 7 min on david010 (2026-11-16/17).
    A one-day window still read ~7,300 stamps per clear and held the writer for
    25 s to 5 min after restarts (2026-12-06 to 12-09).
    """

    engine = create_catalog_engine(tmp_path / "raw-json-bounded.db")
    initialize_catalog_schema(engine)
    stamp = LiveHeartbeatStamp.__table__
    now = datetime(2026, 11, 17, 12, 0, tzinfo=UTC)
    just_crossed = now - timedelta(hours=1, minutes=5)
    before_window = now - timedelta(hours=1) - HEARTBEAT_CLEAR_WINDOW - timedelta(minutes=1)
    with engine.begin() as connection:
        connection.execute(
            stamp.insert(),
            [
                {"device_id": "cinder", "received_at": just_crossed, "raw_json": "{}", "catalog_result_json": "{}"},
                {"device_id": "cinder", "received_at": before_window, "raw_json": "{}", "catalog_result_json": None},
                {"device_id": "cinder", "received_at": now - timedelta(days=3), "raw_json": "{}", "catalog_result_json": None},
            ],
        )
        plan = " ".join(
            str(row[3])
            for row in connection.exec_driver_sql(
                "EXPLAIN QUERY PLAN SELECT id FROM live_heartbeat_stamps WHERE received_at >= ? AND received_at < ? AND raw_json IS NOT NULL LIMIT 500",
                ("2026-11-17 10:40:00", "2026-11-17 11:00:00"),
            )
        )
    assert "SCAN live_heartbeat_stamps" not in plan, plan

    result = CatalogStore(engine).prune_heartbeat_stamps(now=now, batch_size=1)
    assert result == {"deleted": 0, "raw_cleared": 1, "backlog": 1}
    with engine.connect() as connection:
        kept = {row["received_at"].replace(tzinfo=UTC): row["raw_json"] for row in connection.execute(stamp.select()).mappings()}
    assert kept[just_crossed] is None
    # Older than the window: left for the 7-day delete, never scanned for.
    assert kept[before_window] == "{}"
    assert kept[now - timedelta(days=3)] == "{}"

    # The catalog_result_json clear reads the same window behind its own cutoff.
    later = CatalogStore(engine).prune_heartbeat_stamps(now=just_crossed + timedelta(hours=24, minutes=5), batch_size=10)
    assert later["backlog"] == 0
    with engine.connect() as connection:
        results = {
            row["received_at"].replace(tzinfo=UTC): row["catalog_result_json"] for row in connection.execute(stamp.select()).mappings()
        }
    assert results[just_crossed] is None
    engine.dispose()
