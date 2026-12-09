from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

from sqlalchemy import select

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.store import _bind_control_evidence_identities
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.provider_contract.managed_provider_contracts import contract_for_provider

DEVICE_ID = "cinder"


def _control_fact(
    *,
    session_id: str,
    run_id: str,
    connection_id: str,
    lease_generation: str,
    provider: str = "codex",
    observed_at: datetime | None = None,
) -> ReducerFact:
    observed_at = observed_at or datetime.now(UTC)
    value = {
        "authority_class": "provider_control",
        "provider": provider,
        "session_id": session_id,
        "run_id": run_id,
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "granted_operations": ["send_input"],
        "ownership": "managed",
        "state": "attached",
        "lease_ttl_ms": 60_000,
        "source": f"{provider}_helm_scan" if provider == "omp" else "codex_bridge_scan",
        "observed_at": observed_at.isoformat(),
    }
    return ReducerFact(
        family="control",
        subject_key=f"connection:{connection_id}:{lease_generation}",
        source=f"{provider}_helm_scan" if provider == "omp" else "codex_bridge_scan",
        source_epoch=lease_generation,
        source_seq=None,
        dedupe_key="a" * 64,
        evidence_hash=canonical_evidence_hash(value),
        value=value,
        observed_at=observed_at,
        session_id=session_id,
        valid_until=None,
    )


def test_control_evidence_identity_binding_is_write_once(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    adapter_connection_id = str(uuid4())
    lease_generation = str(uuid4())
    now = datetime.now(UTC)
    with engine.begin() as connection:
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
                device_id=DEVICE_ID,
                acquired_at=now,
            )
        )
        fact = _control_fact(
            session_id=session_id,
            run_id=run_id,
            connection_id=adapter_connection_id,
            lease_generation=lease_generation,
        )
        assert _bind_control_evidence_identities(connection, [fact], device_id=DEVICE_ID) == {
            "bound": 1,
            "matched": 0,
            "unbound": 0,
            "mismatched": 0,
        }
        assert _bind_control_evidence_identities(connection, [fact], device_id=DEVICE_ID) == {
            "bound": 0,
            "matched": 1,
            "unbound": 0,
            "mismatched": 0,
        }
        mismatch = _control_fact(
            session_id=session_id,
            run_id=run_id,
            connection_id=str(uuid4()),
            lease_generation=str(uuid4()),
        )
        assert _bind_control_evidence_identities(connection, [mismatch], device_id=DEVICE_ID)["mismatched"] == 1
        stored = connection.execute(select(LiveSessionConnection.__table__)).mappings().one()

    assert stored["adapter_connection_id"] == adapter_connection_id
    assert stored["lease_generation"] == lease_generation


def test_control_evidence_identity_does_not_bind_across_run_mismatch(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    fact = _control_fact(
        session_id=str(uuid4()),
        run_id=str(uuid4()),
        connection_id=str(uuid4()),
        lease_generation=str(uuid4()),
    )

    with engine.begin() as connection:
        result = _bind_control_evidence_identities(connection, [fact], device_id=DEVICE_ID)

    assert result == {"bound": 0, "matched": 0, "unbound": 1, "mismatched": 0}


def test_late_control_coordinate_for_ended_run_cannot_bind_after_new_run_exists(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    old_run_id = str(uuid4())
    new_run_id = str(uuid4())
    old_connection_id = str(uuid4())
    old_generation = str(uuid4())
    new_connection_id = str(uuid4())
    new_generation = str(uuid4())
    now = datetime.now(UTC)
    ended_at = now - timedelta(minutes=1)
    with engine.begin() as connection:
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="codex",
                branch_kind="root",
                is_primary=1,
                created_at=now - timedelta(hours=1),
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=old_run_id,
                thread_id=thread_id,
                provider="codex",
                launch_origin="longhouse_spawned",
                started_at=now - timedelta(hours=1),
                ended_at=ended_at,
                exit_status="completed",
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=old_run_id,
                adapter_connection_id=old_connection_id,
                lease_generation=old_generation,
                control_plane="codex_bridge",
                acquisition_kind="spawned_control",
                state="ended",
                device_id=DEVICE_ID,
                acquired_at=now - timedelta(hours=1),
                released_at=ended_at,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=new_run_id,
                thread_id=thread_id,
                provider="codex",
                launch_origin="longhouse_continued",
                started_at=now,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=new_run_id,
                adapter_connection_id=new_connection_id,
                lease_generation=new_generation,
                control_plane="codex_bridge",
                acquisition_kind="spawned_control",
                state="attached",
                device_id=DEVICE_ID,
                acquired_at=now,
            )
        )
        late = _control_fact(
            session_id=session_id,
            run_id=old_run_id,
            connection_id=old_connection_id,
            lease_generation=old_generation,
            observed_at=now,
        )
        result = _bind_control_evidence_identities(connection, [late], device_id=DEVICE_ID)
        assert result == {"bound": 0, "matched": 0, "unbound": 0, "mismatched": 1}
        old = (
            connection.execute(select(LiveSessionConnection.__table__).where(LiveSessionConnection.__table__.c.run_id == old_run_id))
            .mappings()
            .one()
        )
        new = (
            connection.execute(select(LiveSessionConnection.__table__).where(LiveSessionConnection.__table__.c.run_id == new_run_id))
            .mappings()
            .one()
        )

    assert old["adapter_connection_id"] == old_connection_id
    assert old["lease_generation"] == old_generation
    assert new["adapter_connection_id"] == new_connection_id
    assert new["lease_generation"] == new_generation


def test_omp_control_identity_accepts_a_safe_generation_only_replacement(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    run_id = str(uuid4())
    adapter_connection_id = str(uuid4())
    first_generation = str(uuid4())
    second_generation = str(uuid4())
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=thread_id,
                session_id=session_id,
                provider="omp",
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
                provider="omp",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                control_plane=contract_for_provider("omp").control_plane,
                acquisition_kind="spawned_control",
                state="attached",
                device_id=DEVICE_ID,
                acquired_at=now,
            )
        )
        first = _control_fact(
            session_id=session_id,
            run_id=run_id,
            connection_id=adapter_connection_id,
            lease_generation=first_generation,
            provider="omp",
            observed_at=now,
        )
        assert _bind_control_evidence_identities(connection, [first], device_id=DEVICE_ID)["bound"] == 1
        seq = _advance_commit_seq(connection, now)
        apply_state_from_facts(connection, [first], received_at=now, commit_seq=seq)
        second = _control_fact(
            session_id=session_id,
            run_id=run_id,
            connection_id=adapter_connection_id,
            lease_generation=second_generation,
            provider="omp",
            observed_at=now + timedelta(microseconds=1),
        )
        result = _bind_control_evidence_identities(connection, [second], device_id=DEVICE_ID)

    assert result["bound"] == 1
    assert result["mismatched"] == 0


def test_one_batch_binds_several_coordinates_and_later_facts_see_earlier_binds(tmp_path):
    """Coordinates are read once per batch, and a bind is visible to the rest of it.

    The rows used to be read one fact at a time, so a second fact for a
    coordinate the first one just bound saw the bind. Read together, the batch
    has to carry its own writes forward or that second fact would try to bind
    again.
    """

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    coordinates = []
    with engine.begin() as connection:
        for _ in range(2):
            session_id, thread_id, run_id = str(uuid4()), str(uuid4()), str(uuid4())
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
                    id=run_id, thread_id=thread_id, provider="codex", launch_origin="longhouse_spawned", started_at=now
                )
            )
            connection.execute(
                LiveSessionConnection.__table__.insert().values(
                    run_id=run_id,
                    control_plane="codex_bridge",
                    acquisition_kind="spawned_control",
                    state="attached",
                    device_id=DEVICE_ID,
                    acquired_at=now,
                )
            )
            coordinates.append((session_id, run_id, str(uuid4()), str(uuid4())))

        (first_session, first_run, first_conn, first_gen), (second_session, second_run, second_conn, second_gen) = coordinates
        first = _control_fact(session_id=first_session, run_id=first_run, connection_id=first_conn, lease_generation=first_gen)
        second = _control_fact(session_id=second_session, run_id=second_run, connection_id=second_conn, lease_generation=second_gen)
        wrong_session = _control_fact(session_id=str(uuid4()), run_id=second_run, connection_id=second_conn, lease_generation=second_gen)
        unknown_run = _control_fact(
            session_id=first_session, run_id=str(uuid4()), connection_id=str(uuid4()), lease_generation=str(uuid4())
        )

        result = _bind_control_evidence_identities(
            connection,
            [first, second, first, unknown_run, wrong_session],
            device_id=DEVICE_ID,
        )
        stored = {
            row["run_id"]: (row["adapter_connection_id"], row["lease_generation"])
            for row in connection.execute(select(LiveSessionConnection.__table__)).mappings()
        }

    assert result == {"bound": 2, "matched": 1, "unbound": 2, "mismatched": 0}
    assert stored == {first_run: (first_conn, first_gen), second_run: (second_conn, second_gen)}
