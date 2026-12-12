"""Late machine evidence for an ended Helm run must not resurrect any served axis.

Production saw a control fact ("detached") for a run arrive three minutes after
the run ended. The working-set rule (an ended Helm/Shadow run is history) masks
that one case; this test proves the rest of the pipeline holds too. It drives
the real catalog daemon: machine heartbeats with schema-v3 evidence, runtime
events through `session.runtime.apply.v2`, the canonical timeline read, and the
served projector. After the run's terminal signal, every later observation for
the same run id (control attached or detached, activity running, a managed lease
saying the session is attached, a phase signal) leaves working set, activity,
presentation, run lifecycle and disposition exactly where the terminal put them.
A relaunch under a new run id must still go live.
"""

from __future__ import annotations

import hashlib
import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.catalogd.client import CatalogClient  # noqa: E402
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon  # noqa: E402
from zerg.machine_evidence import canonical_evidence_hash  # noqa: E402
from zerg.models.live_store import LiveLaunchReadiness  # noqa: E402
from zerg.models.live_store import LiveRuntimeState  # noqa: E402
from zerg.models.live_store import LiveSession  # noqa: E402
from zerg.models.live_store import LiveSessionCatalog  # noqa: E402
from zerg.models.live_store import LiveSessionConnection  # noqa: E402
from zerg.models.live_store import LiveSessionRun  # noqa: E402
from zerg.models.live_store import LiveSessionThread  # noqa: E402
from zerg.models.live_store import LiveTimelineCard  # noqa: E402
from zerg.models.live_store import LiveUser  # noqa: E402
from zerg.services.live_catalog_timeline import project_catalog_session_facts  # noqa: E402

OWNER_ID = 7
DEVICE_ID = "cinder"


@pytest.fixture
def daemon_paths():
    # Short absolute path: a Unix socket path is capped near 100 bytes.
    root = Path("/tmp") / f"lhcd-late-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _seed_helm_session(engine, *, session_id: str, run_id: str, now: datetime) -> str:
    thread_id = str(uuid4())
    started = now - timedelta(hours=1)
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert().values(id=OWNER_ID, email="owner@example.com", role="ADMIN", provider=None, is_active=True)
        )
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="codex",
                environment="prod",
                project="zerg",
                device_id=DEVICE_ID,
                device_name="Cinder",
                cwd="/Users/david/git/zerg",
                started_at=started,
                last_activity_at=now - timedelta(minutes=2),
                primary_thread_id=thread_id,
            )
        )
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id=session_id,
                owner_id=str(OWNER_ID),
                provider="codex",
                device_id=DEVICE_ID,
                state="attached",
                started_at=started,
                last_seen_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveTimelineCard.__table__.insert().values(
                session_id=session_id,
                provider="codex",
                environment="prod",
                project="zerg",
                device_id=DEVICE_ID,
                cwd="/Users/david/git/zerg",
                started_at=started,
                last_activity_at=now - timedelta(minutes=2),
                user_messages=2,
                assistant_messages=3,
                parser_revision="parser-v2",
            )
        )
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="codex",
                is_primary=1,
                branch_kind="root",
                created_at=started,
                updated_at=now,
            )
        )
        connection.execute(
            LiveLaunchReadiness.__table__.insert().values(
                session_id=session_id,
                owner_id=str(OWNER_ID),
                provider="codex",
                device_id=DEVICE_ID,
                execution_lifetime="live_control",
                state="adopted",
                created_at=started,
                updated_at=now,
            )
        )
        connection.execute(
            LiveRuntimeState.__table__.insert().values(
                runtime_key=f"codex:{session_id}",
                session_id=session_id,
                thread_id=thread_id,
                run_id=run_id,
                provider="codex",
                device_id=DEVICE_ID,
                phase="idle",
                phase_source="hook",
                timeline_anchor_at=started,
                runtime_version=1,
                updated_at=started,
            )
        )
    _add_run(engine, thread_id=thread_id, run_id=run_id, started_at=started, launch_origin="longhouse_spawned")
    return thread_id


def _add_run(engine, *, thread_id: str, run_id: str, started_at: datetime, launch_origin: str) -> None:
    """The durable run and connection rows a launch or resume writes."""

    with engine.begin() as connection:
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=run_id,
                thread_id=thread_id,
                provider="codex",
                host_id=DEVICE_ID,
                launch_origin=launch_origin,
                started_at=started_at,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                control_plane="codex_bridge",
                acquisition_kind="spawned_control",
                state="attached",
                device_id=DEVICE_ID,
                can_send_input=1,
                acquired_at=started_at,
                last_health_at=started_at,
            )
        )


def _evidence(
    *,
    session_id: str,
    run_id: str,
    connection_id: str,
    lease_generation: str,
    observed_at: datetime,
    activity_seq: int,
    control_state: str = "attached",
    include_activity: bool = True,
) -> dict:
    activity = {
        "authority_class": "provider_runtime",
        "provider": "codex",
        "session_id": session_id,
        "run_id": run_id,
        "kind": "running",
        "raw_kind": "running",
        "tool_name": "Shell",
        "source": "provider_runtime",
        "observed_at": observed_at.isoformat(),
        "valid_until": (observed_at + timedelta(minutes=5)).isoformat(),
    }
    control = {
        "authority_class": "provider_control",
        "provider": "codex",
        "session_id": session_id,
        "run_id": run_id,
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "granted_operations": ["interrupt", "send_input"],
        "ownership": "managed",
        "state": control_state,
        "lease_ttl_ms": 300_000,
        "source": "provider_control",
        "observed_at": observed_at.isoformat(),
    }
    identities = []
    if include_activity:
        identities.append(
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
            }
        )
    identities.append(
        {
            "fact_family": "control",
            "fact_index": 0,
            "subject_key": f"connection:{connection_id}:{lease_generation}",
            "source": "provider_control",
            "source_epoch": lease_generation,
            "source_seq": None,
            "sequenced": False,
            "dedupe_key": hashlib.sha256(f"{connection_id}:{lease_generation}:{control_state}:{observed_at}".encode()).hexdigest(),
            "evidence_hash": canonical_evidence_hash(control),
        }
    )
    return {
        "schema_version": 3,
        "activity": [activity] if include_activity else [],
        "control": [control],
        "identities": identities,
    }


def _heartbeat(*, received_at: datetime, evidence: dict, sequence: int) -> dict:
    return {
        "device_id": DEVICE_ID,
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
        "ship_attempts_1h": 1,
        "ship_successes_1h": 1,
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
        "raw_json": json.dumps({"machine_evidence": evidence}),
        "sessions_digest": f"digest-{sequence}",
        "sessions_sequence": sequence,
    }


def _attached_lease(*, session_id: str, observed_at: datetime, sequence: int) -> dict:
    return {
        "session_id": session_id,
        "provider": "codex",
        "machine_id": DEVICE_ID,
        "sequence": sequence,
        "state": "attached",
        "bridge_status": "ready",
        "thread_subscription_status": "subscribed",
        "observed_at": observed_at.isoformat(),
        "lease_ttl_ms": 300_000,
    }


async def _heartbeat_apply(client: CatalogClient, *, received_at: datetime, evidence: dict, sequence: int, leases=()) -> dict:
    return await client.call(
        "machine.heartbeat.apply.v2",
        {
            "heartbeat": _heartbeat(received_at=received_at, evidence=evidence, sequence=sequence),
            "machine_evidence": evidence,
            "managed_leases": list(leases),
            "managed_leases_present": bool(leases),
            "owner_id": OWNER_ID,
        },
    )


def _runtime_event(*, session_id: str, run_id: str, kind: str, occurred_at: datetime, **extra) -> dict:
    return {
        "runtime_key": f"codex:{session_id}",
        "session_id": session_id,
        "run_id": run_id,
        "provider": "codex",
        "device_id": DEVICE_ID,
        "kind": kind,
        "occurred_at": occurred_at.isoformat(),
        "dedupe_key": f"{kind}:{run_id}:{occurred_at.isoformat()}",
        **extra,
    }


async def _served(client: CatalogClient, session_id: str):
    result = await client.call(
        "session.timeline.list.v2",
        {
            "project": "zerg",
            "provider": None,
            "environment": None,
            "include_test": False,
            "hide_autonomous": True,
            "include_automation": False,
            "device_id": None,
            "days_back": 7,
            "limit": 20,
            "offset": 0,
            "owner_id": OWNER_ID,
            "include_state_heads": True,
        },
    )
    [row] = [row for row in result["rows"] if row["facts"]["catalog"]["session_id"] == session_id]
    return project_catalog_session_facts(
        row["facts"],
        observed_at=datetime.fromisoformat(result["observed_at"]),
        canonical_heads=row["heads"],
        commit_seq=int(result["commit_seq"]),
    ).session_state


def _served_axes(state) -> dict:
    """Every axis a client draws from: rail tier, flame, headline, run, disposition."""

    primary = state.presentation.primary
    return {
        "working_set": state.working_set,
        "activity": state.activity.state,
        "signal": state.presentation.signal.state,
        "primary": None if primary is None else primary.key,
        "run_id": None if state.run is None else state.run.id,
        "run_lifecycle": None if state.run is None else state.run.lifecycle,
        "run_ended_at": None if state.run is None else state.run.ended_at,
        "run_end_reason": None if state.run is None else state.run.end_reason,
        "disposition": state.disposition.state,
        "close_reason": state.disposition.close_reason,
        "connection": state.control.connection,
        "send_input": state.control.actions.send_input.state,
    }


@pytest.mark.asyncio
async def test_late_evidence_for_an_ended_helm_run_changes_no_served_axis(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    run_id = str(uuid4())
    connection_id = str(uuid4())
    lease_generation = str(uuid4())
    thread_id = _seed_helm_session(engine, session_id=session_id, run_id=run_id, now=now)
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        # 1. The run is live: running activity and attached control.
        live_at = now - timedelta(seconds=60)
        applied = await _heartbeat_apply(
            client,
            received_at=live_at,
            evidence=_evidence(
                session_id=session_id,
                run_id=run_id,
                connection_id=connection_id,
                lease_generation=lease_generation,
                observed_at=live_at,
                activity_seq=1,
            ),
            sequence=1,
        )
        assert applied["shadow_reducer"]["status"] == "applied"
        assert applied["shadow_reducer"]["identity_binding"]["bound"] == 1
        live = _served_axes(await _served(client, session_id))
        assert live["working_set"] == "open"
        assert live["activity"] == "executing"
        assert live["signal"] == "working"
        assert live["run_lifecycle"] == "running"
        assert live["connection"] == "connected"

        # 2. The launcher reports the user closed the terminal: the run ends.
        ended_at = now - timedelta(seconds=30)
        await client.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    _runtime_event(
                        session_id=session_id,
                        run_id=run_id,
                        kind="terminal_signal",
                        occurred_at=ended_at,
                        source="launcher",
                        payload={"terminal_state": "session_ended", "terminal_reason": "user_closed"},
                    )
                ]
            },
        )
        ended = _served_axes(await _served(client, session_id))
        assert ended["working_set"] == "history"
        assert ended["activity"] not in {"thinking", "executing"}
        assert ended["signal"] != "working"
        assert ended["run_id"] == run_id
        assert ended["run_lifecycle"] == "ended"
        assert ended["run_end_reason"] == "user_closed"
        # Ending a run is not closing the session.
        assert ended["disposition"] == "open"

        # 3. Late machine evidence for the same run, all observed after the end.
        late_at = now - timedelta(seconds=10)
        attached_late = await _heartbeat_apply(
            client,
            received_at=late_at,
            evidence=_evidence(
                session_id=session_id,
                run_id=run_id,
                connection_id=connection_id,
                lease_generation=lease_generation,
                observed_at=late_at,
                activity_seq=2,
            ),
            sequence=2,
            leases=[_attached_lease(session_id=session_id, observed_at=late_at, sequence=2)],
        )
        assert attached_late["shadow_reducer"]["status"] == "applied"
        assert _served_axes(await _served(client, session_id)) == ended

        detached_late = await _heartbeat_apply(
            client,
            received_at=late_at + timedelta(seconds=1),
            evidence=_evidence(
                session_id=session_id,
                run_id=run_id,
                connection_id=connection_id,
                lease_generation=lease_generation,
                observed_at=late_at + timedelta(seconds=1),
                activity_seq=3,
                control_state="detached",
                include_activity=False,
            ),
            sequence=3,
        )
        assert detached_late["shadow_reducer"]["status"] == "applied"
        assert _served_axes(await _served(client, session_id)) == ended

        late_runtime = await client.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    _runtime_event(
                        session_id=session_id,
                        run_id=run_id,
                        kind="phase_signal",
                        phase="running",
                        tool_name="Shell",
                        occurred_at=late_at + timedelta(seconds=2),
                        source="hook",
                    ),
                    _runtime_event(
                        session_id=session_id,
                        run_id=run_id,
                        kind="progress_signal",
                        occurred_at=late_at + timedelta(seconds=3),
                        source="hook",
                        payload={"progress_kind": "transcript_append"},
                    ),
                ]
            },
        )
        assert late_runtime["updated_runtime_keys"] == []
        assert _served_axes(await _served(client, session_id)) == ended

        # 4. A relaunch is a new run id, and that evidence must go live.
        relaunch_run_id = str(uuid4())
        relaunch_at = now - timedelta(seconds=5)
        writer = create_catalog_engine(database_path)
        try:
            _add_run(writer, thread_id=thread_id, run_id=relaunch_run_id, started_at=relaunch_at, launch_origin="longhouse_continued")
        finally:
            writer.dispose()
        relaunched = await _heartbeat_apply(
            client,
            received_at=now,
            evidence=_evidence(
                session_id=session_id,
                run_id=relaunch_run_id,
                connection_id=str(uuid4()),
                lease_generation=str(uuid4()),
                observed_at=now,
                activity_seq=1,
            ),
            sequence=4,
        )
        assert relaunched["shadow_reducer"]["identity_binding"]["bound"] == 1
        live_again = _served_axes(await _served(client, session_id))
        assert live_again["run_id"] == relaunch_run_id
        assert live_again["run_lifecycle"] == "running"
        assert live_again["working_set"] == "open"
        assert live_again["activity"] == "executing"
        assert live_again["signal"] == "working"
        assert live_again["connection"] == "connected"
    finally:
        await client.close()
        await daemon.close()
