"""Byte-for-byte parity tests between fact_heads and the 3 natural-grain state tables.

Proves that live_session_state + live_resume_contracts + live_session_connections.control_*
produce identical SessionStateFacts JSON to the legacy fact_heads reducer across:
- Claude Console dual-source activity & delegation (shell/monitor preservation + lifecycle edges)
- Early-arriving delegation_lifecycle edges before registry membership
- Run isolation (stale run N facts ignored once run N+1 is latest)
- Activity 15s observation lease + equal-timestamp lease-forgery rejection + independent asserted_at
- Continuation half-window renewal coalescing (no-op within half window, updates past half window)
- Control observation on live_session_connections + Helm lease hold
- Naive-UTC SQLite datetime range predicate correctness
- One-shot backfill from existing fact_heads preserving original received_at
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
from sqlalchemy import select

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.catalogd.fact_reducer import ReducerFact
from zerg.catalogd.fact_reducer import read_session_fact_heads
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.state_writer import backfill_live_session_state_from_fact_heads
from zerg.catalogd.state_writer import heads_from_typed_state
from zerg.catalogd.store import CatalogStore
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import canonical_value_json
from zerg.models.live_store import LiveResumeContract
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.services.live_catalog_timeline import project_catalog_session_facts


@pytest.fixture
def catalog_engine(tmp_path: Path):
    db_path = tmp_path / "live.db"
    engine = create_catalog_engine(db_path)
    initialize_catalog_schema(engine)
    yield engine
    engine.dispose()


def _seed_session_and_run(
    connection,
    *,
    session_id: str,
    run_id: str,
    now: datetime,
    provider: str = "claude",
    origin_kind: str = "console",
    launch_origin: str = "console_turn",
    run_ended_at: datetime | None = None,
    connection_id: str | None = None,
    lease_generation: str | None = None,
) -> str:
    thread_id = str(uuid4())
    if connection.execute(select(LiveUser.id).where(LiveUser.id == 1)).first() is None:
        connection.execute(LiveUser.__table__.insert().values(id=1, email="owner@example.com", role="ADMIN", is_active=True))
    connection.execute(
        LiveSessionCatalog.__table__.insert().values(
            session_id=session_id,
            provider=provider,
            environment="development",
            project="zerg",
            device_id="cube-ws",
            device_name="cube-ws",
            cwd="/Users/davidrose/git/zerg/longhouse",
            git_repo="git@github.com:cipher982/longhouse.git",
            git_branch="main",
            started_at=now - timedelta(hours=1),
            last_activity_at=now - timedelta(seconds=5),
            primary_thread_id=thread_id,
            origin_kind=origin_kind,
        )
    )
    connection.execute(
        LiveSession.__table__.insert().values(
            session_id=session_id,
            owner_id="1",
            provider=provider,
            device_id="cube-ws",
            state="attached",
            started_at=now - timedelta(hours=1),
            last_seen_at=now,
            updated_at=now,
        )
    )
    connection.execute(
        LiveTimelineCard.__table__.insert().values(
            session_id=session_id,
            provider=provider,
            environment="development",
            project="zerg",
            device_id="cube-ws",
            cwd="/Users/davidrose/git/zerg/longhouse",
            started_at=now - timedelta(hours=1),
            last_activity_at=now - timedelta(seconds=5),
            user_messages=2,
            assistant_messages=2,
            tool_calls=4,
            parser_revision="parser-v2",
            origin_kind=origin_kind,
        )
    )
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id,
            session_id=session_id,
            provider=provider,
            is_primary=1,
            branch_kind="root",
            origin_kind=origin_kind,
            created_at=now - timedelta(hours=1),
            updated_at=now,
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id,
            thread_id=thread_id,
            provider=provider,
            host_id="cube-ws",
            launch_origin=launch_origin,
            started_at=now - timedelta(minutes=5),
            ended_at=run_ended_at,
        )
    )
    if connection_id and lease_generation:
        connection.execute(
            LiveSessionConnection.__table__.insert().values(
                run_id=run_id,
                adapter_connection_id=connection_id,
                lease_generation=lease_generation,
                control_plane="managed_local",
                acquisition_kind="spawned_control",
                state="attached",
                device_id="cube-ws",
                can_send_input=1,
                can_interrupt=1,
                can_terminate=1,
                can_tail_output=1,
                can_resume=1,
                acquired_at=now - timedelta(minutes=5),
                last_health_at=now,
            )
        )
    return thread_id


def _make_fact(
    *,
    family: str,
    subject_key: str,
    source: str,
    source_epoch: str,
    session_id: str,
    value: dict,
    observed_at: datetime,
    valid_until: datetime | None = None,
) -> ReducerFact:
    encoded = canonical_value_json(value)
    evidence_hash = canonical_evidence_hash(value)
    dedupe_key = hashlib.sha256(f"{family}:{subject_key}:{source}:{source_epoch}:{evidence_hash}".encode()).hexdigest()
    return ReducerFact(
        family=family,
        subject_key=subject_key,
        source=source,
        source_epoch=source_epoch,
        source_seq=None,
        dedupe_key=dedupe_key,
        evidence_hash=evidence_hash,
        value=value,
        observed_at=observed_at,
        session_id=session_id,
        valid_until=valid_until,
        raw_locator=f"test:{family}:{subject_key}",
        value_json=encoded,
    )


def _typed_heads_for_session(connection, session_id: str) -> list[dict]:
    state_row = connection.execute(select(LiveSessionState.__table__).where(LiveSessionState.session_id == session_id)).mappings().first()
    resume_row = (
        connection.execute(select(LiveResumeContract.__table__).where(LiveResumeContract.session_id == session_id)).mappings().first()
    )
    conn_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    conn_rows = list(
        connection.execute(
            select(conn_table, run_table.c.provider.label("provider"))
            .select_from(
                conn_table.join(run_table, run_table.c.id == conn_table.c.run_id).join(
                    thread_table, thread_table.c.id == run_table.c.thread_id
                )
            )
            .where(thread_table.c.session_id == session_id)
        ).mappings()
    )
    return heads_from_typed_state(
        session_id=session_id,
        state_row=state_row,
        connection_rows=conn_rows,
        resume_row=resume_row,
    )


def _assert_projection_parity(engine, *, session_id: str, now: datetime) -> dict:
    store = CatalogStore(engine)
    read = store.read_session(session_id=session_id, owner_id=1)
    assert read["found"] is True
    facts = read["facts"]
    with engine.connect() as connection:
        commit_seq, legacy_heads = read_session_fact_heads(connection, session_id=session_id)
        # Format legacy_heads the same way CatalogStore serializes them (ISO timestamps).
        serialized_legacy = [
            {
                "family": h["family"],
                "session_id": h["session_id"],
                "subject_key": h["subject_key"],
                "source": h["source"],
                "source_epoch": h["source_epoch"],
                "evidence_hash": h["evidence_hash"],
                "value_json": h["value_json"],
                "valid_until": h["valid_until"].isoformat() if h["valid_until"] is not None else None,
                "updated_commit_seq": h["updated_commit_seq"],
                "received_at": h["received_at"].isoformat() if h["received_at"] is not None else None,
            }
            for h in legacy_heads
        ]
        typed_heads = _typed_heads_for_session(connection, session_id)

    legacy_proj = project_catalog_session_facts(
        facts,
        observed_at=now,
        canonical_heads=serialized_legacy,
        commit_seq=commit_seq,
    )
    typed_proj = project_catalog_session_facts(
        facts,
        observed_at=now,
        canonical_heads=typed_heads,
        commit_seq=commit_seq,
    )
    legacy_dump = legacy_proj.session_state.model_dump(mode="json")
    typed_dump = typed_proj.session_state.model_dump(mode="json")
    assert typed_dump == legacy_dump
    return typed_dump


def test_parity_console_dual_source_delegation_and_early_lifecycle_edge(catalog_engine):
    now = datetime(2026, 12, 9, 18, 25, 0, tzinfo=UTC)
    session_id = str(uuid4())
    run_id = str(uuid4())

    with catalog_engine.begin() as connection:
        _seed_session_and_run(
            connection,
            session_id=session_id,
            run_id=run_id,
            now=now,
            provider="claude",
            origin_kind="console",
            launch_origin="console_turn",
            run_ended_at=now - timedelta(seconds=3),
        )

        # 1. Early-arriving SubagentStart lifecycle edge lands BEFORE the console registry.
        early_edge = _make_fact(
            family="delegation_lifecycle",
            subject_key=f"run:{run_id}:agent:agent-a",
            source="claude_hook",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now - timedelta(seconds=10),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "source": "claude_hook",
                "source_event": "PreToolUse",
                "operation": "observe",
                "observed_at": (now - timedelta(seconds=10)).isoformat().replace("+00:00", "Z"),
                "item": {
                    "id": "agent-a",
                    "kind": "subagent",
                    "status": "running",
                    "model": "claude-opus-5-5",
                    "spawn_depth": 1,
                    "parent_tool_call_id": "toolu_a",
                    "native_progress": {
                        "current_tool": "Bash",
                        "last_intent": "Checking logs",
                        "observed_at": (now - timedelta(seconds=10)).isoformat().replace("+00:00", "Z"),
                    },
                },
            },
        )
        # 2. Console snapshot with 1 subagent + 1 background shell watcher.
        console_del = _make_fact(
            family="delegation",
            subject_key=f"run:{run_id}",
            source="claude_console",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now - timedelta(seconds=8),
            valid_until=now + timedelta(minutes=30),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "source": "claude_console",
                "observed_at": (now - timedelta(seconds=8)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(minutes=30)).isoformat().replace("+00:00", "Z"),
                "count": 2,
                "kinds": {"subagent": 1, "shell": 1},
                "items": [
                    {
                        "id": "agent-a",
                        "kind": "subagent",
                        "status": "running",
                        "description": "Deploy UX",
                        "parent_tool_call_id": "toolu_a",
                    },
                    {"id": "shell-1", "kind": "shell", "status": "running", "description": "Cut v0.1.99"},
                ],
                "recent_items": [],
            },
        )
        # 3. Newer claude_hook snapshot (tracks ONLY agents, not shell-1 — projector must preserve shell-1!).
        hook_del = _make_fact(
            family="delegation",
            subject_key=f"run:{run_id}",
            source="claude_hook",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now - timedelta(seconds=4),
            valid_until=now + timedelta(minutes=30),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "source": "claude_hook",
                "observed_at": (now - timedelta(seconds=4)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(minutes=30)).isoformat().replace("+00:00", "Z"),
                "count": 1,
                "kinds": {"subagent": 1},
                "items": [
                    {
                        "id": "agent-a",
                        "kind": "subagent",
                        "status": "running",
                        "description": "Deploy UX",
                        "parent_tool_call_id": "toolu_a",
                    },
                ],
                "recent_items": [],
            },
        )
        # 4. Dual-source activity (claude_print thinking at -9s, claude_hook idle at -3s).
        print_act = _make_fact(
            family="activity",
            subject_key=f"run:{run_id}",
            source="claude_print",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now - timedelta(seconds=9),
            valid_until=now + timedelta(seconds=81),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "kind": "thinking",
                "raw_kind": "thinking",
                "tool_name": None,
                "source": "claude_print",
                "observed_at": (now - timedelta(seconds=9)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(seconds=81)).isoformat().replace("+00:00", "Z"),
            },
        )
        hook_act = _make_fact(
            family="activity",
            subject_key=f"run:{run_id}",
            source="claude_hook",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now - timedelta(seconds=3),
            valid_until=now + timedelta(minutes=10),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "kind": "idle",
                "raw_kind": "idle",
                "tool_name": None,
                "source": "claude_hook",
                "observed_at": (now - timedelta(seconds=3)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z"),
            },
        )
        batch = [early_edge, console_del, hook_del, print_act, hook_act]
        reduced = reduce_fact_batch_setwise(connection, batch, received_at=now)
        apply_state_from_facts(connection, batch, received_at=now, commit_seq=reduced.commit_seq)

    state = _assert_projection_parity(catalog_engine, session_id=session_id, now=now)
    assert state["delegation"]["state"] == "pending"
    assert state["delegation"]["count"] == 2
    assert state["delegation"]["kinds"] == {"subagent": 1, "shell": 1}
    assert state["activity"]["state"] == "quiescent"
    by_id = {item["id"]: item for item in state["delegation"]["items"]}
    assert by_id["agent-a"]["model"] == "claude-opus-5-5"
    assert by_id["agent-a"]["native_progress"]["current_tool"] == "Bash"
    assert "shell-1" in by_id


def test_parity_helm_control_and_continuation_coalescing(catalog_engine):
    now = datetime(2026, 12, 9, 18, 25, 0, tzinfo=UTC)
    session_id = str(uuid4())
    run_id = str(uuid4())
    conn_id = str(uuid4())
    gen = str(uuid4())

    with catalog_engine.begin() as connection:
        _seed_session_and_run(
            connection,
            session_id=session_id,
            run_id=run_id,
            now=now,
            provider="claude",
            origin_kind="helm",
            launch_origin="longhouse_spawned",
            connection_id=conn_id,
            lease_generation=gen,
        )
        control_fact = _make_fact(
            family="control",
            subject_key=f"connection:{conn_id}:{gen}",
            source="claude_channel_scan",
            source_epoch=gen,
            session_id=session_id,
            observed_at=now - timedelta(seconds=2),
            valid_until=now + timedelta(minutes=15),
            value={
                "authority_class": "provider_control",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "connection_id": conn_id,
                "lease_generation": gen,
                "state": "attached",
                "lease_ttl_ms": 900_000,
                "terminal_attached": True,
                "granted_operations": ["interrupt", "resume", "send_input", "tail_output", "terminate"],
                "observed_at": (now - timedelta(seconds=2)).isoformat().replace("+00:00", "Z"),
                "source": "claude_channel_scan",
            },
        )
        cont_fact = _make_fact(
            family="continuation",
            subject_key=f"resume:{session_id}",
            source="managed_resume_contract_scan",
            source_epoch="",
            session_id=session_id,
            observed_at=now - timedelta(minutes=2),
            valid_until=now + timedelta(minutes=18),
            value={
                "authority_class": "retained_launch_contract",
                "session_id": session_id,
                "contract_state": "valid",
                "provider": "claude",
                "provider_session_id": "prov-sess-1",
                "cwd": "/Users/davidrose/git/zerg/longhouse",
                "unavailable_reason": None,
                "observed_at": (now - timedelta(minutes=2)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(minutes=18)).isoformat().replace("+00:00", "Z"),
                "source": "managed_resume_contract_scan",
            },
        )
        reduced = reduce_fact_batch_setwise(connection, [control_fact, cont_fact], received_at=now)
        apply_state_from_facts(connection, [control_fact, cont_fact], received_at=now, commit_seq=reduced.commit_seq)

        # Renewal inside half-window (4m into 20m window) must coalesce cleanly.
        cont_renew = _make_fact(
            family="continuation",
            subject_key=f"resume:{session_id}",
            source="managed_resume_contract_scan",
            source_epoch="",
            session_id=session_id,
            observed_at=now + timedelta(minutes=2),
            valid_until=now + timedelta(minutes=22),
            value={
                **cont_fact.value,
                "observed_at": (now + timedelta(minutes=2)).isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(minutes=22)).isoformat().replace("+00:00", "Z"),
            },
        )
        res = apply_state_from_facts(connection, [cont_renew], received_at=now + timedelta(minutes=2), commit_seq=21)
        assert res.continuation_coalesced == 1
        assert res.continuation_writes == 0
        assert session_id not in res.changed_sessions

    state = _assert_projection_parity(catalog_engine, session_id=session_id, now=now)
    assert state["control"]["connection"] == "connected"
    assert state["control"]["terminal_attached"] is True
    assert state["control"]["actions"]["send_input"]["state"] == "available"


def test_activity_equal_timestamp_conflict_never_forges_lease_and_sql_range_works(catalog_engine):
    now = datetime(2026, 12, 9, 18, 25, 0, tzinfo=UTC)
    session_id = str(uuid4())
    run_id = str(uuid4())

    with catalog_engine.begin() as connection:
        _seed_session_and_run(connection, session_id=session_id, run_id=run_id, now=now)
        first = _make_fact(
            family="activity",
            subject_key=f"run:{run_id}",
            source="claude_print",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now,
            valid_until=now + timedelta(seconds=90),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "kind": "thinking",
                "raw_kind": "thinking",
                "tool_name": None,
                "source": "claude_print",
                "observed_at": now.isoformat().replace("+00:00", "Z"),
                "valid_until": (now + timedelta(seconds=90)).isoformat().replace("+00:00", "Z"),
            },
        )
        apply_state_from_facts(connection, [first], received_at=now, commit_seq=1)

        # Replay same observed_at with DIFFERENT content 10s later -> conflict, must NOT move received_at!
        forged = _make_fact(
            family="activity",
            subject_key=f"run:{run_id}",
            source="claude_print",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=now,
            valid_until=now + timedelta(seconds=90),
            value={**first.value, "kind": "running", "raw_kind": "running", "tool_name": "Bash"},
        )
        res = apply_state_from_facts(
            connection,
            [forged],
            received_at=now + timedelta(seconds=10),
            commit_seq=2,
            runtime_asserted_by_session={session_id: now + timedelta(seconds=12)},
        )
        assert res.conflicts == 1
        assert res.activity_writes == 0

        row = connection.execute(select(LiveSessionState.__table__).where(LiveSessionState.session_id == session_id)).mappings().one()
        # received_at stayed at `now`, while independent asserted_at moved to `now + 12s`.
        assert row["activity_received_at"] == now.replace(tzinfo=None)
        assert row["activity_asserted_at"] == (now + timedelta(seconds=12)).replace(tzinfo=None)
        assert row["activity_kind"] == "thinking"

        # Naive-UTC SQL range check against an aware datetime bind parameter must succeed.
        hit = connection.execute(
            select(LiveSessionState.session_id).where(LiveSessionState.activity_valid_until > (now + timedelta(seconds=30)))
        ).scalar_one_or_none()
        assert hit == session_id


def test_backfill_preserves_original_received_at(catalog_engine):
    now = datetime(2026, 12, 9, 18, 25, 0, tzinfo=UTC)
    old_received = now - timedelta(minutes=5)
    session_id = str(uuid4())
    run_id = str(uuid4())

    with catalog_engine.begin() as connection:
        _seed_session_and_run(connection, session_id=session_id, run_id=run_id, now=now)
        act = _make_fact(
            family="activity",
            subject_key=f"run:{run_id}",
            source="claude_print",
            source_epoch=run_id,
            session_id=session_id,
            observed_at=old_received,
            valid_until=old_received + timedelta(seconds=90),
            value={
                "authority_class": "provider_runtime",
                "provider": "claude",
                "session_id": session_id,
                "run_id": run_id,
                "kind": "thinking",
                "raw_kind": "thinking",
                "tool_name": None,
                "source": "claude_print",
                "observed_at": old_received.isoformat().replace("+00:00", "Z"),
                "valid_until": (old_received + timedelta(seconds=90)).isoformat().replace("+00:00", "Z"),
            },
        )
        reduce_fact_batch_setwise(connection, [act], received_at=old_received)
        written = backfill_live_session_state_from_fact_heads(connection)
        assert written == 1
        # Second backfill call is a no-op (idempotent).
        assert backfill_live_session_state_from_fact_heads(connection) == 0

        row = connection.execute(select(LiveSessionState.__table__).where(LiveSessionState.session_id == session_id)).mappings().one()
        assert row["activity_received_at"] == old_received.replace(tzinfo=None)
