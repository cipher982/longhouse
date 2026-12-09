from __future__ import annotations

import hashlib
import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy import event

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
from fastapi import HTTPException

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.protocol import HEADER_BYTES
from zerg.catalogd.protocol import MAX_PAYLOAD_BYTES
from zerg.catalogd.protocol import CatalogRpcError
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import encode_frame
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.store import CatalogStore
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionLivePreview
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.routers import agents_sessions
from zerg.routers import timeline
from zerg.services import catalog_read_gateway
from zerg.services.live_catalog_timeline import project_catalog_session_facts
from zerg.services.session_state_diagnostics import compare_session_state_axes
from zerg.services.session_state_facts_projector import project_shadow_session_state_facts
from zerg.services.workspace_suggestion_projection import WORKSPACE_CANDIDATE_PAGE_SIZE


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-reads-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


@pytest.mark.asyncio
async def test_session_reads_exclude_tombstoned_legacy_catalog_facts(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "11111111-1111-4111-8111-111111111111"
    with engine.begin() as connection:
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        connection.execute(
            LiveSessionTombstone.__table__.insert().values(
                session_id=session_id,
                deletion_revision=1,
                deleted_at=now,
                commit_seq=1,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        read = await client.call("session.read.v2", {"session_id": session_id, "owner_id": 7})
        batch = await client.call("session.read.batch.v2", {"session_ids": [session_id], "owner_id": 7})
    finally:
        await client.close()
        await daemon.close()

    assert read["found"] is False
    assert batch["facts"] == []


@pytest.mark.asyncio
async def test_session_subagents_serves_references_and_distinguishes_empty_from_missing(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id = str(uuid4())
    empty_id = str(uuid4())
    child_reference = {
        "provider_session_id": "native-child-1",
        "parent_tool_call_id": "call-1",
        "metadata": {"source": "native"},
    }
    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert(),
            [
                {
                    "session_id": parent_id,
                    "tenant_id": "default",
                    "owner_id": "42",
                    "provider": "codex",
                    "environment": "prod",
                    "machine_id": "cinder",
                    "started_at": now,
                    "last_activity_at": now,
                    "raw_state": "durable",
                    "render_state": "ready",
                    "media_state": "complete",
                    "commit_seq": 1,
                    "created_at": now,
                    "updated_at": now,
                },
                {
                    "session_id": empty_id,
                    "tenant_id": "default",
                    "owner_id": "42",
                    "provider": "codex",
                    "environment": "prod",
                    "machine_id": "cinder",
                    "started_at": now,
                    "last_activity_at": now,
                    "raw_state": "durable",
                    "render_state": "ready",
                    "media_state": "complete",
                    "commit_seq": 1,
                    "created_at": now,
                    "updated_at": now,
                },
            ],
        )
        connection.execute(
            SessionProviderFact.__table__.insert().values(
                session_id=parent_id,
                kind="delegation.spawn",
                at=now,
                source_epoch="epoch-1",
                source_position=7,
                payload_json=json.dumps({"children": [child_reference]}),
                commit_seq=1,
                created_at=now,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    monkeypatch.setattr(agents_sessions, "get_catalogd_client", lambda: client)
    try:
        observed = await client.call("session.subagents.list.v2", {"session_id": parent_id, "owner_id": "42"})
        assert observed["found"] is True
        assert observed["children"] == []
        assert observed["child_references"][0]["session_id"] is None
        assert observed["child_references"][0]["provider_session_id"] == "native-child-1"

        served = await agents_sessions.list_session_subagents(
            session_id=UUID(parent_id),
            _auth=None,
            _single=None,
            owner_id=42,
        )
        references = served.model_dump()["child_references"]
        assert [(ref["session_id"], ref["provider_session_id"], ref["parent_tool_call_id"]) for ref in references] == [
            (None, "native-child-1", "call-1")
        ]
        assert references[0]["metadata"] == {"source": "native"}
        assert datetime.fromisoformat(references[0]["at"]) == now

        empty = await agents_sessions.list_session_subagents(
            session_id=UUID(empty_id),
            _auth=None,
            _single=None,
            owner_id=42,
        )
        assert empty.model_dump()["children"] == []
        assert empty.model_dump()["child_references"] == []

        missing_id = str(uuid4())
        missing = await client.call("session.subagents.list.v2", {"session_id": missing_id, "owner_id": "42"})
        assert missing == {"found": False, "session_id": missing_id, "children": [], "child_references": []}
        with pytest.raises(HTTPException) as raised:
            await agents_sessions.list_session_subagents(
                session_id=UUID(missing_id),
                _auth=None,
                _single=None,
                owner_id=42,
            )
        assert raised.value.status_code == 404

        monkeypatch.setattr(timeline, "get_catalogd_client", lambda: None)
        with pytest.raises(HTTPException) as timeline_unavailable:
            await timeline.get_timeline_session_subagents(
                session_id=UUID(parent_id),
                current_user=SimpleNamespace(id=42),
            )
        assert timeline_unavailable.value.status_code == 503
    finally:
        await client.close()
        await daemon.close()


def _seed_session(
    connection,
    *,
    session_id: str,
    device_id: str,
    now: datetime,
    project: str = "zerg",
    owner_id: str | None = None,
    cwd: str = "/Users/david/git/zerg",
    environment: str = "prod",
    launch_actor: str | None = None,
    origin_kind: str | None = None,
    hidden_from_default_timeline: int = 0,
    user_hidden_from_timeline: int = 0,
    first_user_message_preview: str | None = None,
    branch_kind: str = "root",
) -> None:
    thread_id = str(uuid4())
    run_id = session_id
    connection.execute(
        LiveSessionCatalog.__table__.insert().values(
            session_id=session_id,
            provider="codex",
            environment=environment,
            project=project,
            device_id=device_id,
            device_name="Cinder",
            cwd=cwd,
            git_repo="https://github.com/cipher982/longhouse.git",
            git_branch="main",
            started_at=now - timedelta(hours=2),
            last_activity_at=now - timedelta(minutes=2),
            primary_thread_id=thread_id,
            launch_actor=launch_actor,
            origin_kind=origin_kind,
            hidden_from_default_timeline=hidden_from_default_timeline,
            user_hidden_from_timeline=user_hidden_from_timeline,
            first_user_message_preview=first_user_message_preview,
        )
    )
    connection.execute(
        LiveSession.__table__.insert().values(
            session_id=session_id,
            owner_id=owner_id,
            provider="codex",
            device_id=device_id,
            state="attached",
            started_at=now - timedelta(hours=2),
            last_seen_at=now,
            updated_at=now,
        )
    )
    connection.execute(
        LiveTimelineCard.__table__.insert().values(
            session_id=session_id,
            provider="codex",
            environment=environment,
            project=project,
            device_id=device_id,
            cwd=cwd,
            started_at=now - timedelta(hours=2),
            last_activity_at=now - timedelta(minutes=2),
            user_messages=2,
            assistant_messages=3,
            tool_calls=4,
            parser_revision="parser-v2",
            launch_actor=launch_actor,
            origin_kind=origin_kind,
            hidden_from_default_timeline=hidden_from_default_timeline,
            user_hidden_from_timeline=user_hidden_from_timeline,
            first_user_message_preview=first_user_message_preview,
        )
    )
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id,
            session_id=session_id,
            provider="codex",
            is_primary=1,
            branch_kind=branch_kind,
            origin_kind=origin_kind,
            hidden_from_default_timeline=hidden_from_default_timeline,
            created_at=now - timedelta(hours=2),
            updated_at=now,
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id,
            thread_id=thread_id,
            provider="codex",
            host_id=device_id,
            launch_origin="longhouse_spawned",
            started_at=now - timedelta(hours=1),
        )
    )
    connection.execute(
        LiveSessionConnection.__table__.insert().values(
            run_id=run_id,
            control_plane="managed_local",
            acquisition_kind="spawned_control",
            adapter_connection_id=f"connection-{session_id}",
            lease_generation=f"lease-{session_id}",
            state="attached",
            device_id=device_id,
            can_send_input=1,
            acquired_at=now - timedelta(hours=1),
            last_health_at=now,
        )
    )
    connection.execute(
        LiveControlLease.__table__.insert().values(
            session_id=session_id,
            provider="codex",
            device_id=device_id,
            machine_id=device_id,
            state="attached",
            sequence=9,
            heartbeat_at=now,
            payload_json=json.dumps(
                {
                    "bridge_status": "ready",
                    "thread_subscription_status": "subscribed",
                    "lease_ttl_ms": 900000,
                }
            ),
            updated_at=now,
        )
    )
    connection.execute(
        LiveSessionThreadAlias.__table__.insert().values(
            thread_id=thread_id,
            provider="codex",
            alias_kind="provider_session_id",
            alias_value=f"provider-{session_id}",
            first_seen_at=now,
            last_seen_at=now,
        )
    )
    connection.execute(
        LiveSessionThreadAlias.__table__.insert().values(
            thread_id=thread_id,
            provider="codex",
            alias_kind="source_path",
            alias_value=f"/sessions/{session_id}.jsonl",
            first_seen_at=now,
            last_seen_at=now,
        )
    )
    connection.execute(
        LiveRuntimeState.__table__.insert().values(
            runtime_key=f"codex:{session_id}",
            session_id=session_id,
            thread_id=thread_id,
            run_id=run_id,
            provider="codex",
            device_id=device_id,
            phase="quiescent",
            phase_source="hook",
            timeline_anchor_at=now,
            runtime_version=7,
            updated_at=now,
        )
    )
    connection.execute(
        LiveLaunchReadiness.__table__.insert().values(
            session_id=session_id,
            owner_id="7",
            provider="codex",
            device_id=device_id,
            execution_lifetime="live_control",
            state="adopted",
            created_at=now,
            updated_at=now,
        )
    )
    connection.execute(
        LiveSessionLivePreview.__table__.insert().values(
            session_id=session_id,
            thread_id=thread_id,
            turn_key=f"turn:{session_id}",
            seq=7,
            preview_text="Streaming output",
            provisional_cursor=f"turn:{session_id}:7",
            provisional_complete=0,
            event_origin="live_provisional",
            preview_observed_at=now,
            preview_updated_at=now,
            source="codex_bridge_live",
            last_observation_id=f"observation:{session_id}:7",
        )
    )


def test_batch_session_read_filters_every_fact_by_owner(tmp_path):
    database_path = tmp_path / "owner-batch.db"
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    owned_id = str(uuid4())
    other_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert(),
            [
                {"id": 1, "email": "owner@example.com", "role": "USER", "is_active": True},
                {"id": 2, "email": "other@example.com", "role": "USER", "is_active": True},
            ],
        )
        _seed_session(connection, session_id=owned_id, device_id="owned", now=now, owner_id="1")
        _seed_session(connection, session_id=other_id, device_id="other", now=now, owner_id="2")

    try:
        result = CatalogStore(engine).read_sessions(session_ids=[owned_id, other_id], owner_id=1)
        assert [facts["catalog"]["session_id"] for facts in result["facts"]] == [owned_id]
    finally:
        engine.dispose()


def _reducer_fact(*, family: str, session_id: str, now: datetime) -> ReducerFact:
    run_id = session_id
    connection_id = f"connection-{session_id}"
    lease_generation = f"lease-{session_id}"
    if family == "activity":
        value = {
            "authority_class": "provider_runtime",
            "provider": "codex",
            "session_id": session_id,
            "run_id": run_id,
            "kind": "running",
            "raw_kind": "running",
            "tool_name": "Shell",
            "source": "provider_runtime",
            "observed_at": now.isoformat(),
            "valid_until": (now + timedelta(minutes=2)).isoformat(),
        }
        return ReducerFact(
            family=family,
            subject_key=f"run:{run_id}",
            source="provider_runtime",
            source_epoch=run_id,
            source_seq=1,
            dedupe_key="a" * 64,
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=now,
            session_id=session_id,
            valid_until=now + timedelta(minutes=2),
        )
    value = {
        "authority_class": "provider_control",
        "provider": "codex",
        "session_id": session_id,
        "run_id": run_id,
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "granted_operations": ["interrupt", "send_input"],
        "state": "attached",
        "lease_ttl_ms": 120_000,
        "source": "provider_control",
        "observed_at": now.isoformat(),
    }
    return ReducerFact(
        family=family,
        subject_key=f"connection:{connection_id}:{lease_generation}",
        source="provider_control",
        source_epoch=lease_generation,
        source_seq=1,
        dedupe_key="b" * 64,
        evidence_hash=canonical_evidence_hash(value),
        value=value,
        observed_at=now,
        session_id=session_id,
        valid_until=now + timedelta(minutes=2),
    )


@pytest.mark.asyncio
async def test_canonical_session_reads_prefer_storage_v2_facts_without_legacy_catalog_rows(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=session_id,
                tenant_id="default",
                owner_id="42",
                provider="codex",
                environment="prod",
                machine_id="cinder",
                project="longhouse",
                cwd="/workspace/longhouse",
                git_repo="cipher982/longhouse",
                git_branch="main",
                started_at=now - timedelta(hours=1),
                last_activity_at=now,
                ended_at=now,
                user_messages=2,
                assistant_messages=3,
                tool_calls=4,
                summary_title="Storage v2 session",
                first_user_message_preview="Migrate the database",
                last_visible_text_preview="Done",
                transcript_revision=7,
                current_render_generation=str(uuid4()),
                raw_state="durable",
                render_state="ready",
                media_state="complete",
                commit_seq=7,
                created_at=now,
                updated_at=now,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        read = await client.call("session.read.v2", {"session_id": session_id})
        assert read["found"] is True
        assert read["facts"]["catalog"]["device_id"] == "cinder"
        assert read["facts"]["catalog"]["summary_title"] == "Storage v2 session"
        assert read["facts"]["catalog"]["ended_at"] == now.isoformat()
        assert read["facts"]["catalog"]["closed_at"] is None
        assert read["facts"]["transcript_coordinates"] == {
            "source_revision": None,
            "durable_revision": 7,
            "transcript_revision": 7,
            "render_revision": None,
            "last_append_at": None,
        }
        projected = project_catalog_session_facts(read["facts"], observed_at=datetime.fromisoformat(read["observed_at"]))
        assert projected.session_state.disposition.state == "open"
        canonical = project_catalog_session_facts(
            read["facts"],
            observed_at=datetime.fromisoformat(read["observed_at"]),
            canonical_heads=[],
            commit_seq=int(read["commit_seq"]),
        )
        assert canonical.session_state.transcript.source_revision is None
        assert canonical.session_state.transcript.durable_revision == 7
        assert canonical.session_state.transcript.render_revision is None
        assert canonical.session_state.transcript.transcript_revision == 7
        assert read["facts"]["card"]["archive_state"] == "current"
        assert read["facts"]["card"]["tool_calls"] == 4
        timeline = await client.call(
            "session.timeline.list.v2",
            {
                "project": "longhouse",
                "provider": None,
                "environment": None,
                "include_test": False,
                "hide_autonomous": True,
                "include_automation": False,
                "device_id": None,
                "days_back": 7,
                "limit": 20,
                "offset": 0,
            },
        )
        assert timeline["total"] == 1
        assert timeline["rows"][0]["facts"]["catalog"]["session_id"] == session_id
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_storage_archive_progress_cannot_close_or_overwrite_live_session_identity(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    open_session_id = str(uuid4())
    closed_session_id = str(uuid4())
    explicit_closed_at = now - timedelta(minutes=1)
    with engine.begin() as connection:
        for session_id in (open_session_id, closed_session_id):
            _seed_session(connection, session_id=session_id, device_id="cinder", now=now)
            connection.execute(
                StorageSession.__table__.insert().values(
                    session_id=session_id,
                    tenant_id="default",
                    provider="codex",
                    environment="prod",
                    machine_id="archive-machine",
                    project="archive-project",
                    cwd="/archive/cwd",
                    started_at=now - timedelta(hours=3),
                    last_activity_at=now,
                    ended_at=now,
                    transcript_revision=9,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    commit_seq=9,
                    created_at=now,
                    updated_at=now,
                )
            )
        connection.execute(
            LiveSessionCatalog.__table__.update()
            .where(LiveSessionCatalog.session_id == closed_session_id)
            .values(closed_at=explicit_closed_at, close_reason="user_closed")
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        open_read = await client.call("session.read.v2", {"session_id": open_session_id})
        open_facts = open_read["facts"]
        assert open_facts["catalog"]["ended_at"] == now.isoformat()
        assert open_facts["catalog"]["closed_at"] is None
        assert open_facts["catalog"]["device_id"] == "cinder"
        assert open_facts["catalog"]["device_name"] == "Cinder"
        assert open_facts["catalog"]["primary_thread_id"] is not None
        assert open_facts["latest_run"]["ended_at"] is None
        open_state = project_catalog_session_facts(open_facts, observed_at=datetime.fromisoformat(open_read["observed_at"])).session_state
        assert open_state.disposition.state == "open"
        assert open_state.run is not None and open_state.run.lifecycle != "ended"

        closed_read = await client.call("session.read.v2", {"session_id": closed_session_id})
        assert closed_read["facts"]["catalog"]["closed_at"] == explicit_closed_at.isoformat()
        assert closed_read["facts"]["catalog"]["close_reason"] == "user_closed"
    finally:
        await client.close()
        await daemon.close()


def test_storage_timeline_filters_fall_back_to_live_identity_for_null_project(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    session_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="cursor",
                environment="development",
                project="longhouse",
                device_id="cinder",
                device_name="Cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
            )
        )
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=session_id,
                tenant_id="default",
                provider="cursor",
                environment="development",
                machine_id="cinder",
                project=None,
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                assistant_messages=1,
                first_user_message_preview="Reply with exactly marker",
                render_state="ready",
                raw_state="durable",
                media_state="complete",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )

    result = CatalogStore(engine).list_session_timeline(
        project="longhouse",
        provider="cursor",
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=None,
        days_back=7,
        limit=20,
        offset=0,
    )

    assert result["total"] == 1
    assert result["rows"][0]["facts"]["catalog"]["project"] == "longhouse"
    assert result["rows"][0]["facts"]["catalog"]["provider"] == "cursor"
    engine.dispose()


def test_canonical_storage_timeline_filters_fall_back_to_live_owner(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    session_id = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                provider="cursor",
                environment="development",
                project="longhouse",
                device_id="cinder",
                device_name="Cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
            )
        )
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id=session_id,
                owner_id="1",
                provider="cursor",
                device_id="cinder",
                machine_id="cinder",
                state="idle",
                started_at=now,
                last_seen_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=session_id,
                tenant_id="default",
                owner_id=None,
                provider="cursor",
                environment="local",
                machine_id="cinder",
                project=None,
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                assistant_messages=1,
                first_user_message_preview="Reply with exactly marker",
                render_state="ready",
                raw_state="durable",
                media_state="complete",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )

    result = CatalogStore(engine).list_session_timeline(
        project="longhouse",
        provider="cursor",
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=None,
        days_back=7,
        limit=20,
        offset=0,
        owner_id=1,
        include_state_heads=True,
    )

    assert result["total"] == 1
    assert result["rows"][0]["facts"]["catalog"]["project"] == "longhouse"
    assert result["rows"][0]["facts"]["catalog"]["provider"] == "cursor"
    engine.dispose()


def _timeline_page(store: CatalogStore, *, limit: int, days_back: int = 7) -> list[str]:
    result = store.list_session_timeline(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=None,
        days_back=days_back,
        limit=limit,
        offset=0,
    )
    return [row["facts"]["catalog"]["session_id"] for row in result["rows"]]


def _insert_page_session(connection, *, session_id: str, activity_at: datetime) -> None:
    """One ordinary catalog + card row at ``activity_at``."""

    connection.execute(
        LiveSessionCatalog.__table__.insert().values(
            session_id=session_id,
            provider="omp",
            environment="development",
            project="zerg",
            device_id="cinder",
            device_name="cinder",
            cwd="/workspace/zerg",
            started_at=activity_at,
            last_activity_at=activity_at,
        )
    )
    connection.execute(
        LiveTimelineCard.__table__.insert().values(
            session_id=session_id,
            provider="omp",
            environment="development",
            project="zerg",
            device_id="cinder",
            cwd="/workspace/zerg",
            started_at=activity_at,
            last_activity_at=activity_at,
            user_messages=1,
            parser_revision="parser-v2",
        )
    )


def _insert_control_head(connection, *, session_id: str, observed_at: datetime, **overrides) -> str:
    """A control head for one session, returning its subject key for re-stamping."""

    thread_id, run_id = str(uuid4()), str(uuid4())
    connection_id, lease_generation = str(uuid4()), str(uuid4())
    subject_key = overrides.pop("subject_key", f"connection:{connection_id}:{lease_generation}")
    source = overrides.pop("source", "omp_helm_scan")
    overrides.pop("source_epoch", None)
    value = {
        "authority_class": "provider_control",
        "session_id": session_id,
        "state": "detached",
        "terminal_attached": 0,
        "lease_ttl_ms": 900_000,
        "observed_at": observed_at.isoformat(),
        **overrides.pop("value", {}),
    }
    obs_naive = observed_at.astimezone(UTC).replace(tzinfo=None)
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id,
            session_id=session_id,
            provider="codex",
            branch_kind="root",
            is_primary=1,
            created_at=observed_at,
            updated_at=observed_at,
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id,
            thread_id=thread_id,
            provider="codex",
            launch_origin="longhouse_spawned",
            started_at=observed_at,
        )
    )
    connection.execute(
        LiveSessionConnection.__table__.insert().values(
            run_id=run_id,
            adapter_connection_id=connection_id,
            lease_generation=lease_generation,
            control_plane="codex_app_server",
            acquisition_kind="spawned_control",
            state=str(value["state"]),
            acquired_at=observed_at,
            last_health_at=observed_at,
            control_source=source,
            control_state=str(value["state"]),
            control_observed_at=obs_naive,
            control_lease_ttl_ms=int(value["lease_ttl_ms"]),
            control_terminal_attached=1 if value.get("terminal_attached") else 0,
            control_granted_ops_json=json.dumps([]),
            control_evidence_hash=hashlib.sha256(f"{subject_key}{observed_at.isoformat()}".encode()).hexdigest(),
            control_valid_until=obs_naive + timedelta(milliseconds=int(value["lease_ttl_ms"])),
        )
    )
    return subject_key


def _insert_attached_helm(connection, *, activity_at: datetime, observed_at: datetime) -> str:
    """A human Helm with an exact, fresh attached terminal and a quiet transcript."""

    session_id, thread_id, run_id = str(uuid4()), str(uuid4()), str(uuid4())
    connection_id, lease_generation = str(uuid4()), str(uuid4())
    _insert_page_session(connection, session_id=session_id, activity_at=activity_at)
    connection.execute(
        LiveSessionCatalog.__table__.update()
        .where(LiveSessionCatalog.__table__.c.session_id == session_id)
        .values(primary_thread_id=thread_id, launch_actor="human_shell", launch_surface="terminal")
    )
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id,
            session_id=session_id,
            provider="omp",
            branch_kind="root",
            is_primary=1,
            created_at=observed_at,
            updated_at=observed_at,
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id,
            thread_id=thread_id,
            provider="omp",
            launch_origin="longhouse_spawned",
            started_at=observed_at,
        )
    )
    connection.execute(
        LiveSessionConnection.__table__.insert().values(
            run_id=run_id,
            adapter_connection_id=connection_id,
            lease_generation=lease_generation,
            control_plane="omp_helm",
            acquisition_kind="spawned_control",
            state="attached",
            device_id="cinder",
            acquired_at=observed_at,
            last_health_at=observed_at,
            control_source="omp_helm_scan",
            control_state="attached",
            control_observed_at=observed_at.astimezone(UTC).replace(tzinfo=None),
            control_lease_ttl_ms=900_000,
            control_terminal_attached=1,
            control_granted_ops_json="[]",
            control_evidence_hash=hashlib.sha256(f"{connection_id}{lease_generation}".encode()).hexdigest(),
            control_valid_until=(observed_at + timedelta(milliseconds=900_000)).astimezone(UTC).replace(tzinfo=None),
        )
    )
    _insert_control_head(
        connection,
        session_id=session_id,
        observed_at=observed_at,
        source="omp_helm_scan",
        value={
            "run_id": run_id,
            "connection_id": connection_id,
            "lease_generation": lease_generation,
            "state": "attached",
            "terminal_attached": 1,
        },
    )
    return session_id


def test_timeline_window_keeps_a_quiet_attached_helm_session(daemon_paths):
    """A session the served state calls open cannot be paged out of the window.

    A Helm session can be open with a terminal attached and no transcript write
    for a day. Ordering the window by transcript recency alone put it outside
    the first page — it left the app entirely while its own card anchor still
    sorted it first. The window keeps it by tier now, not by luck.
    """

    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)

    with engine.begin() as connection:
        for index in range(20):
            _insert_page_session(connection, session_id=str(uuid4()), activity_at=now - timedelta(minutes=index))
        quiet_id = _insert_attached_helm(connection, activity_at=now - timedelta(days=1), observed_at=now)

    result = CatalogStore(engine).list_session_timeline(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=True,
        include_automation=False,
        device_id=None,
        days_back=7,
        limit=5,
        offset=0,
    )

    page = [row["facts"]["catalog"]["session_id"] for row in result["rows"]]
    assert result["total"] == 21
    assert quiet_id in page
    assert page[0] == quiet_id
    engine.dispose()


def test_timeline_page_is_stable_while_dead_heads_are_restamped(daemon_paths):
    """Dead sessions must not take the page from live ones, read after read.

    Every Helm provider ships a control fact for each retained state file, dead
    or alive, stamped with the heartbeat's own time. Those heads are re-stamped
    continuously, so ranking the page on "newest head write" served a rotating
    batch of dead sessions and pushed live ones out — the iOS timeline then
    deleted every row that left and re-added it on the way back in.
    """

    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    dead_at = now + timedelta(seconds=10)

    with engine.begin() as connection:
        for _index in range(30):
            session_id = str(uuid4())
            _insert_page_session(connection, session_id=session_id, activity_at=now - timedelta(days=2))
            _insert_control_head(connection, session_id=session_id, observed_at=dead_at)
        open_ids = [_insert_attached_helm(connection, activity_at=now - timedelta(days=1), observed_at=now) for _ in range(3)]

    store = CatalogStore(engine)
    first = _timeline_page(store, limit=5)

    # The next engine sweep re-stamps every control head it carries, including
    # the ones that say the session is not live.
    with engine.begin() as connection:
        bumped = (dead_at + timedelta(seconds=10)).astimezone(UTC).replace(tzinfo=None)
        connection.execute(
            LiveSessionConnection.__table__.update()
            .where(LiveSessionConnection.__table__.c.control_state == "detached")
            .values(control_observed_at=bumped, control_valid_until=bumped + timedelta(milliseconds=900_000))
        )

    second = _timeline_page(store, limit=5)
    assert second == first
    for session_id in open_ids:
        assert session_id in second
    engine.dispose()


def test_timeline_window_admits_every_kind_of_current_work(daemon_paths):
    """Each branch of the served open tier survives the page cut.

    The SQL predicate is a superset of `_working_set`, so a Needs-you row, a
    session waiting on delegated work, or a Console turn dispatched without
    activity evidence yet cannot be hidden behind newer history.
    """

    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    activity_until = now + timedelta(minutes=5)

    with engine.begin() as connection:
        for index in range(20):
            _insert_page_session(connection, session_id=str(uuid4()), activity_at=now - timedelta(minutes=index))

        attached_id = _insert_attached_helm(connection, activity_at=now - timedelta(days=1), observed_at=now)

        # Running, run-bound activity with no terminal at all.
        running_id, running_thread, running_run = str(uuid4()), str(uuid4()), str(uuid4())
        _insert_page_session(connection, session_id=running_id, activity_at=now - timedelta(days=1))
        connection.execute(
            LiveSessionThread.__table__.insert().values(
                id=running_thread,
                session_id=running_id,
                provider="omp",
                branch_kind="root",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionRun.__table__.insert().values(
                id=running_run,
                thread_id=running_thread,
                provider="omp",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id=running_id,
                updated_commit_seq=1,
                updated_at=now.astimezone(UTC).replace(tzinfo=None),
                activity_run_id=running_run,
                activity_kind="running",
                activity_raw_kind="running",
                activity_source="provider_runtime",
                activity_observed_at=now.astimezone(UTC).replace(tzinfo=None),
                activity_received_at=now.astimezone(UTC).replace(tzinfo=None),
                activity_valid_until=activity_until.astimezone(UTC).replace(tzinfo=None),
                activity_sources_json=json.dumps(
                    {
                        "provider_runtime": {
                            "authority_class": "provider_runtime",
                            "session_id": running_id,
                            "run_id": running_run,
                            "kind": "running",
                            "raw_kind": "running",
                            "source": "provider_runtime",
                            "observed_at": now.isoformat(),
                            "valid_until": activity_until.isoformat(),
                            "received_at": now.isoformat(),
                        }
                    }
                ),
            )
        )

        # A provider question nobody has answered.
        asking_id = str(uuid4())
        _insert_page_session(connection, session_id=asking_id, activity_at=now - timedelta(days=1))
        connection.execute(
            LiveInteractionRequest.__table__.insert().values(
                id=str(uuid4()),
                session_id=asking_id,
                runtime_key=f"omp:{asking_id}",
                provider="omp",
                request_key=str(uuid4()),
                kind="question",
                status="pending",
                can_respond=1,
                projection_json="{}",
                occurred_at=now,
                last_seen_at=now,
                expires_at=now + timedelta(minutes=10),
                created_at=now,
                updated_at=now,
            )
        )

        # Background work this session started and is still waiting on.
        delegating_id = str(uuid4())
        _insert_page_session(connection, session_id=delegating_id, activity_at=now - timedelta(days=1))
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id=delegating_id,
                updated_commit_seq=1,
                updated_at=now.astimezone(UTC).replace(tzinfo=None),
                delegation_count=2,
                delegation_valid_until=activity_until.astimezone(UTC).replace(tzinfo=None),
                delegation_sources_json=json.dumps(
                    {
                        "provider_runtime": {
                            "authority_class": "provider_runtime",
                            "session_id": delegating_id,
                            "count": 2,
                            "kinds": {"subagent": 2},
                            "source": "provider_runtime",
                            "observed_at": now.isoformat(),
                            "valid_until": activity_until.isoformat(),
                            "received_at": now.isoformat(),
                        }
                    }
                ),
            )
        )

        # A Console turn dispatched and not yet carrying activity evidence.
        console_id = str(uuid4())
        _insert_page_session(connection, session_id=console_id, activity_at=now - timedelta(days=1))
        connection.execute(
            LiveConsoleTurn.__table__.insert().values(
                id=str(uuid4()),
                session_id=console_id,
                thread_id=str(uuid4()),
                receipt_id=str(uuid4()),
                state="active",
                provider="omp",
                device_id="cinder",
                cwd="/workspace/zerg",
                created_at=now,
                updated_at=now,
            )
        )

    open_ids = {attached_id, running_id, asking_id, delegating_id, console_id}
    page = _timeline_page(CatalogStore(engine), limit=len(open_ids))
    assert open_ids <= set(page)
    engine.dispose()


def test_catalog_gateway_normalizes_missing_file_backing(monkeypatch):
    monkeypatch.setattr(
        catalog_read_gateway,
        "catalogd_paths",
        lambda: (_ for _ in ()).throw(RuntimeError("not file backed")),
    )
    with pytest.raises(catalog_read_gateway.CatalogReadError, match="temporarily unavailable"):
        catalog_read_gateway.active_owner_id()


def test_catalog_gateway_gives_timeline_snapshot_its_measured_bounded_budget(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, _method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert params["owner_id"] == 1
        attempts.append(timeout_seconds)
        if len(attempts) == 1:
            raise catalog_read_gateway.CatalogUnavailable("transient")
        return {"rows": [], "total": 0}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    result = catalog_read_gateway.canonical_timeline_snapshot({}, owner_id=1)

    assert result == {"rows": [], "total": 0}
    assert attempts == [1.5, 1.5]


def test_catalog_gateway_gives_workspace_ranking_its_measured_bounded_budget(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "machine.workspace.list.v2"
        assert params == {"owner_id": 1, "device_id": "cinder", "limit": 50, "days_back": 180}
        attempts.append(timeout_seconds)
        if len(attempts) == 1:
            raise catalog_read_gateway.CatalogUnavailable("transient")
        return {"workspaces": []}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    result = catalog_read_gateway.machine_workspaces(
        owner_id=1,
        device_id="cinder",
        limit=50,
        days_back=180,
    )

    assert result == {"workspaces": []}
    assert attempts == [1.0, 1.0]


def test_catalog_gateway_gives_search_hydration_its_measured_bounded_budget(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "session.shadow_state.read.v2"
        assert params == {"session_id": "session-1", "owner_id": 1}
        attempts.append(timeout_seconds)
        if len(attempts) == 1:
            raise catalog_read_gateway.CatalogUnavailable("transient")
        return {"found": True}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    result = catalog_read_gateway.shadow_session_state_snapshot("session-1", owner_id=1)

    assert result == {"found": True}
    assert attempts == [1.0, 1.0]


def test_catalog_gateway_retries_retryable_read_lane_collision(monkeypatch):
    attempts: list[float] = []
    sleeps: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "session.shadow_state.read.batch.v2"
        assert params == {"session_ids": ["session-1"], "owner_id": 1}
        attempts.append(timeout_seconds)
        if len(attempts) <= 3:
            raise CatalogRemoteError(
                CatalogRpcError(
                    code="resource_exhausted",
                    message="catalog read lane is full",
                    retryable=True,
                    retry_after_ms=25,
                    details={},
                )
            )
        return {"sessions": []}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)
    monkeypatch.setattr(catalog_read_gateway.time, "sleep", sleeps.append)

    result = catalog_read_gateway.shadow_session_states_snapshot(["session-1"], owner_id=1)

    assert result == {"sessions": []}
    assert len(attempts) == 4
    assert sleeps == [0.025, 0.05, 0.1]


def test_catalog_gateway_gives_title_health_its_measured_bounded_budget(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "storage.session.title.dependency.health.v2"
        assert params == {}
        attempts.append(timeout_seconds)
        if len(attempts) == 1:
            raise catalog_read_gateway.CatalogUnavailable("transient")
        return {"status": "healthy", "pending_sessions": 0}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    result = catalog_read_gateway.title_dependency_health()

    assert result == {"status": "healthy", "pending_sessions": 0}
    assert attempts == [2.0, 2.0]


def test_catalog_gateway_keeps_fast_reads_on_short_budget(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "auth.owner.get.v2"
        assert params == {}
        attempts.append(timeout_seconds)
        return {"found": False, "owner_id": None}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    assert catalog_read_gateway.active_owner_id() is None
    assert attempts == [0.35]


@pytest.mark.parametrize("method", ["session.read.v2", "session.read.batch.v2"])
def test_catalog_gateway_gives_composed_session_snapshots_a_bounded_retry_budget(monkeypatch, method):
    attempts: list[float] = []

    def fake_call(_socket_path, called_method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert called_method == method
        assert params == {"session_ids": ["session-1"]}
        attempts.append(timeout_seconds)
        if len(attempts) == 1:
            raise catalog_read_gateway.CatalogUnavailable("transient")
        return {"sessions": []}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    assert catalog_read_gateway._call(method, {"session_ids": ["session-1"]}) == {"sessions": []}
    assert attempts == [1.0, 1.0]


def test_catalog_gateway_waits_through_cold_session_read_lane_burst(monkeypatch):
    attempts: list[float] = []
    sleeps: list[float] = []
    monotonic_seconds = 0.0

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "session.read.v2"
        assert params == {"session_id": "session-1", "owner_id": 1}
        attempts.append(timeout_seconds)
        if len(attempts) < 14:
            raise CatalogRemoteError(
                CatalogRpcError(
                    code="resource_exhausted",
                    message="catalog read lane is full",
                    retryable=True,
                    retry_after_ms=25,
                    details={},
                )
            )
        return {"found": True}

    def fake_sleep(seconds):
        nonlocal monotonic_seconds
        sleeps.append(seconds)
        monotonic_seconds += seconds

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)
    monkeypatch.setattr(catalog_read_gateway.time, "monotonic", lambda: monotonic_seconds)
    monkeypatch.setattr(catalog_read_gateway.time, "sleep", fake_sleep)

    assert catalog_read_gateway.session_snapshot("session-1", owner_id=1) == {"found": True}
    assert len(attempts) == 14
    assert sum(sleeps) == pytest.approx(2.625)


def test_catalog_gateway_uses_full_session_budget_after_transport_timeouts(monkeypatch):
    attempts: list[float] = []

    def fake_call(_socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "session.read.v2"
        assert params == {"session_id": "session-1", "owner_id": 1}
        attempts.append(timeout_seconds)
        if len(attempts) < 4:
            raise catalog_read_gateway.CatalogUnavailable("cold snapshot timed out")
        return {"found": True}

    monkeypatch.setattr(catalog_read_gateway, "catalogd_paths", lambda: (Path("/tmp/live.db"), Path("/tmp/catalog.sock")))
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", fake_call)

    assert catalog_read_gateway.session_snapshot("session-1", owner_id=1) == {"found": True}
    assert attempts == [1.0, 1.0, 1.0, 1.0]


@pytest.mark.asyncio
async def test_active_owner_read_is_catalog_owned(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert(),
            [
                {
                    "id": 1,
                    "email": "service@example.com",
                    "role": "USER",
                    "provider": "service",
                    "is_active": True,
                },
                {
                    "id": 7,
                    "email": "owner@example.com",
                    "role": "ADMIN",
                    "provider": None,
                    "is_active": True,
                },
            ],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("auth.owner.get.v2", {})
        assert result["found"] is True
        assert result["owner_id"] == 7
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_session_timeline_and_read_return_assembled_snapshot_facts(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    first_id = "11111111-1111-4111-8111-111111111111"
    second_id = "22222222-2222-4222-8222-222222222222"
    pending_id = "33333333-3333-4333-8333-333333333333"
    heartbeat_statements: list[str] = []

    def capture_heartbeat_query(_connection, _cursor, statement, _parameters, _context, _executemany):
        # Reads only: catalogd's startup refresh analyzes every table by name.
        if "live_heartbeat_stamps" in statement and not statement.lstrip().upper().startswith("ANALYZE"):
            heartbeat_statements.append(statement.lower())

    with engine.begin() as connection:
        _seed_session(connection, session_id=first_id, device_id="cinder", now=now)
        _seed_session(connection, session_id=second_id, device_id="clifford", now=now - timedelta(hours=1))
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(minutes=1),
                    "is_offline": 1,
                },
                {
                    "device_id": "cinder",
                    "received_at": now,
                    "is_offline": 0,
                },
                {
                    "device_id": "clifford",
                    "received_at": now - timedelta(hours=1),
                    "is_offline": 0,
                },
            ],
        )
        connection.execute(
            LiveInteractionRequest.__table__.insert().values(
                id="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                session_id=first_id,
                runtime_key=f"codex:{first_id}",
                provider="codex",
                request_key=f"codex:{first_id}:question-1",
                kind="structured_question",
                status="pending",
                can_respond=1,
                projection_json={"summary": "Choose a migration path"},
                occurred_at=now,
                last_seen_at=now,
                expires_at=now + timedelta(minutes=5),
            )
        )
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=pending_id,
                provider="codex",
                environment="prod",
                project="zerg",
                device_id="cinder",
                started_at=now,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._engine is not None
    event.listen(daemon._engine, "before_cursor_execute", capture_heartbeat_query)
    client = CatalogClient(socket_path)
    try:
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
                "limit": 1,
                "offset": 0,
            },
        )
        assert result["commit_seq"] == "0"
        assert result["total"] == 2
        assert result["has_real_sessions"] is True
        assert len(result["rows"]) == 1
        facts = result["rows"][0]["facts"]
        assert facts["catalog"]["session_id"] == first_id
        assert facts["card"]["tool_calls"] == 4
        assert facts["runtime"]["phase"] == "quiescent"
        assert facts["readiness"]["state"] == "adopted"
        assert facts["primary_thread"]["id"] == facts["catalog"]["primary_thread_id"]
        assert facts["latest_run"]["thread_id"] == facts["primary_thread"]["id"]
        assert facts["connections"][0]["can_send_input"] == 1
        assert facts["pending_interaction"]["id"] == "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        assert facts["machine_heartbeat"] == {
            "device_id": "cinder",
            "received_at": now.isoformat(),
            "is_offline": 0,
        }
        assert heartbeat_statements
        # Bounded to one row per device: an index seek per machine, never the
        # machine's heartbeat history.
        assert all("limit" in statement and "live_heartbeat_stamps.device_id =" in statement for statement in heartbeat_statements)
        assert facts["provider_alias"] is None
        assert facts["resume"] == {
            "provider_session_id": f"provider-{first_id}",
            "source_path": f"/sessions/{first_id}.jsonl",
            "ever_managed": False,
        }
        assert "display_phase" not in facts and "status" not in facts

        read = await client.call("session.read.v2", {"session_id": first_id})
        assert read["found"] is True
        assert read["facts"]["catalog"]["session_id"] == first_id
        assert read["facts"]["control_leases"][0]["sequence"] == 9
        assert read["facts"]["live_preview"]["preview_text"] == "Streaming output"
        assert read["facts"]["provider_alias"] == f"provider-{first_id}"
        assert read["facts"]["resume"] == {
            "provider_session_id": f"provider-{first_id}",
            "source_path": f"/sessions/{first_id}.jsonl",
            "ever_managed": True,
        }
        assert read["observed_at"].endswith("+00:00")
        batch = await client.call("session.read.batch.v2", {"session_ids": [first_id, second_id]})
        assert [item["catalog"]["session_id"] for item in batch["facts"]] == [first_id, second_id]
        active = await client.call(
            "session.active.list.v2",
            {"limit": 10, "days_back": 7, "observed_at": now.isoformat()},
        )
        assert active["session_ids"] == [first_id, second_id]
        # The cutover probe reads the same rows from one snapshot on the
        # control lane, so reconnecting clients that fill the interactive lane
        # cannot make a deployment wait (david010 probe 3.3 s, 2026-10-07).
        daemon._read_depth = daemon._read_max_depth
        with pytest.raises(CatalogRemoteError) as busy:
            # The lane stays full, so the client retries until its deadline: the test container widens the
            # default to 10 s, which this call spent waiting. Its own budget ends the retries sooner.
            await client.call(
                "session.active.list.v2",
                {"limit": 1, "days_back": 7, "observed_at": now.isoformat()},
                timeout_seconds=2.0,
            )
        assert busy.value.code == "resource_exhausted"
        consistency = await client.call("deployment.read_consistency.v2", {"observed_at": now.isoformat()})
        daemon._read_depth = 0
        ping = await client.call("ping.v2")
        assert consistency["active_session_ids"] == [first_id]
        assert consistency["queued_session_ids"] == []
        assert consistency["commit_seq"] == ping["commit_seq"]
        assert consistency["catalog_id"] == ping["catalog_id"]
        assert {key: consistency[key] for key in ("ready", "schema_version", "schema_generation")} == {
            key: ping[key] for key in ("ready", "schema_version", "schema_generation")
        }
        pending = await client.call("session.read.v2", {"session_id": pending_id})
        assert pending["found"] is True
        assert pending["facts"]["catalog"]["session_id"] == pending_id
        assert pending["facts"]["card"] is None
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_shadow_state_read_is_owner_scoped_and_commit_coherent(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "44444444-4444-4444-8444-444444444444"
    ownerless_session_id = "55555555-5555-4555-8555-555555555555"
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert(),
            [
                {
                    "id": 7,
                    "email": "owner@example.com",
                    "role": "ADMIN",
                    "provider": None,
                    "is_active": True,
                },
                {
                    "id": 8,
                    "email": "other@example.com",
                    "role": "USER",
                    "provider": None,
                    "is_active": True,
                },
            ],
        )
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        _seed_session(connection, session_id=ownerless_session_id, device_id="cinder", now=now)
        expected_commit_seq = _advance_commit_seq(connection, now)
        apply_state_from_facts(
            connection,
            [
                _reducer_fact(family="activity", session_id=session_id, now=now),
                _reducer_fact(family="control", session_id=session_id, now=now),
            ],
            received_at=now,
            commit_seq=expected_commit_seq,
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call(
            "session.shadow_state.read.v2",
            {"session_id": session_id, "owner_id": 7},
        )
        assert result["found"] is True
        assert result["commit_seq"] == str(expected_commit_seq)
        assert result["head_count"] == 2
        assert result["legacy_facts"]["catalog"]["session_id"] == session_id
        assert {head["family"] for head in result["heads"]} == {"activity", "control"}
        activity = next(head for head in result["heads"] if head["family"] == "activity")
        assert json.loads(activity["value_json"])["tool_name"] == "Shell"
        assert activity["updated_commit_seq"] == expected_commit_seq
        observed_at = datetime.fromisoformat(result["observed_at"])
        legacy = project_catalog_session_facts(result["legacy_facts"], observed_at=observed_at).session_state
        canonical = project_catalog_session_facts(
            result["legacy_facts"],
            observed_at=observed_at,
            canonical_heads=result["heads"],
            commit_seq=int(result["commit_seq"]),
        )
        shadow = project_shadow_session_state_facts(
            session_id=session_id,
            commit_seq=int(result["commit_seq"]),
            catalog_facts=result["legacy_facts"],
            heads=result["heads"],
            supported_operations={"send_input", "interrupt", "terminate", "resume"},
            now=observed_at,
        )
        comparison = compare_session_state_axes(
            legacy=legacy,
            shadow=shadow,
            legacy_commit_seq=int(result["commit_seq"]),
            shadow_commit_seq=shadow.commit_seq,
        )
        assert shadow.activity.state == "executing"
        assert shadow.control is not None and shadow.control.actions.send_input.state == "available"
        assert canonical.session_state.commit_seq == expected_commit_seq
        assert canonical.display_phase == canonical.runtime_display.phase_label
        assert canonical.session_state.presentation.primary is not None
        assert canonical.display_phase == canonical.session_state.presentation.primary.label
        assert canonical.runtime_version == expected_commit_seq
        assert comparison.status == "different"
        assert comparison.same_commit is True

        hidden = await client.call(
            "session.shadow_state.read.v2",
            {"session_id": session_id, "owner_id": 8},
        )
        assert hidden["found"] is False
        assert hidden["heads"] == []
        ownerless = await client.call(
            "session.shadow_state.read.v2",
            {"session_id": ownerless_session_id, "owner_id": 7},
        )
        assert ownerless["found"] is False
        batch = await client.call(
            "session.shadow_state.read.batch.v2",
            {"session_ids": [session_id, ownerless_session_id], "owner_id": 7},
        )
        assert batch["commit_seq"] == str(expected_commit_seq)
        assert [item["session_id"] for item in batch["sessions"]] == [session_id, ownerless_session_id]
        assert batch["sessions"][0]["found"] is True
        assert {head["family"] for head in batch["sessions"][0]["heads"]} == {"activity", "control"}
        assert batch["sessions"][1]["found"] is False
        assert batch["sessions"][1]["heads"] == []
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call(
                "session.shadow_state.read.v2",
                {"session_id": session_id, "owner_id": "7"},
            )
        assert exc_info.value.code == "invalid_request"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_canonical_timeline_is_owner_scoped_and_commit_coherent(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "66666666-6666-4666-8666-666666666666"
    ownerless_session_id = "77777777-7777-4777-8777-777777777777"
    connection_id = str(uuid4())
    lease_generation = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert().values(
                id=7,
                email="owner@example.com",
                role="ADMIN",
                provider=None,
                is_active=True,
            )
        )
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        _seed_session(connection, session_id=ownerless_session_id, device_id="cinder", now=now)
        connection.execute(
            LiveSessionConnection.__table__.update()
            .where(LiveSessionConnection.run_id == session_id)
            .values(
                control_plane="codex_bridge",
                adapter_connection_id=None,
                lease_generation=None,
            )
        )
    engine.dispose()

    activity = {
        "authority_class": "provider_runtime",
        "provider": "codex",
        "session_id": session_id,
        "run_id": session_id,
        "kind": "running",
        "raw_kind": "running",
        "tool_name": "Shell",
        "source": "provider_runtime",
        "observed_at": now.isoformat(),
        "valid_until": (now + timedelta(minutes=2)).isoformat(),
    }
    control = {
        "authority_class": "provider_control",
        "provider": "codex",
        "session_id": session_id,
        "run_id": session_id,
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "granted_operations": ["interrupt", "send_input"],
        "ownership": "managed",
        "state": "attached",
        "lease_ttl_ms": 120_000,
        "source": "provider_control",
        "observed_at": now.isoformat(),
    }
    evidence = {
        "schema_version": 3,
        "activity": [activity],
        "control": [control],
        "identities": [
            {
                "fact_family": "activity",
                "fact_index": 0,
                "subject_key": f"run:{session_id}",
                "source": "provider_runtime",
                "source_epoch": session_id,
                "source_seq": 1,
                "sequenced": True,
                "dedupe_key": hashlib.sha256(f"{session_id}:activity:1".encode()).hexdigest(),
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
    heartbeat = {
        "device_id": "cinder",
        "received_at": now.isoformat(),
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
        "sessions_digest": "canonical-session-state",
        "sessions_sequence": 1,
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        heartbeat_result = await client.call(
            "machine.heartbeat.apply.v2",
            {
                "heartbeat": heartbeat,
                "machine_evidence": evidence,
                "managed_leases": [],
                "managed_leases_present": False,
                "owner_id": 7,
            },
        )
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
                "owner_id": 7,
                "include_state_heads": True,
            },
        )
        detail = await client.call(
            "session.shadow_state.read.v2",
            {"session_id": session_id, "owner_id": 7},
        )
    finally:
        await client.close()
        await daemon.close()

    assert heartbeat_result["shadow_reducer"]["status"] == "applied"
    assert heartbeat_result["shadow_reducer"]["identity_binding"]["bound"] == 1
    assert result["commit_seq"] == heartbeat_result["commit_seq"]
    assert result["total"] == 1
    assert len(result["rows"]) == 1
    row = result["rows"][0]
    assert row["facts"]["catalog"]["session_id"] == session_id
    assert row["heads_truncated"] is False
    assert {head["family"] for head in row["heads"]} == {"activity", "control"}
    assert {head["updated_commit_seq"] for head in row["heads"]} == {int(heartbeat_result["commit_seq"])}
    projected = project_catalog_session_facts(
        row["facts"],
        observed_at=datetime.fromisoformat(result["observed_at"]),
        canonical_heads=row["heads"],
        commit_seq=int(result["commit_seq"]),
    )
    assert projected.session_state.activity.state == "executing"
    assert projected.session_state.activity.tool == "Shell"
    assert projected.session_state.control.ownership == "owned"
    assert projected.session_state.control.connection == "connected"
    assert projected.session_state.control.actions.send_input.state == "available"
    assert detail["commit_seq"] == result["commit_seq"]
    assert detail["legacy_facts"]["catalog"]["session_id"] == session_id
    assert {head["evidence_hash"] for head in detail["heads"]} == {head["evidence_hash"] for head in row["heads"]}


def test_shadow_state_read_bounds_combined_rpc_payload(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "66666666-6666-4666-8666-666666666666"
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert().values(
                id=7,
                email="owner@example.com",
                role="ADMIN",
                is_active=True,
            )
        )
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        facts = [
            ReducerFact(
                family="activity",
                subject_key=f"run:{session_id}",
                source=f"provider_runtime_{index}",
                source_epoch=session_id,
                source_seq=index,
                dedupe_key=f"{index:064x}",
                evidence_hash=f"{index:064x}",
                observed_at=now + timedelta(seconds=index),
                session_id=session_id,
                valid_until=now + timedelta(minutes=10),
                value={
                    "authority_class": "provider_runtime",
                    "provider": "codex",
                    "session_id": session_id,
                    "run_id": session_id,
                    "kind": "thinking",
                    "raw_kind": "thinking",
                    "source": f"provider_runtime_{index}",
                    "observed_at": (now + timedelta(seconds=index)).isoformat(),
                    "valid_until": (now + timedelta(minutes=10)).isoformat(),
                },
            )
            for index in range(257)
        ]
        apply_state_from_facts(connection, facts, received_at=now, commit_seq=257)

    result = CatalogStore(engine).read_shadow_session_state(session_id=session_id, owner_id=7)
    frame = encode_frame(CatalogRpcResponse(id="f" * 32, result=result))
    engine.dispose()

    assert result["found"] is True
    assert result["heads_truncated"] is False
    assert result["head_count"] <= 4
    assert len(frame) < HEADER_BYTES + MAX_PAYLOAD_BYTES


def test_shadow_state_reads_only_registry_matched_lifecycle_heads(daemon_paths):
    # A coordinating session leaves delegation_lifecycle edges for subagents it
    # started. Keeping bounded edges on live_session_state and synthesizing only
    # edges matching the active registry keeps reads small and never truncates.
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "77777777-7777-4777-8777-777777777777"
    run_id = session_id

    def fact(family: str, subject_key: str, value: dict, seq: int) -> ReducerFact:
        obs = now + timedelta(seconds=seq)
        payload = {"run_id": run_id, "session_id": session_id, "observed_at": obs.isoformat(), **value}
        encoded = json.dumps(payload, sort_keys=True, separators=(",", ":"))
        return ReducerFact(
            family=family,
            subject_key=subject_key,
            source="claude_hook",
            source_epoch=run_id,
            source_seq=None,
            dedupe_key=f"{seq:064x}",
            evidence_hash=hashlib.sha256(encoded.encode()).hexdigest(),
            observed_at=obs,
            session_id=session_id,
            valid_until=now + timedelta(minutes=30),
            value=payload,
            value_json=encoded,
        )

    registry = {
        "run_id": run_id,
        "items": [
            {"id": "monitor-1", "kind": "monitor", "status": "running"},
            {"id": "agent-kept", "kind": "subagent", "status": "running"},
            {"id": "agent-by-tool", "kind": "subagent", "status": "running", "parent_tool_call_id": "toolu-kept"},
        ],
    }
    facts = [fact("delegation", f"run:{run_id}", registry, 1)]
    facts += [
        fact("delegation_lifecycle", f"run:{run_id}:agent:agent-{index}", {"item": {"id": f"agent-{index}"}}, 10 + index)
        for index in range(300)
    ]
    facts.append(fact("delegation_lifecycle", f"run:{run_id}:agent:agent-kept", {"item": {"id": "agent-kept"}}, 500))
    facts.append(
        fact(
            "delegation_lifecycle",
            f"run:{run_id}:agent:agent-native",
            {"item": {"id": "agent-native", "parent_tool_call_id": "toolu-kept"}},
            501,
        )
    )
    with engine.begin() as connection:
        connection.execute(LiveUser.__table__.insert().values(id=7, email="owner@example.com", role="ADMIN", is_active=True))
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        apply_state_from_facts(connection, facts, received_at=now, commit_seq=501)

    store = CatalogStore(engine)
    single = store.read_shadow_session_state(session_id=session_id, owner_id=7)
    many = store.read_shadow_sessions_state(session_ids=[session_id], owner_id=7)["sessions"][0]
    listed = store.list_session_timeline(
        project=None,
        provider=None,
        environment=None,
        include_test=True,
        hide_autonomous=False,
        include_automation=True,
        device_id=None,
        days_back=7,
        limit=20,
        offset=0,
        owner_id=7,
        include_state_heads=True,
    )
    engine.dispose()

    [row] = [row for row in listed["rows"] if row["facts"]["catalog"]["session_id"] == session_id]
    assert row["heads_truncated"] is False
    assert {h["subject_key"] for h in row["heads"] if h["family"] == "delegation_lifecycle"} == {
        f"run:{run_id}:agent:agent-native",
        f"run:{run_id}:agent:agent-kept",
    }
    for result in (single, many):
        assert result["heads_truncated"] is False
        lifecycle = {h["subject_key"] for h in result["heads"] if h["family"] == "delegation_lifecycle"}
        assert lifecycle == {f"run:{run_id}:agent:agent-native", f"run:{run_id}:agent:agent-kept"}
        assert result["head_count"] == 3


def test_shadow_state_scopes_activity_and_delegation_heads_to_latest_run(daemon_paths):
    # A long-running Console session creates a new run_id per turn and writes
    # up to four activity/delegation heads per run. After ~64 turns, historical
    # runs exceed the 256-head bound. Scoping activity/delegation reads to
    # latest_run keeps the live run's delegation and activity intact.
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "88888888-8888-4888-8888-888888888888"
    latest_run_id = session_id

    def make_head(family: str, run_id: str, source: str, value: dict, seq: int) -> ReducerFact:
        valid_until = now + timedelta(minutes=30)
        payload = {"valid_until": valid_until.isoformat(), **value}
        encoded = json.dumps(payload, sort_keys=True, separators=(",", ":"))
        return ReducerFact(
            family=family,
            subject_key=f"run:{run_id}",
            source=source,
            source_epoch=run_id,
            source_seq=None,
            dedupe_key=f"{seq:064x}",
            evidence_hash=hashlib.sha256(encoded.encode()).hexdigest(),
            observed_at=now,
            session_id=session_id,
            valid_until=valid_until,
            value=payload,
            value_json=encoded,
        )

    rows: list[dict] = []
    seq = 1
    for index in range(140):
        old_run = f"old-run-{index}"
        rows.append(
            make_head(
                "activity",
                old_run,
                "claude_hook",
                {
                    "authority_class": "provider_runtime",
                    "kind": "idle",
                    "observed_at": now.isoformat(),
                    "provider": "claude",
                    "run_id": old_run,
                    "session_id": session_id,
                    "source": "claude_hook",
                },
                seq,
            )
        )
        seq += 1
        rows.append(
            make_head(
                "delegation",
                old_run,
                "claude_console",
                {
                    "authority_class": "provider_runtime",
                    "count": 0,
                    "items": [],
                    "kinds": {},
                    "observed_at": now.isoformat(),
                    "provider": "claude",
                    "run_id": old_run,
                    "session_id": session_id,
                    "source": "claude_console",
                },
                seq,
            )
        )
        seq += 1

    rows.append(
        make_head(
            "activity",
            latest_run_id,
            "claude_hook",
            {
                "authority_class": "provider_runtime",
                "kind": "idle",
                "observed_at": now.isoformat(),
                "provider": "claude",
                "run_id": latest_run_id,
                "session_id": session_id,
                "source": "claude_hook",
            },
            seq,
        )
    )
    seq += 1
    rows.append(
        make_head(
            "delegation",
            latest_run_id,
            "claude_console",
            {
                "authority_class": "provider_runtime",
                "count": 2,
                "items": [
                    {"id": "agent-a", "kind": "subagent", "status": "running", "description": "Deploy UX"},
                    {"id": "agent-b", "kind": "subagent", "status": "running", "description": "Search restarts"},
                ],
                "kinds": {"subagent": 2},
                "observed_at": now.isoformat(),
                "provider": "claude",
                "run_id": latest_run_id,
                "session_id": session_id,
                "source": "claude_console",
            },
            seq,
        )
    )

    with engine.begin() as connection:
        connection.execute(LiveUser.__table__.insert().values(id=7, email="owner@example.com", role="ADMIN", is_active=True))
        _seed_session(connection, session_id=session_id, device_id="cube-ws", now=now, owner_id="7", origin_kind="console")
        apply_state_from_facts(connection, rows, received_at=now, commit_seq=seq)

    store = CatalogStore(engine)
    single = store.read_shadow_session_state(session_id=session_id, owner_id=7)
    many = store.read_shadow_sessions_state(session_ids=[session_id], owner_id=7)["sessions"][0]
    listed = store.list_session_timeline(
        project=None,
        provider=None,
        environment=None,
        include_test=True,
        hide_autonomous=False,
        include_automation=True,
        device_id=None,
        days_back=7,
        limit=20,
        offset=0,
        owner_id=7,
        include_state_heads=True,
    )
    engine.dispose()

    [row] = [row for row in listed["rows"] if row["facts"]["catalog"]["session_id"] == session_id]
    for result in (single, many, row):
        assert result["heads_truncated"] is False
        assert len(result["heads"]) == 2
        assert {h["subject_key"] for h in result["heads"]} == {f"run:{latest_run_id}"}

    projected = project_catalog_session_facts(
        row["facts"],
        observed_at=datetime.fromisoformat(listed["observed_at"]),
        canonical_heads=row["heads"],
        commit_seq=int(listed["commit_seq"]),
    )
    assert projected.session_state.delegation.state == "pending"
    assert projected.session_state.delegation.count == 2
    assert projected.session_state.delegation.kinds == {"subagent": 2}


@pytest.mark.asyncio
async def test_shadow_state_health_summarizes_bounded_recent_outcomes(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = "77777777-7777-4777-8777-777777777777"
    monkeypatch.setenv("LONGHOUSE_SHADOW_REDUCER_INGEST_ENABLED", "1")
    monkeypatch.setenv("LONGHOUSE_SHADOW_PARITY_ENABLED", "true")
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert(),
            [
                {
                    "id": 7,
                    "email": "owner@example.com",
                    "role": "ADMIN",
                    "provider": None,
                    "is_active": True,
                },
                {
                    "id": 8,
                    "email": "service@example.com",
                    "role": "USER",
                    "provider": "service",
                    "is_active": True,
                },
            ],
        )
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id=str(uuid4()),
                owner_id=7,
                device_id="cinder",
                token_hash="d" * 64,
                created_at=now,
            )
        )
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now, owner_id="7")
        seq = _advance_commit_seq(connection, now)
        apply_state_from_facts(
            connection,
            [
                _reducer_fact(family="activity", session_id=session_id, now=now),
                _reducer_fact(family="control", session_id=session_id, now=now),
            ],
            received_at=now,
            commit_seq=seq,
        )
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id="88888888-8888-4888-8888-888888888888",
                owner_id="8",
                provider="codex",
                device_id="service-device",
                state="attached",
                last_seen_at=now,
                updated_at=now,
            )
        )
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id="88888888-8888-4888-8888-888888888888",
                updated_commit_seq=1,
                updated_at=now.replace(tzinfo=None),
                activity_run_id="service-run",
                activity_kind="idle",
                activity_observed_at=now.replace(tzinfo=None),
                activity_received_at=now.replace(tzinfo=None),
                activity_valid_until=(now + timedelta(minutes=2)).replace(tzinfo=None),
                delegation_count=0,
            )
        )
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [
                {
                    "device_id": "cinder",
                    "received_at": now,
                    "catalog_result_json": json.dumps(
                        {
                            "shadow_reducer": {
                                "status": "applied",
                                "changed_heads": 2,
                                "duplicates": 1,
                                "stale": 0,
                                "conflicts": 0,
                                "identity_binding": {
                                    "bound": 1,
                                    "matched": 2,
                                    "unbound": 0,
                                    "mismatched": 0,
                                },
                            },
                            "shadow_parity": {
                                "status": "compared",
                                "deltas": 1,
                                "missing_heads": 0,
                            },
                        }
                    ),
                },
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(seconds=1),
                    "catalog_result_json": json.dumps(
                        {
                            "shadow_reducer": {"status": "failed"},
                            "shadow_parity": {"status": "failed"},
                        }
                    ),
                },
                {
                    "device_id": "cinder",
                    "received_at": now - timedelta(seconds=2),
                    "catalog_result_json": json.dumps(
                        {
                            "shadow_reducer": {"status": "applied", "changed_heads": True},
                            "shadow_parity": {"status": "compared"},
                        }
                    ),
                },
                {
                    "device_id": "service-device",
                    "received_at": now,
                    "catalog_result_json": json.dumps(
                        {
                            "shadow_reducer": {"status": "applied", "changed_heads": 99},
                            "shadow_parity": {"status": "compared", "deltas": 99},
                        }
                    ),
                },
            ],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("session.shadow_state.health.v2", {"owner_id": 7})
        assert result["found"] is True
        assert result["ingest_enabled"] is True and result["parity_enabled"] is False
        assert result["storage"]["head_counts"] == {"activity": 1, "control": 1}
        assert result["storage"]["head_capacity_per_family"] == 2_048
        assert result["recent_batches"]["sample_size"] == 3
        assert result["recent_batches"]["sample_limit"] == 100
        assert result["recent_batches"]["window_seconds"] == 900
        assert result["recent_batches"]["truncated"] is False
        assert result["recent_batches"]["oldest_received_at"] is not None
        assert result["recent_batches"]["malformed_results"] == 1
        assert result["recent_batches"]["reducer_status_counts"] == {"applied": 1, "failed": 1}
        assert result["recent_batches"]["parity_status_counts"] == {"compared": 1, "failed": 1}
        assert result["recent_batches"]["identity_binding"] == {
            "bound": 1,
            "matched": 2,
            "unbound": 0,
            "mismatched": 0,
        }
        assert result["recent_batches"]["changed_heads"] == 2
        assert result["recent_batches"]["duplicates"] == 1
        assert result["recent_batches"]["parity_deltas"] == 1
        assert (await client.call("session.shadow_state.health.v2", {"owner_id": 8}))["found"] is False
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_session_read_validation_and_prefix_missing_ambiguous_found(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    first_id = "aaaaaaaa-1111-4111-8111-111111111111"
    second_id = "aaaaaaaa-2222-4222-8222-222222222222"
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert(),
            [
                {
                    "email": "david010@example.com",
                    "display_name": " David Rose ",
                    "is_active": True,
                },
                {
                    "email": "other@example.com",
                    "display_name": "Other User",
                    "is_active": True,
                },
            ],
        )
        # Only the first session carries a durable owner binding.
        _seed_session(connection, session_id=first_id, device_id="cinder", now=now, owner_id="1")
        _seed_session(connection, session_id=second_id, device_id="cinder", now=now)
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        missing_prefix = await client.call("session.prefix.resolve.v2", {"prefix": "bbbb", "owner_id": 1})
        assert missing_prefix["status"] == "missing"
        assert missing_prefix["session"] is None and missing_prefix["owner"] is None
        ambiguous = await client.call("session.prefix.resolve.v2", {"prefix": "aaaaaaaa", "owner_id": 1})
        assert ambiguous["status"] == "unique" and ambiguous["session_id"] == first_id
        found = await client.call("session.prefix.resolve.v2", {"prefix": "aaaaaaaa-1111", "owner_id": 1})
        assert found["status"] == "unique" and found["session_id"] == first_id
        assert found["session"] == {
            "session_id": first_id,
            "provider": "codex",
            "device_name": "Cinder",
            "started_at": (now - timedelta(hours=2)).isoformat(),
            "ended_at": None,
        }
        assert found["owner"] == {"display_name": "David Rose", "email_local": "david010"}
        # An unbound session has no owner to preview: the first row in the users
        # table is not an owner of anything.
        unbound = await client.call("session.prefix.resolve.v2", {"prefix": "aaaaaaaa-2222", "owner_id": 1})
        assert unbound["status"] == "missing" and unbound["owner"] is None
        assert set(found["session"]) == {"session_id", "provider", "device_name", "started_at", "ended_at"}
        resolved_alias = await client.call(
            "session.alias.resolve.v2",
            {"provider_session_id": f"provider-{first_id}", "owner_id": 1},
        )
        assert resolved_alias["found"] is True and resolved_alias["session_id"] == first_id
        unknown_alias = await client.call(
            "session.alias.resolve.v2",
            {"provider_session_id": "provider-unknown", "owner_id": 1},
        )
        assert unknown_alias["found"] is False and unknown_alias["session_id"] is None
        with pytest.raises(CatalogRemoteError) as alias_exc_info:
            await client.call("session.alias.resolve.v2", {"provider_session_id": "", "owner_id": 1})
        assert alias_exc_info.value.code == "invalid_request"
        missing = await client.call("session.read.v2", {"session_id": str(uuid4())})
        assert missing["found"] is False and missing["facts"] is None
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("session.read.v2", {"session_id": "not-a-uuid"})
        assert exc_info.value.code == "invalid_request"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_enrollment_excludes_revoked_and_workspaces_are_owner_device_scoped(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert(),
            [
                {
                    "id": str(uuid4()),
                    "owner_id": 7,
                    "device_id": "cinder",
                    "token_hash": "a" * 64,
                    "created_at": now,
                    "revoked_at": None,
                },
                {
                    "id": str(uuid4()),
                    "owner_id": 7,
                    "device_id": "old",
                    "token_hash": "b" * 64,
                    "created_at": now,
                    "revoked_at": now,
                },
                {
                    "id": str(uuid4()),
                    "owner_id": 8,
                    "device_id": "private",
                    "token_hash": "c" * 64,
                    "created_at": now,
                    "revoked_at": None,
                },
                {
                    # A service credential: it calls the API but never runs a
                    # Machine Agent, so it is not a machine.
                    "id": str(uuid4()),
                    "owner_id": 7,
                    "device_id": "pepper",
                    "token_hash": "d" * 64,
                    "created_at": now,
                    "revoked_at": None,
                },
            ],
        )
        connection.execute(
            LiveHeartbeatStamp.__table__.insert(),
            [{"device_id": device_id, "received_at": now, "raw_json": "{}"} for device_id in ("cinder", "old", "private")],
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            launch_actor="human_shell",
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now - timedelta(hours=1),
            launch_actor="human_ui",
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            cwd="/Users/david/.longhouse/canaries/provider-live/cursor/product-e2e/workspace",
            launch_actor="human_shell",
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            cwd="/Users/david/git/hidden",
            launch_actor="human_shell",
            hidden_from_default_timeline=1,
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            cwd="/Users/david/git/user-hidden",
            launch_actor="human_shell",
            user_hidden_from_timeline=1,
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            cwd="/Users/david/git/sidechain",
            launch_actor="human_shell",
            branch_kind="subagent",
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="cinder",
            now=now,
            cwd="/Users/david/git/untyped",
        )
        _seed_session(
            connection,
            session_id=str(uuid4()),
            device_id="private",
            now=now,
            project="secret",
            launch_actor="human_shell",
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        enrollments = await client.call("machine.enrollment.list.v2", {"owner_id": 7, "include_tokenless": False})
        assert [row["device_id"] for row in enrollments["enrollments"]] == ["cinder"]
        # Auth disabled: one owner and no device tokens, so every reporting machine is listed
        # (a credential that never heartbeats still is not a machine).
        tokenless = await client.call("machine.enrollment.list.v2", {"owner_id": 7, "include_tokenless": True})
        assert [row["device_id"] for row in tokenless["enrollments"]] == ["cinder", "old", "private"]
        heartbeats = await client.call(
            "machine.health.list.v2",
            {"owner_id": 7, "device_id": None, "recent_after": None, "limit": 100, "include_tokenless": True},
        )
        assert sorted(row["device_id"] for row in heartbeats["heartbeats"]) == ["cinder", "old", "private"]
        one = await client.call(
            "machine.health.list.v2",
            {"owner_id": 7, "device_id": "old", "recent_after": None, "limit": 100, "include_tokenless": True},
        )
        assert [row["device_id"] for row in one["heartbeats"]] == ["old"]
        owned = await client.call(
            "machine.health.list.v2",
            {"owner_id": 7, "device_id": None, "recent_after": None, "limit": 100, "include_tokenless": False},
        )
        assert [row["device_id"] for row in owned["heartbeats"]] == ["cinder"]
        workspaces = await client.call(
            "machine.workspace.list.v2",
            {"owner_id": 7, "device_id": "cinder", "limit": 12, "days_back": 45},
        )
        # `untyped` is a session with no launch actor -- what every session
        # Longhouse ingested rather than launched looks like, because the human
        # stamp comes only from our own wrapper watching a TTY. It is now
        # suggestable on the strength of being a tracked checkout, which is
        # what makes the picker non-empty for someone who has just installed.
        # Every other exclusion in this fixture still holds: the canary
        # workspace, the system-hidden session, the subagent sidechain, and the
        # other device's session are all still absent.
        assert [row["path"] for row in workspaces["workspaces"]] == [
            "/Users/david/git/zerg",
            "/Users/david/git/untyped",
            "/Users/david/git/user-hidden",
        ]
        assert workspaces["workspaces"][0]["label"] == "~/git/zerg"
        assert workspaces["workspaces"][0]["session_count"] == 2
        assert (
            await client.call(
                "machine.workspace.list.v2",
                {"owner_id": 7, "device_id": "private", "limit": 12, "days_back": 45},
            )
        )["workspaces"] == []
        assert (
            await client.call(
                "machine.workspace.list.v2",
                {"owner_id": 7, "device_id": "old", "limit": 12, "days_back": 45},
            )
        )["workspaces"] == []
    finally:
        await client.close()
        await daemon.close()


def test_catalog_workspace_scan_crosses_noisy_raw_page_for_human_evidence(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id=str(uuid4()),
                owner_id=7,
                device_id="cinder",
                token_hash="a" * 64,
                created_at=now,
                revoked_at=None,
            )
        )
        connection.execute(
            LiveSessionCatalog.__table__.insert(),
            [
                {
                    "session_id": str(uuid4()),
                    "provider": "canary",
                    "environment": "prod",
                    "project": "canary",
                    "device_id": "cinder",
                    "cwd": f"/tmp/provider-factory-{index}/workspace",
                    "started_at": now,
                    "last_activity_at": now,
                    "launch_actor": "human_shell",
                }
                for index in range(WORKSPACE_CANDIDATE_PAGE_SIZE + 1)
            ],
        )
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=str(uuid4()),
                provider="codex",
                environment="prod",
                project="human",
                device_id="cinder",
                cwd="/Users/david/git/human",
                git_repo="https://github.com/example/human.git",
                git_branch="main",
                started_at=now - timedelta(days=1, hours=1),
                last_activity_at=now - timedelta(days=1),
                launch_actor="human_shell",
            )
        )

    result = CatalogStore(engine).list_machine_workspaces(
        owner_id=7,
        device_id="cinder",
        limit=12,
        days_back=45,
    )
    engine.dispose()

    assert [entry["path"] for entry in result["workspaces"]] == ["/Users/david/git/human"]
    assert result["limit_exceeded"] is False


@pytest.mark.timeout(30)
def test_maximum_timeline_page_fits_one_protocol_frame(daemon_paths):
    # This intentionally serializes a near-protocol-limit payload. Keep its
    # CPU/frame-size boundary independent from the suite's 10s latency guard.
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    # Every response field truncates at <=8 KiB; exceed that largest bound
    # without making SQLite write and re-read tens of megabytes of fixture data.
    oversized = "🚀" * 2_049
    session_id = "ffffffff-1111-4111-8111-ffffffffffff"
    with engine.begin() as connection:
        _seed_session(connection, session_id=session_id, device_id="cinder", now=now)
        connection.execute(
            LiveSessionCatalog.__table__.update()
            .where(LiveSessionCatalog.session_id == session_id)
            .values(
                cwd=oversized,
                git_repo=oversized,
                summary=oversized,
                first_user_message_preview=oversized,
            )
        )
        connection.execute(
            LiveTimelineCard.__table__.update()
            .where(LiveTimelineCard.session_id == session_id)
            .values(cwd=oversized, first_user_message_preview=oversized)
        )
        connection.execute(
            LiveRuntimeState.__table__.update()
            .where(LiveRuntimeState.runtime_key == f"codex:{session_id}")
            .values(
                pending_interaction_id=oversized,
                pending_interaction_kind="structured_question",
                pending_interaction_projection_json={
                    "id": oversized,
                    "request_key": oversized,
                    "summary": oversized,
                    "questions": [
                        {
                            "id": oversized,
                            "header": oversized,
                            "question": oversized,
                            "options": [{"label": oversized, "description": oversized, "value": oversized} for _ in range(5)],
                        }
                        for _ in range(4)
                    ],
                },
            )
        )
        connection.execute(
            LiveLaunchReadiness.__table__.update().where(LiveLaunchReadiness.session_id == session_id).values(error_message=oversized)
        )
        connection.execute(
            LiveSessionLivePreview.__table__.update()
            .where(LiveSessionLivePreview.session_id == session_id)
            .values(preview_text=oversized, provisional_cursor=oversized)
        )
        thread_id = connection.execute(
            LiveSessionCatalog.__table__.select()
            .with_only_columns(LiveSessionCatalog.primary_thread_id)
            .where(LiveSessionCatalog.session_id == session_id)
        ).scalar_one()
        run_id = connection.execute(
            LiveSessionRun.__table__.select().with_only_columns(LiveSessionRun.id).where(LiveSessionRun.thread_id == thread_id)
        ).scalar_one()
        for connection_index in range(7):
            connection.execute(
                LiveSessionConnection.__table__.insert().values(
                    run_id=run_id,
                    control_plane=f"plane-{connection_index}-{oversized}",
                    acquisition_kind="spawned_control",
                    state="attached",
                    device_id=oversized,
                    can_send_input=1,
                    can_interrupt=1,
                    can_terminate=1,
                    can_tail_output=1,
                    can_resume=1,
                    acquired_at=now,
                    last_health_at=now,
                )
            )

    result = CatalogStore(engine).list_session_timeline(
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=False,
        include_automation=True,
        device_id=None,
        days_back=90,
        limit=100,
        offset=0,
    )
    detail = CatalogStore(engine).read_session(session_id=session_id)
    result["rows"] *= 100
    result["total"] = 100
    response = CatalogRpcResponse(id="0" * 32, result=result)
    payload_bytes = len(json.dumps(response.to_wire(), ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode("utf-8"))
    batch_response = CatalogRpcResponse(
        id="1" * 32,
        result={
            "commit_seq": detail["commit_seq"],
            "observed_at": detail["observed_at"],
            "facts": [detail["facts"]] * 20,
        },
    )
    batch_payload_bytes = len(
        json.dumps(batch_response.to_wire(), ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode("utf-8")
    )
    row_sizes = {
        key: len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
        for key, value in result["rows"][0]["facts"].items()
    }
    assert payload_bytes < MAX_PAYLOAD_BYTES, (payload_bytes, row_sizes)
    assert batch_payload_bytes < MAX_PAYLOAD_BYTES, batch_payload_bytes
    frame = encode_frame(response)
    engine.dispose()

    assert len(result["rows"]) == 100
    assert len(result["rows"][0]["facts"]["runtime"]["pending_interaction_projection_json"]["questions"]) == 3
    assert len(detail["facts"]["runtime"]["pending_interaction_projection_json"]["questions"]) == 3
    assert len(frame) - HEADER_BYTES < MAX_PAYLOAD_BYTES


@pytest.mark.asyncio
async def test_nested_subagent_bfs_and_child_token_duration_enrichment(daemon_paths, monkeypatch):
    """Nested spawnDepth >= 2 subagents enrich tokens/duration/live_status while plain non-worker forks stay excluded."""
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id = str(uuid4())
    child_id = str(uuid4())
    grandchild_id = str(uuid4())
    fork_id = str(uuid4())

    def _session_row(
        sid: str,
        *,
        native_id: str,
        is_subagent: int,
        parent_sid: str | None = None,
        parent_tool_call_id: str | None = None,
    ) -> dict:
        return {
            "session_id": sid,
            "tenant_id": "default",
            "owner_id": "42",
            "provider": "claude",
            "provider_session_id": native_id,
            "environment": "prod",
            "machine_id": "cinder",
            "started_at": now,
            "last_activity_at": now,
            "raw_state": "durable",
            "render_state": "ready",
            "media_state": "complete",
            "is_subagent": is_subagent,
            "subagent_parent_session_id": parent_sid,
            "subagent_parent_tool_call_id": parent_tool_call_id,
            "commit_seq": 1,
            "created_at": now,
            "updated_at": now,
        }

    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert(),
            [
                _session_row(parent_id, native_id="native-parent", is_subagent=0),
                _session_row(child_id, native_id="agent-c1", is_subagent=1, parent_sid=parent_id, parent_tool_call_id="tc-c1"),
                _session_row(grandchild_id, native_id="agent-gc2", is_subagent=1, parent_sid=child_id, parent_tool_call_id="tc-gc2"),
                _session_row(fork_id, native_id="native-fork", is_subagent=0, parent_sid=parent_id),
            ],
        )
        connection.execute(
            SessionProviderFact.__table__.insert(),
            [
                {
                    "session_id": child_id,
                    "kind": "delegation.metadata",
                    "at": now,
                    "source_epoch": "e1",
                    "source_position": 0,
                    "payload_json": json.dumps(
                        {
                            "metadata": {
                                "agent_type": "Explore",
                                "description": "Inspect backend tree",
                                "spawn_depth": 1,
                                "finished": False,
                            }
                        }
                    ),
                    "commit_seq": 1,
                    "created_at": now,
                },
                {
                    "session_id": child_id,
                    "kind": "step.usage",
                    "at": now,
                    "source_epoch": "e1",
                    "source_position": 1,
                    "payload_json": json.dumps(
                        {
                            "model": "claude-opus-5-5",
                            "input_tokens": 500,
                            "cache_read_input_tokens": 20_000,
                            "output_tokens": 350,
                        }
                    ),
                    "commit_seq": 1,
                    "created_at": now,
                },
                {
                    "session_id": child_id,
                    "kind": "turn.duration",
                    "at": now + timedelta(seconds=1),
                    "source_epoch": "e1",
                    "source_position": 2,
                    "payload_json": json.dumps({"duration_ms": 12_500}),
                    "commit_seq": 1,
                    "created_at": now,
                },
                {
                    "session_id": grandchild_id,
                    "kind": "delegation.metadata",
                    "at": now + timedelta(seconds=2),
                    "source_epoch": "e2",
                    "source_position": 0,
                    "payload_json": json.dumps(
                        {
                            "metadata": {
                                "agent_type": "general-purpose",
                                "description": "Deep audit",
                                "parent_agent_id": "agent-c1",
                                "spawn_depth": 2,
                                "finished": True,
                            }
                        }
                    ),
                    "commit_seq": 1,
                    "created_at": now,
                },
                {
                    "session_id": grandchild_id,
                    "kind": "step.usage",
                    "at": now + timedelta(seconds=3),
                    "source_epoch": "e2",
                    "source_position": 1,
                    "payload_json": json.dumps({"model": "claude-sonnet-4-6", "context_tokens": 8000, "output_tokens": 420}),
                    "commit_seq": 1,
                    "created_at": now,
                },
                {
                    "session_id": grandchild_id,
                    "kind": "turn.duration",
                    "at": now + timedelta(seconds=4),
                    "source_epoch": "e2",
                    "source_position": 2,
                    "payload_json": json.dumps({"duration_ms": 4_200}),
                    "commit_seq": 1,
                    "created_at": now,
                },
            ],
        )
        obs_naive = now.astimezone(UTC).replace(tzinfo=None)
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id=child_id,
                updated_commit_seq=1,
                updated_at=obs_naive,
                activity_run_id="e1",
                activity_kind="thinking",
                activity_raw_kind="thinking",
                activity_source="native_hook",
                activity_observed_at=obs_naive,
                activity_received_at=obs_naive,
                activity_valid_until=obs_naive + timedelta(hours=1),
                activity_sources_json=json.dumps({"native_hook": {"kind": "thinking", "observed_at": now.isoformat()}}),
                delegation_count=0,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    monkeypatch.setattr(agents_sessions, "get_catalogd_client", lambda: client)
    try:
        served = await agents_sessions.list_session_subagents(
            session_id=UUID(parent_id),
            _auth=None,
            _single=None,
            owner_id=42,
        )
        children = {str(item.session_id): item for item in served.children}
    finally:
        await client.close()
        await daemon.close()

    assert set(children) == {child_id, grandchild_id}
    assert fork_id not in children

    c1 = children[child_id]
    assert str(c1.parent_session_id) == parent_id
    assert c1.agent_type == "Explore"
    assert c1.description == "Inspect backend tree"
    assert c1.spawn_depth == 1
    assert c1.live_status == "running"
    assert c1.context_tokens == 20_500
    assert c1.output_tokens == 350
    assert c1.total_tokens == 20_850
    assert c1.context_window == 1_000_000
    assert c1.duration_ms == 12_500
    assert c1.finished is False

    gc2 = children[grandchild_id]
    assert str(gc2.parent_session_id) == child_id
    assert gc2.parent_agent_id == "agent-c1"
    assert gc2.agent_type == "general-purpose"
    assert gc2.description == "Deep audit"
    assert gc2.spawn_depth == 2
    assert gc2.context_tokens == 8000
    assert gc2.output_tokens == 420
    assert gc2.total_tokens == 8420
    assert gc2.context_window == 1_000_000
    assert gc2.duration_ms == 4200
    assert gc2.finished is True


@pytest.mark.asyncio
async def test_an_unfinished_worker_without_live_signals_runs_only_while_its_transcript_moves(daemon_paths, monkeypatch):
    """An Antigravity worker has no runtime signal of its own: its transcript says unfinished,
    and that reads as running while the transcript is recent, never once it has gone stale."""
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id, working_id, stale_id, done_id = (str(uuid4()) for _ in range(4))

    def _row(sid: str, *, is_subagent: int, last_activity_at: datetime, tool_call: str | None = None) -> dict:
        return {
            "session_id": sid,
            "tenant_id": "default",
            "owner_id": "42",
            "provider": "antigravity",
            "provider_session_id": sid,
            "environment": "prod",
            "machine_id": "cube-ws",
            "started_at": now - timedelta(hours=2),
            "last_activity_at": last_activity_at,
            "ended_at": last_activity_at,
            "raw_state": "durable",
            "render_state": "ready",
            "media_state": "complete",
            "is_subagent": is_subagent,
            "subagent_parent_session_id": parent_id if is_subagent else None,
            "subagent_parent_tool_call_id": tool_call,
            "commit_seq": 1,
            "created_at": now,
            "updated_at": now,
        }

    def _metadata(sid: str, finished: bool) -> dict:
        return {
            "session_id": sid,
            "kind": "delegation.metadata",
            "at": now,
            "source_epoch": "e1",
            "source_position": 0,
            "payload_json": json.dumps({"provider_session_id": sid, "metadata": {"description": "Doc auditor", "finished": finished}}),
            "commit_seq": 1,
            "created_at": now,
        }

    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert(),
            [
                _row(parent_id, is_subagent=0, last_activity_at=now),
                _row(working_id, is_subagent=1, last_activity_at=now - timedelta(seconds=20), tool_call="antigravity-6208-0"),
                _row(stale_id, is_subagent=1, last_activity_at=now - timedelta(hours=1), tool_call="antigravity-6208-1"),
                _row(done_id, is_subagent=1, last_activity_at=now - timedelta(seconds=5), tool_call="antigravity-6208-2"),
            ],
        )
        connection.execute(
            SessionProviderFact.__table__.insert(),
            [_metadata(working_id, False), _metadata(stale_id, False), _metadata(done_id, True)],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    monkeypatch.setattr(agents_sessions, "get_catalogd_client", lambda: client)
    try:
        served = await agents_sessions.list_session_subagents(
            session_id=UUID(parent_id),
            _auth=None,
            _single=None,
            owner_id=42,
        )
        children = {str(item.session_id): item for item in served.children}
    finally:
        await client.close()
        await daemon.close()

    assert children[working_id].live_status == "running"
    assert children[working_id].finished is False
    assert children[stale_id].live_status is None
    assert children[done_id].live_status is None
    assert children[done_id].finished is True


@pytest.mark.asyncio
async def test_timeline_subagent_read_gets_the_session_detail_deadline(monkeypatch):
    """A 1 s default deadline ran out behind a busy read lane and 503'd."""
    from zerg.routers import timeline

    seen: dict = {}

    class _Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            seen["timeout_seconds"] = timeout_seconds
            return {"found": True, "children": [], "child_references": []}

    monkeypatch.setattr(timeline, "get_catalogd_client", lambda: _Catalog())
    await timeline.get_timeline_session_subagents(session_id=uuid4(), current_user=SimpleNamespace(id=42))
    assert seen["timeout_seconds"] == 4.25
