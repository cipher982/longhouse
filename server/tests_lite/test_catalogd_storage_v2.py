from __future__ import annotations

import asyncio
import hashlib
import json
import threading
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy import text
from sqlalchemy.orm import Session

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import CatalogBase
from zerg.catalogd.models import RawObject as LiveRawObject
from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import SourceEpoch as LiveSourceEpoch
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import SEMANTIC_PROJECTOR_ID
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store import storage_projectors_for_provider
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import envelope_id
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import aggregate_render_object

TEST_CATALOG_RPC_TIMEOUT_SECONDS = 15.0


def _catalog_client(socket_path: Path) -> CatalogClient:
    """Direct-daemon assertions must not inherit the production 1 s RPC budget."""
    return CatalogClient(socket_path, default_timeout_seconds=TEST_CATALOG_RPC_TIMEOUT_SECONDS)


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-storage-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _repair_projector_ledger(engine) -> dict[str, int]:
    store = CatalogStore(engine)
    return store.ensure_known_projector_states(store.scan_projector_repairs())


def _epoch_params(
    *,
    epoch: UUID,
    opened_at: datetime,
    predecessor: UUID | None = None,
    provider: str = "codex",
) -> dict:
    return {
        "tenant_id": "tenant-a",
        "machine_id": "cinder",
        "provider": provider,
        "opaque_source_id": "history.jsonl",
        "source_epoch": str(epoch),
        "range_kind": "byte_offset",
        "predecessor_source_epoch": str(predecessor) if predecessor is not None else None,
        "opened_at": opened_at.isoformat(),
    }


def _raw_params(
    *,
    epoch: UUID,
    session_id: UUID,
    start: int,
    end: int,
    records: tuple[bytes, ...],
    sealed_at: datetime,
    predecessor: UUID | None = None,
    opaque_source_id: str = "history.jsonl",
    machine_id: str = "cinder",
    provider: str = "codex",
    provider_session_id: str | None = None,
    subagent: dict | None = None,
    provider_facts: tuple[dict, ...] = (),
) -> dict:
    record_hashes = tuple(hashlib.sha256(record).digest() for record in records)
    identity = EnvelopeIdentity(
        tenant_id="tenant-a",
        machine_id=machine_id,
        provider=provider,
        opaque_source_id=opaque_source_id,
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=start,
        range_end=end,
        record_hashes=record_hashes,
    )
    envelope = envelope_id(identity)
    payload_hash = hashlib.sha256(b"payload:" + b"".join(records)).hexdigest()
    object_hash = hashlib.sha256(b"compressed:" + b"".join(records)).hexdigest()
    return {
        "protocol_version": 2,
        "tenant_id": "tenant-a",
        "owner_id": "42",
        "session_id": str(session_id),
        "machine_id": machine_id,
        "provider": provider,
        "opaque_source_id": opaque_source_id,
        "source_epoch": str(epoch),
        "predecessor_source_epoch": str(predecessor) if predecessor is not None else None,
        "epoch_opened_at": sealed_at.isoformat(),
        "range_kind": "byte_offset",
        "range_start": start,
        "range_end": end,
        "record_hashes": [value.hex() for value in record_hashes],
        "envelope_id": envelope,
        "object_hash": object_hash,
        "payload_hash": payload_hash,
        "compressed_hash": object_hash,
        "object_path": f"raw/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": sum(len(record) for record in records),
        "compressed_size": max(1, sum(len(record) for record in records) // 2),
        "provenance_kind": "native",
        "render_state": "pending",
        "media_refs": [],
        "projectors": ["render-v2"],
        "render_manifest": None,
        "provider_facts": list(provider_facts),
        "session_facts": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": sealed_at.isoformat(),
            "last_activity_at": sealed_at.isoformat(),
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
            **({"provider_session_id": provider_session_id} if provider_session_id else {}),
            **(subagent or {}),
        },
        "sealed_at": sealed_at.isoformat(),
    }


def _render_manifest(
    generation_id: UUID,
    *,
    seed: bytes = b"render-object",
    position: int = 0,
    opaque_source_id: str = "history.jsonl",
    source_epoch: UUID | None = None,
    provider: str = "codex",
) -> dict:
    source_epoch = source_epoch or UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    object_hash = hashlib.sha256(seed).hexdigest()
    first_key = json.dumps(
        [
            1_700_000_000_000_000 + position,
            "cinder",
            provider,
            opaque_source_id,
            str(source_epoch),
            position,
            0,
        ],
        separators=(",", ":"),
    )
    return {
        "generation_id": str(generation_id),
        "parser_revision": "engine-parser-v2",
        "ordering_revision": "semantic-order-v2",
        "object_id": object_hash,
        "object_hash": object_hash,
        "payload_hash": hashlib.sha256(b"render-payload").hexdigest(),
        "object_path": f"render/v2/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": 100,
        "compressed_size": 80,
        "event_count": 1,
        "first_order_key": first_key,
        "last_order_key": first_key,
        "user_messages": 1,
        "assistant_messages": 0,
        "tool_calls": 0,
        "abandoned_events": 0,
        "first_user_message_preview": "Build it",
        "last_visible_text_preview": "Build it",
    }


@pytest.mark.asyncio
async def test_storage_telemetry_summary_is_bounded_and_accounts_objects(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        epoch = uuid4()
        session_id = uuid4()
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), source_epoch=epoch),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", raw)

        summary = await client.call("storage.telemetry.summary.v2", {})

        assert summary["objects"] == {
            # source_bytes is the transcript as it was on the machine ("hello\n"),
            # which the import budget counts.
            "raw": {"count": 1, "bytes": 3, "source_bytes": 6},
            "render": {"count": 1, "bytes": 80},
            "media": {"count": 0, "bytes": 0},
        }
        assert summary["projectors"] == [
            {
                "projector": "search-v2",
                "lagging": 1,
                "failed": 0,
                "claimed": 0,
                "oldest_lag_updated_at": summary["projectors"][0]["oldest_lag_updated_at"],
            }
        ]

        await client.call(
            "storage.session.delete.v2",
            {
                "session_id": str(session_id),
                "deletion_id": str(uuid4()),
                "reason": "telemetry_test",
                "deleted_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        retired = await client.call("storage.telemetry.summary.v2", {})
        assert retired["objects"]["raw"] == {"count": 0, "bytes": 0, "source_bytes": 0}
        assert retired["objects"]["render"] == {"count": 0, "bytes": 0}
        # Deletion intentionally leaves one lagging search-v2 cleanup job.
        assert retired["projectors"][0]["projector"] == "search-v2"
        assert retired["projectors"][0]["lagging"] == 1
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_first_durable_content_reveals_hidden_console_shell(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    CatalogStore(engine).create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(uuid4()),
            "owner_id": 42,
            "provider": "codex",
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "started_at": now,
        }
    )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        epoch = uuid4()
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=10, records=(b"user",), sealed_at=now)
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), source_epoch=epoch),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        assert db.get(StorageSession, str(session_id)).hidden_from_default_timeline == 0
        assert db.get(LiveSessionCatalog, str(session_id)).hidden_from_default_timeline == 0
        assert db.get(LiveTimelineCard, str(session_id)).hidden_from_default_timeline == 0
        engine.dispose()


@pytest.mark.asyncio
async def test_managed_registration_converges_when_transcript_ingest_arrives_first(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    provider_session_id = "claude-ingest-first"
    raw = _raw_params(
        epoch=uuid4(),
        session_id=session_id,
        start=0,
        end=6,
        records=(b"hello\n",),
        sealed_at=now,
        provider="claude",
    )
    raw["owner_id"] = "7"
    raw["session_facts"]["provider_session_id"] = provider_session_id
    launch = {
        "owner_id": 7,
        "git_repo": "cipher982/longhouse",
        "git_branch": "main",
        "started_at": now.isoformat(),
        "expires_at": (now + timedelta(minutes=5)).isoformat(),
        "plan": {
            "session_id": str(session_id),
            "provider": "claude",
            "provider_session_id": provider_session_id,
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "display_name": "Managed local",
            "managed_session_name": "claude-managed-ingest-first",
            "permission_mode": "bypass",
            "launch_actor": "human_ui",
            "launch_surface": "cli",
            "managed_transport": "claude_channel",
            "attach_command": f"longhouse claude --resume {provider_session_id}",
            "provider_config": {},
        },
    }
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        committed = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["created"] is True
        registered = await client.call("session.launch.local.create.v2", {"launch": launch})
        assert registered["created"] is True
        assert registered["provider_session_id"] == provider_session_id
        replay = await client.call("session.launch.local.create.v2", {"launch": launch})
        assert replay["exact_replay"] is True
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        assert db.query(StorageSession).filter_by(session_id=str(session_id)).count() == 1
        assert db.query(LiveSessionCatalog).filter_by(session_id=str(session_id)).count() == 1
        assert db.query(LiveSessionLaunchAttempt).filter_by(session_id=str(session_id)).count() == 1
        aliases = (
            db.query(LiveSessionThreadAlias)
            .filter_by(provider="claude", alias_kind="provider_session_id", alias_value=provider_session_id)
            .all()
        )
        assert len(aliases) == 1
    engine.dispose()


@pytest.mark.asyncio
async def test_first_durable_content_keeps_automation_console_hidden(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    CatalogStore(engine).create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(uuid4()),
            "owner_id": 42,
            "provider": "codex",
            "device_id": "provider-factory-resume",
            "cwd": "/workspace/longhouse",
            "project": "provider-console-codex",
            "provider_config": {},
            "launch_actor": "automation",
            "launch_surface": "test",
            "started_at": now,
        }
    )
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        epoch = uuid4()
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=10,
            records=(b"user",),
            sealed_at=now,
            machine_id="provider-factory-resume",
        )
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), source_epoch=epoch),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        stored = db.get(StorageSession, str(session_id))
        assert stored.environment == "test"
        assert stored.hidden_from_default_timeline == 1
        assert stored.launch_actor == "automation"
        assert db.get(LiveSessionCatalog, str(session_id)).hidden_from_default_timeline == 1
        assert db.get(LiveTimelineCard, str(session_id)).hidden_from_default_timeline == 1
        stored.hidden_from_default_timeline = 0
        db.get(LiveSessionCatalog, str(session_id)).hidden_from_default_timeline = 0
        db.get(LiveTimelineCard, str(session_id)).hidden_from_default_timeline = 0
        db.commit()

    store = CatalogStore(engine)
    preview = store.reconcile_all_session_visibility(apply=False, observed_at=now + timedelta(seconds=1))
    assert preview["evaluated"] == 1
    assert preview["actionable_session_ids"] == [str(session_id)]
    with Session(engine) as db:
        assert db.get(StorageSession, str(session_id)).hidden_from_default_timeline == 0

    applied = store.reconcile_all_session_visibility(apply=True, observed_at=now + timedelta(seconds=2))
    assert applied["actionable_count"] == 1
    assert applied["changed_rows"] >= 3
    converged = store.reconcile_all_session_visibility(apply=False, observed_at=now + timedelta(seconds=3))
    assert converged["actionable_count"] == 0
    with Session(engine) as db:
        assert db.get(StorageSession, str(session_id)).hidden_from_default_timeline == 1
        assert db.get(LiveSessionCatalog, str(session_id)).launch_actor == "automation"
    engine.dispose()


def test_visibility_reconcile_clears_stale_hidden_projection(tmp_path):
    database_path = tmp_path / "catalog.db"
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(uuid4()),
            "owner_id": 42,
            "provider": "codex",
            "device_id": "cinder",
            "cwd": "/Users/davidrose/git/user-repo",
            "project": "user-repo",
            "provider_config": {},
            "launch_actor": "human_ui",
            "launch_surface": "web",
            "started_at": now,
        }
    )
    with Session(engine) as db:
        catalog = db.get(LiveSessionCatalog, str(session_id))
        catalog.hidden_from_default_timeline = 1
        db.get(LiveTimelineCard, str(session_id)).hidden_from_default_timeline = 1
        db.get(LiveSessionThread, catalog.primary_thread_id).hidden_from_default_timeline = 1
        db.commit()

    preview = store.reconcile_all_session_visibility(apply=False, observed_at=now + timedelta(seconds=1))
    assert preview["actionable_session_ids"] == [str(session_id)]
    assert preview["unresolved_hidden_count"] == 0

    applied = store.reconcile_all_session_visibility(apply=True, observed_at=now + timedelta(seconds=2))
    assert applied["changed_rows"] >= 3
    assert applied["mirror_rows"] == [
        {
            "session_id": str(session_id),
            "system_hidden": False,
            "test_scope_visible": False,
            "user_hidden_from_timeline": False,
        }
    ]
    with Session(engine) as db:
        catalog = db.get(LiveSessionCatalog, str(session_id))
        assert catalog.hidden_from_default_timeline == 0
        assert db.get(LiveTimelineCard, str(session_id)).hidden_from_default_timeline == 0
        assert db.get(LiveSessionThread, catalog.primary_thread_id).hidden_from_default_timeline == 0
    engine.dispose()


def test_worker_only_primary_thread_never_enters_or_completes_title_debt(tmp_path):
    database_path = tmp_path / "catalog.db"
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            StorageSession(
                session_id=str(session_id),
                tenant_id="default",
                owner_id="42",
                provider="cursor",
                environment="local",
                machine_id="cinder",
                project="longhouse",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                first_user_message_preview="Review the parent session implementation",
                raw_state="durable",
                render_state="ready",
                media_state="complete",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionThread(
                id=str(uuid4()),
                session_id=str(session_id),
                provider="cursor",
                device_id="cinder",
                cwd="/workspace/longhouse",
                branch_kind="subagent",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    store = CatalogStore(engine)
    assert store.list_storage_title_candidates(limit=10)["sessions"] == []
    completed = store.complete_storage_title(
        session_id=session_id,
        title="Incorrect Worker Title",
        completed_at=now + timedelta(seconds=1),
    )
    assert completed["changed"] is False
    assert completed["ineligible"] is True
    engine.dispose()


def test_search_projection_snapshot_carries_primary_worker_fact(tmp_path):
    database_path = tmp_path / "catalog.db"
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            StorageSession(
                session_id=str(session_id),
                tenant_id="default",
                owner_id="42",
                provider="cursor",
                environment="test",
                machine_id="cinder",
                project="longhouse",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                hidden_from_default_timeline=1,
                raw_state="durable",
                render_state="ready",
                media_state="complete",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionThread(
                id=str(uuid4()),
                session_id=str(session_id),
                provider="cursor",
                device_id="cinder",
                cwd="/workspace/longhouse",
                branch_kind="subagent",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    result = CatalogStore(engine).list_storage_session_render_objects(
        session_id=session_id,
        generation_id=None,
        snapshot_revision=1,
        after_object_id=None,
        limit=100,
    )
    assert result["session"]["primary_thread_is_worker_only"] is True
    engine.dispose()


def test_origin_reclassification_persists_projector_source_sequence(tmp_path):
    database_path = tmp_path / "catalog.db"
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            StorageSession(
                session_id=str(session_id),
                tenant_id="default",
                owner_id="42",
                provider="cursor",
                environment="test",
                machine_id="cinder",
                project="longhouse",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                hidden_from_default_timeline=0,
                raw_state="durable",
                render_state="ready",
                media_state="complete",
                commit_seq=0,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    result = CatalogStore(engine).reclassify_session_origin(
        session_id=str(session_id),
        origin_kind="hatch_automation",
        observed_at=now + timedelta(seconds=1),
    )
    with Session(engine) as db:
        stored = db.get(StorageSession, str(session_id))
        assert stored.hidden_from_default_timeline == 1
        assert stored.origin_kind == "hatch_automation"
        assert stored.commit_seq == int(result["commit_seq"])
        assert stored.commit_seq > 0
    engine.dispose()


@pytest.mark.asyncio
async def test_storage_commit_rejects_existing_session_owner_mismatch(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = uuid4()
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=1,
            records=(b"a",),
            sealed_at=now,
        )
        await client.call("storage.raw_object.commit.v2", first)

        second = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=1,
            end=2,
            records=(b"b",),
            sealed_at=now + timedelta(seconds=1),
        )
        second["owner_id"] = "7"
        with pytest.raises(CatalogRemoteError) as conflict:
            await client.call("storage.raw_object.commit.v2", second)
        assert conflict.value.code == "source_epoch_conflict"
        assert conflict.value.details["reason"] == "session_owner_conflict"

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["owner_id"] == "42"
        manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        assert [row["envelope_id"] for row in manifest["objects"]] == [first["envelope_id"]]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_raw_neighborhood_is_fixed_around_requested_companion(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = uuid4()
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        committed = []
        for position in range(9):
            raw = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=position,
                end=position + 1,
                records=(bytes([position]),),
                sealed_at=now,
            )
            await client.call("storage.raw_object.commit.v2", raw)
            committed.append(raw)

        neighborhood = await client.call(
            "storage.session.raw_neighborhood.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "envelope_id": committed[4]["envelope_id"],
            },
        )

        assert neighborhood["companion_found"] is True
        assert [row["range_start"] for row in neighborhood["objects"]] == ["2", "3", "4", "5", "6"]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_storage_commit_explains_cross_provider_session_collision(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(
            epoch=uuid4(),
            session_id=session_id,
            start=0,
            end=1,
            records=(b"a",),
            sealed_at=now,
            provider="claude",
        )
        await client.call("storage.raw_object.commit.v2", first)

        collision = _raw_params(
            epoch=uuid4(),
            session_id=session_id,
            start=0,
            end=1,
            records=(b"b",),
            sealed_at=now + timedelta(seconds=1),
            provider="cursor",
        )
        with pytest.raises(CatalogRemoteError) as conflict:
            await client.call("storage.raw_object.commit.v2", collision)
        assert conflict.value.code == "source_epoch_conflict"
        assert conflict.value.details == {
            "reason": "session_identity_conflict",
            "existing_tenant_id": "tenant-a",
            "requested_tenant_id": "tenant-a",
            "existing_provider": "claude",
            "requested_provider": "cursor",
        }
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_legacy_gemini_session_accepts_canonical_antigravity_replacement(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    legacy_generation = uuid4()
    canonical_generation = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        legacy_epoch = uuid4()
        legacy = _raw_params(
            epoch=legacy_epoch,
            session_id=session_id,
            start=0,
            end=1,
            records=(b"a",),
            sealed_at=now,
            provider="gemini",
            provider_session_id=str(session_id),
            opaque_source_id="legacy-gemini.json",
        )
        legacy_render = _render_manifest(
            legacy_generation,
            seed=b"legacy-render",
            source_epoch=legacy_epoch,
            provider="gemini",
            opaque_source_id="legacy-gemini.json",
        )
        legacy_render["parser_revision"] = "legacy-normalized-v1"
        legacy.update(render_state="ready", render_manifest=legacy_render)
        await client.call("storage.raw_object.commit.v2", legacy)

        canonical_epoch = uuid4()
        canonical = _raw_params(
            epoch=canonical_epoch,
            session_id=session_id,
            start=0,
            end=1,
            records=(b"b",),
            sealed_at=now + timedelta(seconds=1),
            provider="antigravity",
            provider_session_id=str(session_id),
            opaque_source_id="canonical-antigravity.json",
        )
        canonical.update(
            render_state="ready",
            render_manifest=_render_manifest(
                canonical_generation,
                seed=b"canonical-render",
                source_epoch=canonical_epoch,
                provider="antigravity",
                opaque_source_id="canonical-antigravity.json",
            ),
        )
        await client.call("storage.raw_object.commit.v2", canonical)

        session = (await client.call("storage.session.read.v2", {"session_id": str(session_id)}))["session"]
        assert session["provider"] == "gemini"
        assert session["current_render_generation"] == str(canonical_generation)
        assert session["user_messages"] == 1
        assert session["assistant_messages"] == 0
        assert session["tool_calls"] == 0
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_ready_render_manifest_switches_generation_with_raw_receipt(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=_render_manifest(generation_id), projectors=["search-v2"])
        committed = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["receipt"]["render_state"] == "ready"
        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["current_render_generation"] == str(generation_id)
        assert session["session"]["user_messages"] == 1
        assert session["session"]["first_user_message_preview"] == "Build it"
        assert session["session"]["summary_title"] == "Build it"
        timeline = await client.call(
            "storage.session.timeline.list.v2",
            {
                "owner_id": "42",
                "before_last_activity_at": None,
                "before_session_id": None,
                "project": None,
                "provider": None,
                "include_test": False,
                "limit": 10,
            },
        )
        assert [row["session_id"] for row in timeline["sessions"]] == [str(session_id)]
        assert timeline["has_more"] is False
        render = await client.call(
            "storage.session.render_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "anchor": "start",
                "after_order_key": None,
                "before_order_key": None,
                "limit": 100,
            },
        )
        assert render["stale_generation"] is False
        assert render["generation"]["state"] == "current"
        assert render["objects"][0]["source_envelope_id"] == raw["envelope_id"]
        exhausted = await client.call(
            "storage.session.render_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "anchor": "start",
                "after_order_key": render["objects"][0]["last_order_key"],
                "before_order_key": None,
                "limit": 100,
            },
        )
        assert exhausted["objects"] == []
        assert exhausted["objects_truncated"] is False
        stale = await client.call(
            "storage.session.render_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(uuid4()),
                "anchor": "start",
                "after_order_key": None,
                "before_order_key": None,
                "limit": 100,
            },
        )
        assert stale["stale_generation"] is True
        assert stale["current_generation_id"] == str(generation_id)
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_provider_text_without_nfc_commits_verbatim(daemon_paths):
    # U+0387 is its own NFC singleton (it normalizes to U+00B7); a lossy decode
    # of binary tool output produced it in a real preview, and an NFD path
    # component is ordinary on macOS. Neither is identity, so neither may
    # block the envelope or be rewritten.
    preview = "decoded: ·�"
    cwd = "/Users/me/Café"
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        raw = _raw_params(
            epoch=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
            session_id=session_id,
            start=0,
            end=6,
            records=(b"hello\n",),
            sealed_at=now,
        )
        raw["session_facts"]["cwd"] = cwd
        raw.update(
            render_state="ready",
            render_manifest={**_render_manifest(uuid4()), "last_visible_text_preview": preview},
            projectors=["search-v2"],
        )
        committed = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["receipt"]["render_state"] == "ready"
        session = (await client.call("storage.session.read.v2", {"session_id": str(session_id)}))["session"]
        assert session["last_visible_text_preview"] == preview
        assert session["cwd"] == cwd
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("semantic_version", [0, 1])
async def test_render_abandoned_counts_cover_generation_and_repair_unknown_history(daemon_paths, semantic_version):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch, session_id, generation_id = uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    manifests = []
    try:
        for index, data in enumerate((b"a\n", b"b\n")):
            render = _render_manifest(generation_id, seed=data, position=index * 2, source_epoch=epoch, provider="cursor")
            render["semantic_projection_version"] = semantic_version
            render["abandoned_events"] = 1 if index == 0 else None
            manifests.append(render)
            raw = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=index * 2,
                end=index * 2 + 2,
                records=(data,),
                sealed_at=now,
                provider="cursor",
            )
            raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw)

        params = {
            "session_id": str(session_id),
            "owner_id": "42",
            "generation_id": str(generation_id),
            "anchor": "start",
            "after_order_key": None,
            "before_order_key": None,
            "limit": 1,
        }
        pending = await client.call("storage.session.render_manifest.v2", params)
        assert pending["abandoned_events"] is None
        assert pending["generation"]["event_count"] == 2
        before = await client.call("storage.session.read.v2", {"session_id": str(session_id)})

        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": manifests[1]["object_id"],
                        "event_count": 1,
                        "abandoned_events": 0,
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        assert repaired["complete"] is (semantic_version == 1)
        assert repaired["session"]["semantic_projection_version"] == semantic_version
        assert {
            key: repaired["session"][key] for key in ("user_messages", "assistant_messages", "summary_title", "first_user_message_preview")
        } == {key: before["session"][key] for key in ("user_messages", "assistant_messages", "summary_title", "first_user_message_preview")}
        first = await client.call("storage.session.render_manifest.v2", params)
        second = await client.call("storage.session.render_manifest.v2", {**params, "after_order_key": manifests[0]["last_order_key"]})
        tail = await client.call("storage.session.render_manifest.v2", {**params, "anchor": "tail"})
        assert [item["object_id"] for item in first["objects"]] == [manifests[0]["object_id"]]
        assert [item["object_id"] for item in second["objects"]] == [manifests[1]["object_id"]]
        assert [item["object_id"] for item in tail["objects"]] == [manifests[1]["object_id"]]
        assert [page["abandoned_events"] for page in (first, second, tail)] == [1, 1, 1]
        assert [page["generation"]["event_count"] for page in (first, second, tail)] == [2, 2, 2]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_render_manifest_object_cursor_pages_concatenate_to_one_page(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch, session_id, generation_id = uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for index in range(5):
            data = f"{index}\n".encode()
            render = _render_manifest(generation_id, seed=data, position=index * 2, source_epoch=epoch, provider="cursor")
            raw = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=index * 2,
                end=index * 2 + 2,
                records=(data,),
                sealed_at=now,
                provider="cursor",
            )
            raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw)

        for anchor, edge in (("tail", "last_order_key"), ("start", "first_order_key")):
            params = {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "anchor": anchor,
                "after_order_key": None,
                "before_order_key": None,
            }
            whole = await client.call("storage.session.render_manifest.v2", {**params, "limit": 1_000})
            assert whole["abandoned_events"] == 0
            paged, cursor, truncated = [], None, True
            while truncated:
                page = await client.call("storage.session.render_manifest.v2", {**params, "limit": 2, "object_cursor": cursor})
                # Only the first page pays for the generation-wide count.
                assert page["abandoned_events"] == (0 if cursor is None else None)
                paged.extend(page["objects"])
                truncated = page["objects_truncated"]
                last = page["objects"][-1]
                cursor = json.dumps([*json.loads(last[edge]), last["object_id"]])
            assert len(whole["objects"]) == 5
            assert [item["object_id"] for item in paged] == [item["object_id"] for item in whole["objects"]]

        with pytest.raises(CatalogRemoteError):
            await client.call("storage.session.render_manifest.v2", {**params, "limit": 2, "object_cursor": "[1]"})
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_cursor_product_marker_classifies_storage_ingest_as_hidden_canary(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    marker = "Reply with exactly LONGHOUSE_CURSOR_PRODUCT_ONE_91b38069e7"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"marker\n",), sealed_at=now)
        raw["session_facts"].update(
            cwd="/canaries/provider-live/cursor/workspace",
            origin_kind="cursor_store",
            hidden_from_default_timeline=False,
        )
        manifest = _render_manifest(generation_id, source_epoch=epoch)
        manifest.update(first_user_message_preview=marker, last_visible_text_preview=marker, user_messages=1)
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["environment"] == "test"
        assert session["session"]["origin_kind"] == "test_or_canary"
        assert session["session"]["hidden_from_default_timeline"] is True

        timeline = await client.call(
            "storage.session.timeline.list.v2",
            {
                "owner_id": "42",
                "before_last_activity_at": None,
                "before_session_id": None,
                "project": None,
                "provider": None,
                "include_test": False,
                "limit": 10,
            },
        )
        assert timeline["sessions"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_provider_factory_machine_classifies_user_repo_storage_as_hidden_canary(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"human-looking factory work\n",),
            sealed_at=now,
            machine_id="provider-factory-resume",
        )
        raw["session_facts"].update(
            cwd="/Users/davidrose/git/user-repo",
            origin_kind=None,
            hidden_from_default_timeline=False,
        )
        manifest = _render_manifest(generation_id, source_epoch=epoch)
        manifest.update(
            first_user_message_preview="Review the deployment plan",
            last_visible_text_preview="Review the deployment plan",
            user_messages=1,
        )
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        committed = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["title_generation_required"] is False

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["environment"] == "test"
        assert session["session"]["origin_kind"] == "test_or_canary"
        assert session["session"]["hidden_from_default_timeline"] is True
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    (
        "launch_actor",
        "launch_surface",
        "initial_origin",
        "initial_hidden",
        "machine_id",
        "first_user_message_preview",
        "expected_origin",
        "expected_hidden",
        "expected_actor",
        "expected_surface",
    ),
    (
        (
            None,
            None,
            "cursor_store",
            0,
            "provider-factory-resume",
            "Review the deployment plan",
            "test_or_canary",
            1,
            "automation",
            "test",
        ),
        (
            "human_shell",
            "terminal",
            None,
            0,
            "provider-factory-resume",
            "Review the deployment plan",
            None,
            1,
            "human_shell",
            "terminal",
        ),
        (
            "human_shell",
            "test",
            None,
            0,
            "cinder",
            "Hatch execution contract:\nThis is a single bounded, non-interactive run.",
            None,
            1,
            "human_shell",
            "test",
        ),
        (
            None,
            None,
            "test_or_canary",
            1,
            "cinder",
            "Review the deployment plan",
            "test_or_canary",
            1,
            None,
            None,
        ),
    ),
)
async def test_storage_commit_preserves_registered_launch_provenance_and_test_policy(
    daemon_paths,
    launch_actor,
    launch_surface,
    initial_origin,
    initial_hidden,
    machine_id,
    first_user_message_preview,
    expected_origin,
    expected_hidden,
    expected_actor,
    expected_surface,
):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    thread_id = uuid4()
    generation_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="development",
                project="user-repo",
                device_id="cinder",
                device_name="cinder",
                cwd="/Users/davidrose/git/user-repo",
                started_at=now,
                last_activity_at=now,
                origin_kind=initial_origin,
                hidden_from_default_timeline=initial_hidden,
                launch_actor=launch_actor,
                launch_surface=launch_surface,
                primary_thread_id=str(thread_id),
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=str(session_id),
                provider="codex",
                environment="development",
                project="user-repo",
                device_id="cinder",
                cwd="/Users/davidrose/git/user-repo",
                started_at=now,
                last_activity_at=now,
                origin_kind=initial_origin,
                hidden_from_default_timeline=initial_hidden,
                launch_actor=launch_actor,
                launch_surface=launch_surface,
                parser_revision="test",
                updated_at=now,
            )
        )
        db.commit()
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"human-looking factory work\n",),
            sealed_at=now,
            machine_id=machine_id,
        )
        raw["session_facts"].update(
            cwd="/Users/davidrose/git/user-repo",
            origin_kind="cursor_store",
            hidden_from_default_timeline=False,
        )
        manifest = _render_manifest(generation_id, source_epoch=epoch)
        manifest.update(
            first_user_message_preview=first_user_message_preview,
            last_visible_text_preview=first_user_message_preview,
            user_messages=1,
        )
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        catalog = db.get(LiveSessionCatalog, str(session_id))
        card = db.get(LiveTimelineCard, str(session_id))
        durable = db.get(StorageSession, str(session_id))
        assert catalog.origin_kind == expected_origin
        assert catalog.hidden_from_default_timeline == expected_hidden
        assert catalog.launch_actor == expected_actor
        assert catalog.launch_surface == expected_surface
        assert card.origin_kind == expected_origin
        assert card.hidden_from_default_timeline == expected_hidden
        assert durable.origin_kind == expected_origin
        assert durable.hidden_from_default_timeline == expected_hidden
        assert durable.launch_actor == expected_actor
        assert durable.launch_surface == expected_surface
    engine.dispose()


@pytest.mark.asyncio
async def test_first_durable_row_keeps_a_hide_made_on_the_live_catalog(daemon_paths):
    """Hidden while it lived only in the live catalog: its first durable row is hidden too."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abd")
    session_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="development",
                device_id="cinder",
                started_at=now,
                last_activity_at=now,
                user_hidden_from_timeline=1,
                user_hidden_at=now,
                notification_muted=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        durable = db.get(StorageSession, str(session_id))
        assert durable.user_hidden_from_timeline == 1
        assert durable.user_hidden_at is not None
        assert durable.notification_muted == 1
    engine.dispose()


@pytest.mark.asyncio
async def test_a_cursor_transcript_file_copy_is_retired_once_its_store_copy_renders(daemon_paths):
    """One Cursor conversation, two sources: the store renders, the lossy file copy leaves the timeline."""
    from zerg.catalogd.store_mixins.storage import cursor_store_session_id

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    conversation = uuid4()
    store_id = UUID(cursor_store_session_id(str(conversation)))
    store_epoch, file_epoch = uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        # The transcript file ships first, raw only, under the bare conversation id.
        await client.call(
            "storage.source_epoch.open.v2",
            {**_epoch_params(epoch=file_epoch, opened_at=now, provider="cursor"), "opaque_source_id": "transcript.jsonl"},
        )
        first = _raw_params(
            epoch=file_epoch,
            session_id=conversation,
            start=0,
            end=6,
            records=(b"hello\n",),
            sealed_at=now,
            opaque_source_id="transcript.jsonl",
            provider="cursor",
            provider_session_id=str(conversation),
        )
        await client.call("storage.raw_object.commit.v2", first)
        # The store renders under its own session id; that retires the file copy.
        await client.call(
            "storage.source_epoch.open.v2",
            {**_epoch_params(epoch=store_epoch, opened_at=now, provider="cursor"), "opaque_source_id": "store.db"},
        )
        stored = _raw_params(
            epoch=store_epoch,
            session_id=store_id,
            start=0,
            end=6,
            records=(b"store\n",),
            sealed_at=now,
            opaque_source_id="store.db",
            provider="cursor",
            provider_session_id=str(conversation),
        )
        manifest = _render_manifest(uuid4(), source_epoch=store_epoch, provider="cursor")
        manifest.update(user_messages=1, first_user_message_preview="hello", last_visible_text_preview="hi")
        stored.update(render_state="ready", render_manifest=manifest)
        await client.call("storage.raw_object.commit.v2", stored)
        # The file keeps growing; its raw bytes land and it stays retired.
        more = _raw_params(
            epoch=file_epoch,
            session_id=conversation,
            start=6,
            end=12,
            records=(b"again\n",),
            sealed_at=now,
            opaque_source_id="transcript.jsonl",
            provider="cursor",
            provider_session_id=str(conversation),
        )
        await client.call("storage.raw_object.commit.v2", more)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        transcript = db.get(StorageSession, str(conversation))
        store = db.get(StorageSession, str(store_id))
        assert (transcript.render_state, transcript.hidden_from_default_timeline) == ("retired", 1)
        assert (store.render_state, store.hidden_from_default_timeline) == ("ready", 0)
        kept = db.execute(
            text("SELECT count(*) FROM raw_objects WHERE session_id = :id AND retired_at IS NULL"), {"id": str(conversation)}
        ).scalar()
        assert kept == 2
    engine.dispose()


def test_startup_retires_cursor_transcript_twins_already_stored(tmp_path):
    from zerg.catalogd.schema import retire_cursor_transcript_twins
    from zerg.catalogd.store_mixins.storage import cursor_store_session_id

    engine = create_catalog_engine(tmp_path / "twins.db")
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    paired, alone = str(uuid4()), str(uuid4())

    def row(session_id: str, conversation: str, render_state: str) -> StorageSession:
        return StorageSession(
            session_id=session_id,
            tenant_id="t",
            owner_id="42",
            provider="cursor",
            machine_id="cinder",
            provider_session_id=conversation,
            started_at=now,
            last_activity_at=now,
            user_messages=1,
            transcript_revision=1,
            render_state=render_state,
            commit_seq=1,
            created_at=now,
            updated_at=now,
        )

    with Session(engine) as db:
        db.add_all(
            [
                row(paired, paired, "pending"),
                row(cursor_store_session_id(paired), paired, "ready"),
                # A conversation Cursor gave no store: its file is all there is.
                row(alone, alone, "ready"),
            ]
        )
        db.commit()
    assert retire_cursor_transcript_twins(engine, now=now) == 1
    assert retire_cursor_transcript_twins(engine, now=now) == 0
    with Session(engine) as db:
        assert db.get(StorageSession, paired).render_state == "retired"
        assert db.get(StorageSession, alone).render_state == "ready"
        assert db.get(StorageSession, cursor_store_session_id(paired)).render_state == "ready"
    engine.dispose()


@pytest.mark.asyncio
async def test_reply_exact_marker_classifies_storage_ingest_as_hidden_canary(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    marker = "Reply exactly LONGHOUSE_OPENCODE_RESUME_SEED_94afb881e8684faca669fefd44ec40 and nothing else."
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"marker\n",), sealed_at=now)
        raw["session_facts"].update(cwd="/canaries/provider-live/opencode/workspace", origin_kind=None, hidden_from_default_timeline=False)
        manifest = _render_manifest(generation_id, source_epoch=epoch, provider="opencode")
        manifest.update(first_user_message_preview=marker, last_visible_text_preview=marker, user_messages=1)
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["environment"] == "test"
        assert session["session"]["origin_kind"] == "test_or_canary"
        assert session["session"]["hidden_from_default_timeline"] is True
        assert session["session"]["launch_actor"] == "automation"
        assert session["session"]["launch_surface"] == "test"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_hatch_execution_contract_classifies_storage_ingest_as_hidden_automation(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    contract = "Hatch execution contract:\nThis is a single bounded, non-interactive run. A human is waiting for a useful answer."
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"contract\n",),
            sealed_at=now,
            provider="cursor",
        )
        raw["session_facts"].update(
            cwd=None,
            origin_kind="hatch_automation",
            launch_actor="automation",
            launch_surface="hatch",
            hidden_from_default_timeline=True,
        )
        manifest = _render_manifest(generation_id, source_epoch=epoch, provider="cursor")
        manifest.update(first_user_message_preview=contract, last_visible_text_preview=contract, user_messages=1)
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["origin_kind"] == "hatch_automation"
        assert session["session"]["hidden_from_default_timeline"] is True
        assert session["session"]["launch_actor"] == "automation"
        assert session["session"]["launch_surface"] == "hatch"

        later_epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abd")
        opened = await client.call(
            "storage.source_epoch.open.v2",
            _epoch_params(epoch=later_epoch, opened_at=now, predecessor=epoch, provider="cursor"),
        )
        assert opened["created"] is True
        later = _raw_params(
            epoch=later_epoch,
            session_id=session_id,
            start=0,
            end=5,
            records=(b"later\n",),
            sealed_at=now,
            predecessor=epoch,
            provider="cursor",
        )
        later["session_facts"].update(cwd=None, origin_kind="cursor_store", hidden_from_default_timeline=False)
        later_manifest = _render_manifest(
            uuid4(),
            source_epoch=later_epoch,
            seed=b"contract-later",
            provider="cursor",
        )
        later_manifest.update(
            first_user_message_preview=None,
            last_visible_text_preview="later",
            # The run's prompt is still in the session; History admits a
            # session by its messages, not by a stored transcript alone.
            user_messages=1,
            parser_revision="engine-parser-v3",
        )
        later.update(render_state="ready", render_manifest=later_manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", later)

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["origin_kind"] == "hatch_automation"
        assert session["session"]["hidden_from_default_timeline"] is True
        assert session["session"]["launch_actor"] == "automation"
        assert session["session"]["launch_surface"] == "hatch"

        timeline = await client.call(
            "storage.session.timeline.list.v2",
            {
                "owner_id": "42",
                "before_last_activity_at": None,
                "before_session_id": None,
                "project": None,
                "provider": None,
                "include_test": False,
                "limit": 10,
            },
        )
        assert timeline["sessions"] == []

        all_timeline = await client.call(
            "session.timeline.list.v2",
            {
                "owner_id": 42,
                "include_state_heads": True,
                "project": None,
                "provider": None,
                "environment": None,
                "device_id": None,
                "days_back": 14,
                "include_test": False,
                "hide_autonomous": True,
                "include_automation": False,
                "include_hidden": True,
                "limit": 10,
                "offset": 0,
            },
        )
        assert len(all_timeline["rows"]) == 1
        assert all_timeline["rows"][0]["facts"]["catalog"]["session_id"] == str(session_id)
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_hatch_execution_contract_hides_console_without_overwriting_provenance(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    thread_id = uuid4()
    generation_id = uuid4()
    contract = "Hatch execution contract:\nThis is a single bounded, non-interactive run. A human is waiting for a useful answer."
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    CatalogStore(engine).create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 42,
            "provider": "cursor",
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "started_at": now,
        }
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"contract\n",),
            sealed_at=now,
            provider="cursor",
        )
        raw["session_facts"].update(
            cwd="/canaries/provider-live/cursor/workspace", origin_kind="cursor_store", hidden_from_default_timeline=False
        )
        manifest = _render_manifest(generation_id, source_epoch=epoch, provider="cursor")
        manifest.update(first_user_message_preview=contract, last_visible_text_preview=contract, user_messages=1)
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["origin_kind"] == "console"
        assert session["session"]["launch_surface"] == "console"
        assert session["session"]["hidden_from_default_timeline"] is True
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_semantic_settle_pass_moves_the_transcript_revision_only_when_a_served_row_changes(daemon_paths):
    # After every batch of Claude commits the semantic projector marks the new
    # objects settled. That changes no row a read serves (reads serve stored
    # kinds as is), so it must not move transcript_revision: the rows the next
    # commit pushes on its wake follow the revision the page already holds.
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch, session_id, generation_id = uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now, provider="claude")
        manifest = _render_manifest(generation_id, source_epoch=epoch, provider="claude")
        manifest["semantic_projection_version"] = 0
        raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)
        before = (await client.call("storage.session.read.v2", {"session_id": str(session_id)}))["session"]
        assert before["semantic_projection_version"] == 0
        correction = {
            "object_id": manifest["object_id"],
            "event_count": 1,
            "user_messages": 1,
            "assistant_messages": 0,
            "tool_calls": 0,
            "abandoned_events": 0,
            "first_user_message_preview": "Build it",
            "last_visible_text_preview": "Build it",
            "semantic_projection_version": 1,
        }
        repair = {"session_id": str(session_id), "owner_id": "42", "generation_id": str(generation_id)}

        settled = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {**repair, "objects": [correction], "observed_at": (now + timedelta(seconds=1)).isoformat()},
        )
        assert settled["complete"] is True
        assert settled["updated_object_count"] == 1
        assert settled["rows_changed"] is False
        after = (await client.call("storage.session.read.v2", {"session_id": str(session_id)}))["session"]
        assert after["semantic_projection_version"] == 1
        assert after["transcript_revision"] == before["transcript_revision"]

        # A corrected abandoned count is served on every page: that moves it.
        corrected = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {**repair, "objects": [{**correction, "abandoned_events": 1}], "observed_at": (now + timedelta(seconds=2)).isoformat()},
        )
        assert corrected["rows_changed"] is True
        moved = (await client.call("storage.session.read.v2", {"session_id": str(session_id)}))["session"]
        assert int(moved["transcript_revision"]) > int(before["transcript_revision"])
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_semantic_projection_repair_updates_legacy_catalog_aggregates_and_title(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=_render_manifest(generation_id), projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": raw["render_manifest"]["object_id"],
                        "event_count": 1,
                        "user_messages": 1,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": "The real prompt",
                        "last_visible_text_preview": "The real prompt",
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )

        assert repaired["complete"] is True
        assert repaired["updated_object_count"] == 1
        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["semantic_projection_version"] == 1
        assert session["session"]["first_user_message_preview"] == "The real prompt"
        assert session["session"]["summary_title"] == "The real prompt"
        assert session["session"]["anchor_title"] is None
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_search_republication_after_count_and_semantic_repair_preserves_indexed_history(daemon_paths, tmp_path):
    from zerg.searchd.store import SearchStore
    from zerg.searchd.store import object_set_hash
    from zerg.searchd.store import open_search_database

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id, generation_id, epoch = uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    search_connection = open_search_database(tmp_path / "search.db")
    search = SearchStore(search_connection)
    render = _render_manifest(generation_id, source_epoch=epoch)
    render.update(event_count=3, assistant_messages=2, semantic_projection_version=0)
    render.pop("abandoned_events")
    identity = {"session_id": str(session_id), "generation_id": str(generation_id)}

    async def publish_snapshot(revision):
        snapshot = await client.call(
            "storage.session.render_objects.list.v2",
            {**identity, "snapshot_revision": revision, "after_object_id": None, "limit": 100},
        )
        assert snapshot["session"]["device_id"] == "cinder"
        object_ids = [item["object_id"] for item in snapshot["objects"]]
        search.reuse_indexed_objects(**identity, desired_revision=revision, object_ids=object_ids)
        return search.publish_generation(
            **identity,
            desired_revision=revision,
            owner_id="42",
            object_count=snapshot["snapshot_object_count"],
            event_count=snapshot["snapshot_event_count"],
            object_set_hash=object_set_hash(object_ids),
            project="longhouse",
            provider="codex",
            environment="local",
            cwd=None,
            git_repo=None,
            started_at=now.isoformat(),
        )

    async def claim(projector):
        response = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "repair-regression",
                "claim_token": str(uuid4()),
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        return response["claimed"][0]

    async def complete(state):
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": state["projector"],
                "session_id": str(session_id),
                "claim_token": state["claim_token"],
                "completed_revision": int(state["claimed_revision"]),
                "completed_at": now.isoformat(),
            },
        )

    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=render, projectors=["search-v2", EMBEDDING_PROJECTOR_ID])
        committed = await client.call("storage.raw_object.commit.v2", raw)
        original_revision = int(committed["receipt"]["commit_seq"])
        search.index_object(
            **identity,
            object_id=render["object_id"],
            desired_revision=original_revision,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd=None,
            git_repo=None,
            opaque_source_id="history.jsonl",
            source_epoch=str(epoch),
            records=[
                {
                    "event_id": f"event-{ordinal}",
                    "record_ordinal": ordinal,
                    "order_time_us": int(now.timestamp() * 1_000_000) + ordinal,
                    "source_position": ordinal,
                    "event_subordinal": 0,
                    "role": role,
                    "interaction_kind": "durable_user_message" if role == "user" else "provider_system",
                    "content_text": text,
                    "tool_name": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": branch,
                }
                for ordinal, (role, branch, text) in enumerate(
                    [("user", "root", "Historical needle"), ("assistant", "reasoning", "Thinking"), ("assistant", "root", "Final answer")]
                )
            ],
        )
        assert (await publish_snapshot(original_revision))["published"] is True
        await complete(await claim("search-v2"))
        search.write_episode_embeddings(
            **identity,
            owner_id="42",
            revision=original_revision,
            model="test-model",
            dims=2,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 2,
                    "content_hash": "a" * 64,
                    "embedding": b"\0" * 8,
                }
            ],
            complete=True,
        )
        await complete(await claim(EMBEDDING_PROJECTOR_ID))

        count_facts = {"object_id": render["object_id"], "event_count": 3, "abandoned_events": 0}
        semantic_facts = {
            **count_facts,
            "user_messages": 1,
            "assistant_messages": 1,
            "tool_calls": 0,
            "first_user_message_preview": "Historical needle",
            "last_visible_text_preview": "Final answer",
        }
        for facts in (count_facts, semantic_facts):
            repaired = await client.call(
                "storage.session.semantic_projection.repair.v2",
                {**identity, "owner_id": "42", "objects": [facts], "observed_at": now.isoformat()},
            )
            assert repaired["updated_object_count"] == 1
            # A fact-only repair must not hide immutable objects from a claim
            # taken before that repair, even when they were indexed already.
            assert (await publish_snapshot(original_revision))["published"] is True

        # Model the deployed count repair's old mutation: the current object
        # is newer than the completed projector fence, but search still owns
        # its original membership. A requeue must choose a fresh snapshot.
        engine = create_catalog_engine(database_path)
        try:
            with engine.begin() as connection:
                connection.exec_driver_sql(
                    "UPDATE render_objects SET commit_seq = ? WHERE object_id = ?",
                    (int(repaired["commit_seq"]), render["object_id"]),
                )
        finally:
            engine.dispose()
        requeued = await client.call(
            "projector.state.requeue.v2",
            {"projector": "search-v2", "session_ids": [str(session_id)], "observed_at": now.isoformat()},
        )
        assert requeued["changed"] is True
        search_claim = await claim("search-v2")
        revision = int(search_claim["claimed_revision"])
        assert revision >= int(repaired["commit_seq"]) > original_revision
        assert (await publish_snapshot(revision))["published"] is True
        await complete(search_claim)
        embedding_claim = await claim(EMBEDDING_PROJECTOR_ID)
        assert int(embedding_claim["claimed_revision"]) == revision
        assert search.read_episode_embedding_hashes(session_id=str(session_id), model="test-model")["hashes"] == {"0": "a" * 64}

        query = {
            "query": "needle",
            "project": None,
            "provider": None,
            "environment": None,
            "window_start_us": None,
            "window_end_us": None,
            "limit": 10,
            "include_snippets": True,
            "include_origin_hidden": False,
        }
        results = search.search(owner_id="42", **query)["results"]
        assert [(row["session_id"], row["user_messages"], row["assistant_messages"]) for row in results] == [(str(session_id), 1, 1)]
        assert search.search(owner_id="other-owner", **query)["results"] == []
    finally:
        search_connection.close()
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_empty_render_object_is_repairable_and_can_complete_semantic_projection(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    empty_render = _render_manifest(generation_id, source_epoch=epoch)
    empty_render.update(
        event_count=0,
        first_order_key=None,
        last_order_key=None,
        user_messages=0,
        assistant_messages=0,
        tool_calls=0,
        first_user_message_preview=None,
        last_visible_text_preview=None,
        semantic_projection_version=0,
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=1, records=(b"\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=empty_render, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)
        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})

        objects = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(session["commit_seq"]),
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert objects["snapshot_object_count"] == 1
        assert objects["snapshot_event_count"] == 0
        assert len(objects["objects"]) == 1
        assert objects["objects"][0]["event_count"] == 0

        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": empty_render["object_id"],
                        "event_count": 0,
                        "user_messages": 0,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": None,
                        "last_visible_text_preview": None,
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )

        assert repaired["complete"] is True
        assert repaired["updated_object_count"] == 1
        refreshed = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert refreshed["session"]["semantic_projection_version"] == 1
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_semantic_repair_preserves_an_unrelated_frozen_title(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    render = _render_manifest(generation_id, source_epoch=epoch)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=1, records=(b"prompt\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)
        await client.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "Human title",
                "completed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )

        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": render["object_id"],
                        "event_count": 1,
                        "user_messages": 1,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": "Build it",
                        "last_visible_text_preview": "Build it",
                    }
                ],
                "observed_at": (now + timedelta(seconds=2)).isoformat(),
            },
        )

        assert repaired["complete"] is True
        refreshed = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert refreshed["session"]["semantic_projection_version"] == 1
        assert refreshed["session"]["anchor_title"] == "Human title"
        assert refreshed["session"]["summary_title"] == "Human title"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_semantic_projection_repair_clears_control_only_fallback_title(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    render = _render_manifest(generation_id, source_epoch=epoch, provider="claude")
    render.update(
        user_messages=1,
        first_user_message_preview="Effort level settings",
        last_visible_text_preview="Effort level settings",
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=1,
            records=(b"/effort\n",),
            sealed_at=now,
            provider="claude",
        )
        raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)
        await client.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "Effort controls",
                "completed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        before = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert before["session"]["summary_title"] == "Effort controls"

        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": render["object_id"],
                        "event_count": 1,
                        "user_messages": 0,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": None,
                        "last_visible_text_preview": None,
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )

        assert repaired["complete"] is True
        after = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert after["session"]["first_user_message_preview"] is None
        assert after["session"]["summary_title"] is None
        assert after["session"]["anchor_title"] is None
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_revision_generation_drift_returns_conflict_instead_of_catalog_failure(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        existing_generation_id = uuid4()
        first = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        first.update(render_state="ready", render_manifest=_render_manifest(existing_generation_id), projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", first)

        requested_generation_id = uuid4()
        drifted = _raw_params(epoch=epoch, session_id=session_id, start=6, end=12, records=(b"world\n",), sealed_at=now)
        drifted.update(
            render_state="ready",
            render_manifest=_render_manifest(requested_generation_id, seed=b"second-render", position=6),
            projectors=["search-v2"],
        )
        with pytest.raises(CatalogRemoteError) as conflict:
            await client.call("storage.raw_object.commit.v2", drifted)
        assert conflict.value.code == "source_epoch_conflict"
        assert conflict.value.details == {
            "reason": "render_generation_revision_conflict",
            "existing_generation_id": str(existing_generation_id),
            "requested_generation_id": str(requested_generation_id),
            "parser_revision": drifted["render_manifest"]["parser_revision"],
            "ordering_revision": drifted["render_manifest"]["ordering_revision"],
        }
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_console_provenance_survives_first_archived_provider_transcript(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    thread_id = uuid4()
    epoch = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": str(session_id),
                    "thread_id": str(thread_id),
                    "owner_id": 42,
                    "provider": "codex",
                    "device_id": "cinder",
                    "cwd": "/workspace/longhouse",
                    "project": "longhouse",
                    "launch_surface": "ios",
                    "started_at": now.isoformat(),
                }
            },
        )
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"hello\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        raw["session_facts"].update(
            origin_kind=None,
            launch_actor=None,
            launch_surface=None,
            ended_at=(now + timedelta(seconds=2)).isoformat(),
            provider_session_id="provider-before-reset",
        )

        await client.call("storage.raw_object.commit.v2", raw)
        after_reset = _raw_params(
            epoch=uuid4(),
            session_id=session_id,
            start=0,
            end=6,
            records=(b"after\n",),
            sealed_at=now + timedelta(seconds=3),
            opaque_source_id="history-after-reset.jsonl",
        )
        after_reset["session_facts"]["provider_session_id"] = "provider-after-reset"
        # Coarse provider clocks may give both sides the same activity time;
        # insertion order must still make the new conversation the resume head.
        after_reset["session_facts"]["started_at"] = raw["session_facts"]["last_activity_at"]
        after_reset["session_facts"]["last_activity_at"] = raw["session_facts"]["last_activity_at"]
        await client.call("storage.raw_object.commit.v2", after_reset)
        stored = await client.call("storage.session.read.v2", {"session_id": str(session_id)})

        assert stored["session"]["origin_kind"] == "console"
        assert stored["session"]["launch_actor"] == "user"
        assert stored["session"]["launch_surface"] == "ios"
        assert stored["session"]["ended_at"] is None
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        db.add(LiveUser(id=42, email="owner@example.com", is_active=True))
        db.commit()
    next_turn = CatalogStore(engine).enqueue_console_turn(
        data={
            "session_id": str(session_id),
            "owner_id": 42,
            "message": "continue after reset",
            "client_request_id": "after-reset-turn",
            "created_at": now + timedelta(seconds=4),
        }
    )
    assert next_turn["turn"]["resume_provider_thread_id"] == "provider-after-reset"
    with Session(engine) as db:
        aliases = (
            db.query(LiveSessionThreadAlias)
            .filter(
                LiveSessionThreadAlias.thread_id == str(thread_id),
                LiveSessionThreadAlias.alias_kind == "provider_session_id",
            )
            .order_by(
                LiveSessionThreadAlias.last_seen_at.desc(),
                LiveSessionThreadAlias.first_seen_at.desc(),
                LiveSessionThreadAlias.id.desc(),
            )
            .all()
        )
        assert [alias.alias_value for alias in aliases] == [
            "provider-after-reset",
            "provider-before-reset",
        ]
    engine.dispose()


@pytest.mark.asyncio
async def test_storage_title_fallback_is_immediate_and_ai_completion_is_write_once(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = uuid4()
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"first\n",), sealed_at=now)
        first_manifest = _render_manifest(generation_id)
        first_manifest["first_user_message_preview"] = "[Image #1]\n\nWhy is OpenCode stuck on naming sessions and how do we fix it?"
        first.update(render_state="ready", render_manifest=first_manifest)
        await client.call("storage.raw_object.commit.v2", first)

        stored = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert stored["session"]["summary_title"] == "Why is OpenCode stuck on naming…"
        assert stored["session"]["anchor_title"] is None

        candidates = await client.call("storage.session.title.candidates.v2", {"limit": 10})
        assert [row["session_id"] for row in candidates["sessions"]] == [str(session_id)]

        exempted = await client.call(
            "storage.session.title.fail.v2",
            {
                "session_id": str(session_id),
                "reason": "no_meaningful_user_text",
                "failed_at": now.isoformat(),
            },
        )
        assert exempted["changed"] is True
        assert exempted["retry_at"] is None

        completed = await client.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "Repair OpenCode Session Naming", "completed_at": now.isoformat()},
        )
        assert completed["changed"] is True

        second = _raw_params(epoch=epoch, session_id=session_id, start=6, end=13, records=(b"second\n",), sealed_at=now)
        second_manifest = _render_manifest(generation_id, seed=b"second-render", position=6)
        second_manifest["first_user_message_preview"] = "A later message must not rename the session"
        second.update(render_state="ready", render_manifest=second_manifest)
        await client.call("storage.raw_object.commit.v2", second)

        stored = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert stored["session"]["anchor_title"] == "Repair OpenCode Session Naming"
        assert stored["session"]["summary_title"] == "Repair OpenCode Session Naming"

        replay = await client.call(
            "storage.session.title.complete.v2",
            {"session_id": str(session_id), "title": "Wrong Later Title", "completed_at": now.isoformat()},
        )
        assert replay["changed"] is False
        stored = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert stored["session"]["anchor_title"] == "Repair OpenCode Session Naming"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_claude_title_candidates_wait_for_semantic_repair(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    render = _render_manifest(generation_id, source_epoch=epoch, provider="claude")
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=1,
            records=(b"provider command\n",),
            sealed_at=now,
            provider="claude",
        )
        raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        pending = await client.call("storage.session.title.candidates.v2", {"limit": 10})
        assert pending["sessions"] == []

        await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": render["object_id"],
                        "event_count": 1,
                        "user_messages": 1,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": "Build it",
                        "last_visible_text_preview": "Build it",
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        ready = await client.call("storage.session.title.candidates.v2", {"limit": 10})
        assert [row["session_id"] for row in ready["sessions"]] == [str(session_id)]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_claude_effort_then_real_prompt_reaches_title_generation(daemon_paths):
    """A native /effort record stays raw while the following prompt titles the session."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    command = "<command-name>/effort</command-name><command-args>high</command-args>"
    command_output = "<local-command-stdout>Set effort level to high</local-command-stdout>"
    prompt = "Recover the missing final message from the overnight session"
    render_spec = RenderObjectSpec(
        session_id=session_id,
        render_generation=generation_id,
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=epoch,
        source_envelope_id="a" * 64,
        records=(
            RenderRecord(
                event_id="effort-command",
                order_time_us=1_700_000_000_000_000,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text=command,
                interaction_kind="local_control",
            ),
            RenderRecord(
                event_id="effort-output",
                order_time_us=1_700_000_000_000_001,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text=command_output,
                interaction_kind="local_control_output",
            ),
            RenderRecord(
                event_id="real-prompt",
                order_time_us=1_700_000_000_000_002,
                source_position=2,
                event_subordinal=0,
                role="user",
                content_text=prompt,
                interaction_kind="durable_user_message",
            ),
        ),
    )
    aggregate = aggregate_render_object(render_spec)
    render = _render_manifest(generation_id, source_epoch=epoch, provider="claude")
    render.update(
        event_count=len(render_spec.records),
        user_messages=aggregate["user_messages"],
        assistant_messages=aggregate["assistant_messages"],
        tool_calls=aggregate["tool_calls"],
        first_order_key=aggregate["first_order_key"],
        last_order_key=aggregate["last_order_key"],
        first_user_message_preview=aggregate["first_user_message_preview"],
        last_visible_text_preview=aggregate["last_visible_text_preview"],
        semantic_projection_version=1,
    )
    raw_records = tuple(
        (
            json.dumps(
                {"type": "user", "message": {"role": "user", "content": content}},
                separators=(",", ":"),
            ).encode()
            + b"\n"
        )
        for content in (command, command_output, prompt)
    )

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=sum(len(record) for record in raw_records),
            records=raw_records,
            sealed_at=now,
            provider="claude",
        )
        raw.update(render_state="ready", render_manifest=render, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", raw)

        assert (await client.call("storage.session.title.candidates.v2", {"limit": 10}))["sessions"] == []

        await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": render["object_id"],
                        "event_count": len(render_spec.records),
                        "user_messages": aggregate["user_messages"],
                        "assistant_messages": aggregate["assistant_messages"],
                        "tool_calls": aggregate["tool_calls"],
                        "abandoned_events": aggregate["abandoned_events"],
                        "first_user_message_preview": aggregate["first_user_message_preview"],
                        "last_visible_text_preview": aggregate["last_visible_text_preview"],
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        candidates = await client.call("storage.session.title.candidates.v2", {"limit": 10})
        assert candidates["sessions"] == [
            {
                "session_id": str(session_id),
                "first_user_message": prompt,
                "provider": "claude",
                "project": "longhouse",
                "git_branch": "main",
                "machine_id": "cinder",
                "attempt_count": 0,
                "canonical_title_eligible": True,
            }
        ]
        assert candidates["sessions"][0]["first_user_message"] != "Effort level settings"

        completed = await client.call(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": "Recover the missing final message",
                "completed_at": (now + timedelta(seconds=2)).isoformat(),
            },
        )
        assert completed["changed"] is True
        stored = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert stored["session"]["anchor_title"] == "Recover the missing final message"
        assert stored["session"]["summary_title"] == "Recover the missing final message"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_storage_session_delete_fences_replay_retires_manifests_and_queues_search_cleanup(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = uuid4()
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        media_hash = "e" * 64
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id),
            projectors=["search-v2"],
            media_refs=[
                {
                    "media_hash": media_hash,
                    "source_position": 0,
                    "ref_key": "missing:0",
                    "availability": "missing",
                }
            ],
        )
        committed = await client.call("storage.raw_object.commit.v2", raw)
        visible_media = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": str(session_id), "owner_id": "42", "limit": 10},
        )
        assert visible_media["found"] is True
        deletion_id = str(uuid4())
        deleted = await client.call(
            "storage.session.delete.v2",
            {
                "session_id": str(session_id),
                "deletion_id": deletion_id,
                "reason": "user_requested",
                "deleted_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        assert deleted["changed"] is True
        assert deleted["retired_raw_objects"] == 1
        assert deleted["retired_render_objects"] == 1
        replay = await client.call(
            "storage.session.delete.v2",
            {
                "session_id": str(session_id),
                "deletion_id": deletion_id,
                "reason": "user_requested",
                "deleted_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        assert replay["changed"] is False and replay["exact_replay"] is True

        deleted_media = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": str(session_id), "owner_id": "42", "limit": 10},
        )
        assert deleted_media["found"] is False

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["deleted"] is True
        existence = await client.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [committed["receipt"]["envelope_id"]]},
        )
        assert existence["objects"][0]["state"] == "deleted"
        cleanup_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=2)).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert cleanup_claim["claimed"][0]["session_id"] == str(session_id)
        assert cleanup_claim["claimed"][0]["claimed_revision"] == deleted["deletion_revision"]

        with pytest.raises(CatalogRemoteError) as resurrection:
            await client.call("storage.raw_object.commit.v2", raw)
        assert resurrection.value.code == "session_deleted"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_expired_projector_lease_is_reclaimed_with_a_recorded_reason(daemon_paths):
    """A pass that runs past its lease must leave evidence when it is taken over.

    Reclaiming an expired lease used to overwrite the row silently, so a
    projector that could not finish a session inside its lease was re-claimed
    and abandoned on every tick while every observable field still read
    "idle, zero failures". The only way to notice was to query the projector
    table on the live host, which is exactly how this was eventually found.
    """

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        params = _raw_params(epoch=uuid4(), session_id=session_id, start=0, end=6, records=(b"work\n",), sealed_at=now)
        params.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"lease"),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", params)

        first = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "worker-that-stalls",
                "claim_token": str(uuid4()),
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        assert [row["session_id"] for row in first["claimed"]] == [str(session_id)]

        # The pass never completes. A later tick finds the lease expired.
        second = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "worker-taking-over",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=120)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        reclaimed = second["claimed"]
        assert [row["session_id"] for row in reclaimed] == [str(session_id)]
        # The takeover is on the record, and repeated abandonment now shows up
        # as a rising failure count rather than a permanently pristine row.
        assert reclaimed[0]["last_error_code"] == "claim_lease_expired"
        assert reclaimed[0]["failure_count"] == 1
        assert "worker-that-stalls" in reclaimed[0]["last_error_message"]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_recall_projectors_claim_oldest_lag_before_hotter_revision(daemon_paths):
    """Live ingest must not starve the stable corpus behind a coverage gate."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    # Make lexical UUID order oppose age order so the test catches a fallback
    # to session-id ordering in either projector.
    stable_session = UUID("ffffffff-ffff-4fff-8fff-ffffffffffff")
    hot_session = UUID("00000000-0000-4000-8000-000000000001")
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        stable = _raw_params(
            epoch=uuid4(),
            session_id=stable_session,
            start=0,
            end=6,
            records=(b"stable backlog\n",),
            sealed_at=now,
        )
        stable.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"stable-backlog"),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", stable)

        hot_epoch = uuid4()
        hot = _raw_params(
            epoch=hot_epoch,
            session_id=hot_session,
            start=0,
            end=6,
            records=(b"new live revision\n",),
            sealed_at=now + timedelta(seconds=1),
            opaque_source_id="hot-history.jsonl",
        )
        hot.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(),
                seed=b"hot-revision",
                opaque_source_id="hot-history.jsonl",
                source_epoch=hot_epoch,
            ),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", hot)

        claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=2)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        assert [row["session_id"] for row in claim["claimed"]] == [str(stable_session)]
        stable_revision = int(claim["claimed"][0]["claimed_revision"])
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": "search-v2",
                "session_id": str(stable_session),
                "claim_token": claim["claimed"][0]["claim_token"],
                "completed_revision": stable_revision,
                "completed_at": (now + timedelta(seconds=2)).isoformat(),
            },
        )
        hot_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=3)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        assert [row["session_id"] for row in hot_claim["claimed"]] == [str(hot_session)]
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": "search-v2",
                "session_id": str(hot_session),
                "claim_token": hot_claim["claimed"][0]["claim_token"],
                "completed_revision": int(hot_claim["claimed"][0]["claimed_revision"]),
                "completed_at": (now + timedelta(seconds=3)).isoformat(),
            },
        )

        embedding_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": EMBEDDING_PROJECTOR_ID,
                "worker_id": "embedding-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=4)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        assert [row["session_id"] for row in embedding_claim["claimed"]] == [str(stable_session)]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_render_object_projection_pages_are_frozen_at_claimed_revision(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        first.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"first", position=0),
            projectors=["search-v2"],
        )
        first_commit = await client.call("storage.raw_object.commit.v2", first)
        first_revision = first_commit["receipt"]["commit_seq"]

        second = _raw_params(epoch=epoch, session_id=session_id, start=6, end=12, records=(b"world\n",), sealed_at=now)
        second.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"second", position=6),
            projectors=["search-v2"],
        )
        second_commit = await client.call("storage.raw_object.commit.v2", second)
        second_revision = second_commit["receipt"]["commit_seq"]

        frozen = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": None,
                "snapshot_revision": int(first_revision),
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert frozen["generation_id"] == str(generation_id)
        assert frozen["snapshot_object_count"] == 1
        assert frozen["snapshot_event_count"] == 1
        assert [row["source_envelope_id"] for row in frozen["objects"]] == [first["envelope_id"]]

        first_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(second_revision),
                "after_object_id": None,
                "limit": 1,
            },
        )
        assert first_page["snapshot_object_count"] == 2
        assert first_page["snapshot_event_count"] == 2
        assert first_page["has_more"] is True
        second_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(second_revision),
                "after_object_id": first_page["objects"][-1]["object_id"],
                "limit": 1,
            },
        )
        assert second_page["has_more"] is False
        assert {first_page["objects"][0]["object_id"], second_page["objects"][0]["object_id"]} == {
            first["render_manifest"]["object_id"],
            second["render_manifest"]["object_id"],
        }
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_semantic_repair_revision_keeps_next_render_object_page_visible(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"first\n",), sealed_at=now)
        first.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"first", position=0),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", first)
        second = _raw_params(epoch=epoch, session_id=session_id, start=6, end=12, records=(b"second\n",), sealed_at=now)
        second.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"second", position=6),
            projectors=["search-v2"],
        )
        committed = await client.call("storage.raw_object.commit.v2", second)
        snapshot_revision = int(committed["receipt"]["commit_seq"])

        first_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": snapshot_revision,
                "after_object_id": None,
                "limit": 1,
            },
        )
        first_object = first_page["objects"][0]
        second_object_id = (
            first["render_manifest"]["object_id"]
            if first_object["object_id"] == second["render_manifest"]["object_id"]
            else second["render_manifest"]["object_id"]
        )
        repaired = await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": first_object["object_id"],
                        "event_count": first_object["event_count"],
                        "user_messages": 1,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": "Repaired first",
                        "last_visible_text_preview": "Repaired first",
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        assert int(repaired["commit_seq"]) > snapshot_revision

        second_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(repaired["commit_seq"]),
                "after_object_id": first_object["object_id"],
                "limit": 1,
            },
        )
        assert second_page["snapshot_object_count"] == 2
        assert [row["object_id"] for row in second_page["objects"]] == [second_object_id]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_source_epoch_replacement_retires_only_superseded_membership(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    old_epoch = uuid4()
    side_epoch = uuid4()
    replacement_epoch = uuid4()
    session_id = uuid4()
    generation_id = uuid4()
    missing_hash = "d" * 64
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        old = _raw_params(
            epoch=old_epoch,
            session_id=session_id,
            start=0,
            end=4,
            records=(b"old\n",),
            sealed_at=now,
        )
        old.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"old", source_epoch=old_epoch),
            projectors=["search-v2"],
            media_refs=[
                {
                    "media_hash": missing_hash,
                    "source_position": 0,
                    "ref_key": "missing:0",
                    "availability": "missing",
                }
            ],
        )
        old_commit = await client.call("storage.raw_object.commit.v2", old)

        side = _raw_params(
            epoch=side_epoch,
            session_id=session_id,
            start=0,
            end=5,
            records=(b"side\n",),
            sealed_at=now,
            opaque_source_id="side.jsonl",
        )
        side.update(
            render_state="ready",
            render_manifest=_render_manifest(
                generation_id,
                seed=b"side",
                opaque_source_id="side.jsonl",
                source_epoch=side_epoch,
            ),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", side)

        replacement = _raw_params(
            epoch=replacement_epoch,
            predecessor=old_epoch,
            session_id=session_id,
            start=0,
            end=4,
            records=(b"new\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        replacement.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, seed=b"new", source_epoch=replacement_epoch),
            projectors=["search-v2"],
        )
        replacement_commit = await client.call("storage.raw_object.commit.v2", replacement)

        historical_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(old_commit["receipt"]["commit_seq"]),
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert [row["source_envelope_id"] for row in historical_page["objects"]] == [old["envelope_id"]]

        raw_manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        assert {row["envelope_id"] for row in raw_manifest["objects"]} == {
            side["envelope_id"],
            replacement["envelope_id"],
        }
        render_page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(generation_id),
                "snapshot_revision": int(replacement_commit["receipt"]["commit_seq"]),
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert render_page["snapshot_object_count"] == 2
        assert render_page["snapshot_event_count"] == 2
        assert {row["source_envelope_id"] for row in render_page["objects"]} == {
            side["envelope_id"],
            replacement["envelope_id"],
        }
        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["user_messages"] == 2
        assert session["session"]["media_state"] == "complete"
        assert session["session"]["missing_media_hashes"] == []
        media = await client.call(
            "storage.media.read.v2",
            {"media_hash": missing_hash, "session_id": str(session_id), "owner_id": "42", "limit": 10},
        )
        assert media["found"] is False
        with pytest.raises(CatalogRemoteError) as stale_retry:
            await client.call("storage.raw_object.commit.v2", old)
        assert stale_retry.value.code == "source_epoch_conflict"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_raw_receipt_derives_explicit_missing_media_and_records_envelope_ref(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    media_hash = "d" * 64
    raw = _raw_params(
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-523456789abc"),
        session_id=session_id,
        start=0,
        end=6,
        records=(b"hello\n",),
        sealed_at=now,
    )
    raw["media_refs"] = [
        {
            "media_hash": media_hash,
            "source_position": 0,
            "ref_key": "external-reference:0",
            "availability": "missing",
        }
    ]
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        committed = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["receipt"]["media_state"] == "missing"
        assert committed["receipt"]["missing_media_hashes"] == [media_hash]
        replay = await client.call("storage.raw_object.commit.v2", raw)
        assert replay["exact_replay"] is True
        assert replay["receipt"] == committed["receipt"]

        manifest = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": str(session_id), "owner_id": "42", "limit": 10},
        )
        assert manifest["media"]["state"] == "missing"
        assert manifest["refs"][0]["envelope_id"] == raw["envelope_id"]

        drift = {**raw, "media_refs": []}
        with pytest.raises(CatalogRemoteError) as conflict:
            await client.call("storage.raw_object.commit.v2", drift)
        assert conflict.value.code == "source_epoch_conflict"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_source_epoch_rebind_moves_visibility_to_managed_session(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    parsed_session_id = uuid4()
    managed_session_id = uuid4()
    parsed_epoch = uuid4()
    managed_epoch = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        parsed = _raw_params(
            epoch=parsed_epoch,
            session_id=parsed_session_id,
            start=0,
            end=4,
            records=(b"old\n",),
            sealed_at=now,
        )
        await client.call("storage.raw_object.commit.v2", parsed)

        managed = _raw_params(
            epoch=managed_epoch,
            predecessor=parsed_epoch,
            session_id=managed_session_id,
            start=0,
            end=4,
            records=(b"old\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        await client.call("storage.raw_object.commit.v2", managed)

        timeline = await client.call(
            "storage.session.timeline.list.v2",
            {
                "owner_id": "42",
                "before_last_activity_at": None,
                "before_session_id": None,
                "project": None,
                "provider": None,
                "include_test": False,
                "limit": 100,
            },
        )
        assert [row["session_id"] for row in timeline["sessions"]] == [str(managed_session_id)]

        parsed_manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(parsed_session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        managed_manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(managed_session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        assert parsed_manifest["objects"] == []
        assert [row["envelope_id"] for row in managed_manifest["objects"]] == [managed["envelope_id"]]
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_session_accepts_native_source_after_machine_rename(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        before_rename = _raw_params(
            epoch=uuid4(),
            session_id=session_id,
            start=0,
            end=4,
            records=(b"old\n",),
            sealed_at=now,
            opaque_source_id="old-machine.jsonl",
            machine_id="shipper-laptop",
        )
        after_rename = _raw_params(
            epoch=uuid4(),
            session_id=session_id,
            start=0,
            end=4,
            records=(b"new\n",),
            sealed_at=now + timedelta(seconds=1),
            opaque_source_id="current-machine.jsonl",
            machine_id="cinder",
        )

        await client.call("storage.raw_object.commit.v2", before_rename)
        await client.call("storage.raw_object.commit.v2", after_rename)

        manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        assert {row["machine_id"] for row in manifest["objects"]} == {"shipper-laptop", "cinder"}
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_source_epoch_precheck_is_read_only_and_matches_the_writer_rule(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    open_epoch, other_epoch, session_id = uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    identity = {
        "tenant_id": "tenant-a",
        "machine_id": "cinder",
        "provider": "codex",
        "opaque_source_id": "history.jsonl",
        "session_id": str(session_id),
    }

    async def precheck(epoch, predecessor=None, **override):
        return await client.call(
            "storage.source_epoch.precheck.v2",
            {**identity, **override, "source_epoch": str(epoch), "predecessor_source_epoch": predecessor},
        )

    try:
        assert (await precheck(open_epoch))["source_epoch_conflict"] is False  # nothing open yet
        await client.call("storage.source_epoch.open.v2", _epoch_params(epoch=open_epoch, opened_at=now))
        # Startup repair writes on its own schedule; let it finish so only this test's calls are counted.
        await daemon._projector_repair_task
        writer_before = daemon._writer_stats.snapshot()["labels"]

        with pytest.raises(CatalogRemoteError) as initial:
            await precheck(other_epoch)
        assert initial.value.code == "source_epoch_conflict"
        assert initial.value.details == {
            "reason": "another_epoch_is_already_open_for_this_source",
            "open_source_epochs": [str(open_epoch)],
        }
        with pytest.raises(CatalogRemoteError) as wrong_predecessor:
            await precheck(other_epoch, str(uuid4()))
        assert wrong_predecessor.value.details["reason"] == "predecessor_not_open_for_this_identity"

        # The open epoch itself, its proper successor and another source are not refused here.
        assert (await precheck(open_epoch))["source_epoch_conflict"] is False
        assert (await precheck(other_epoch, str(open_epoch)))["source_epoch_conflict"] is False
        assert (await precheck(other_epoch, opaque_source_id="elsewhere.jsonl"))["source_epoch_conflict"] is False

        # The writer's own verdict for the same envelope is the same reason.
        with pytest.raises(CatalogRemoteError) as writer:
            await client.call(
                "storage.raw_object.commit.v2",
                _raw_params(epoch=other_epoch, session_id=session_id, start=0, end=4, records=(b"abc\n",), sealed_at=now),
            )
        assert writer.value.details == initial.value.details

        labels = daemon._writer_stats.snapshot()["labels"]
        assert {label: row["n"] for label, row in labels.items() if label != "commit_raw_object"} == {
            label: row["n"] for label, row in writer_before.items()
        }
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_source_epoch_raw_manifest_is_idempotent_ordered_and_overlap_safe(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    next_epoch = uuid4()
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        opened = await client.call("storage.source_epoch.open.v2", _epoch_params(epoch=epoch, opened_at=now))
        replay_open = await client.call("storage.source_epoch.open.v2", _epoch_params(epoch=epoch, opened_at=now))
        assert opened["created"] is True and opened["commit_seq"] == "1"
        assert replay_open["exact_replay"] is True and replay_open["commit_seq"] == "1"

        missing_predecessor = uuid4()
        missing_predecessor_raw = _raw_params(
            epoch=uuid4(),
            predecessor=missing_predecessor,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"orphan\n",),
            sealed_at=now,
            opaque_source_id="missing-predecessor.jsonl",
        )
        with pytest.raises(CatalogRemoteError) as missing_predecessor_error:
            await client.call("storage.raw_object.commit.v2", missing_predecessor_raw)
        assert missing_predecessor_error.value.details == {
            "reason": "predecessor_not_open_for_this_identity",
            "predecessor_exists": False,
            "expected_predecessor": str(missing_predecessor),
            "open_source_epochs": [],
        }

        # Same refusal against an identity that has an open epoch: it names it,
        # so a shipper whose registry was lost can adopt it instead of stalling.
        unknown_predecessor = uuid4()
        with pytest.raises(CatalogRemoteError) as unknown_predecessor_error:
            await client.call(
                "storage.raw_object.commit.v2",
                _raw_params(
                    epoch=uuid4(),
                    predecessor=unknown_predecessor,
                    session_id=session_id,
                    start=0,
                    end=6,
                    records=(b"orphan\n",),
                    sealed_at=now,
                ),
            )
        assert unknown_predecessor_error.value.details == {
            "reason": "predecessor_not_open_for_this_identity",
            "predecessor_exists": False,
            "expected_predecessor": str(unknown_predecessor),
            "open_source_epochs": [str(epoch)],
        }

        raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"hello\n",),
            sealed_at=now,
        )
        committed = await client.call("storage.raw_object.commit.v2", raw)
        replay = await client.call("storage.raw_object.commit.v2", raw)
        assert committed["created"] is True and committed["receipt"]["commit_seq"] == "2"
        assert replay["exact_replay"] is True and replay["receipt"] == committed["receipt"]
        assert committed["receipt"]["raw_state"] == "durable"

        storage_session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert storage_session["found"] is True
        assert storage_session["session"]["project"] == "longhouse"
        assert storage_session["session"]["raw_state"] == "durable"
        assert storage_session["session"]["transcript_revision"] == committed["receipt"]["commit_seq"]

        session_manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(session_id), "owner_id": "42", "after_source_key": None, "limit": 100},
        )
        assert session_manifest["found"] is True
        assert session_manifest["objects"][0]["object_path"] == raw["object_path"]
        assert session_manifest["objects"][0]["source_epoch"] == str(epoch)
        raw_row = session_manifest["objects"][0]
        after_source_key = json.dumps(
            [
                raw_row["machine_id"],
                raw_row["provider"],
                raw_row["opaque_source_id"],
                raw_row["source_epoch"],
                f"{int(raw_row['range_start']):020d}",
                raw_row["envelope_id"],
            ],
            separators=(",", ":"),
        )
        exhausted_raw = await client.call(
            "storage.session.raw_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "after_source_key": after_source_key,
                "limit": 100,
            },
        )
        assert exhausted_raw["objects"] == []

        projector_lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": "render-v2", "after_session_id": None, "limit": 100},
        )
        assert projector_lag["states"][0]["session_id"] == str(session_id)
        assert projector_lag["states"][0]["desired_revision"] == committed["receipt"]["commit_seq"]
        assert projector_lag["lag_count"] == 1
        assert projector_lag["indexed_through"] == str(int(committed["receipt"]["commit_seq"]) - 1)

        derived_drift = {
            **raw,
            "object_path": f"compacted/{raw['object_hash']}.zst",
            "render_state": "failed",
        }
        replay_after_drift = await client.call("storage.raw_object.commit.v2", derived_drift)
        assert replay_after_drift["exact_replay"] is True
        assert replay_after_drift["receipt"] == committed["receipt"]

        representation_drift = {
            **raw,
            "session_id": str(uuid4()),
            "object_hash": "f" * 64,
            "payload_hash": "e" * 64,
            "compressed_hash": "f" * 64,
            "object_path": f"raw/v2/ff/{'f' * 64}.zst",
            "uncompressed_size": raw["uncompressed_size"] + 10,
            "compressed_size": raw["compressed_size"] + 10,
            "sealed_at": (now.replace(microsecond=1)).isoformat(),
        }
        replay_after_representation_drift = await client.call(
            "storage.raw_object.commit.v2",
            representation_drift,
        )
        assert replay_after_representation_drift["exact_replay"] is True
        assert replay_after_representation_drift["receipt"] == committed["receipt"]

        exists = await client.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [raw["envelope_id"], "1" * 64]},
        )
        assert exists["objects"][0]["receipt"] == committed["receipt"]
        assert exists["objects"][1]["receipt"] is None

        existence = await client.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [raw["envelope_id"], "f" * 64]},
        )
        assert existence["commit_seq"] == "2"
        assert existence["objects"] == [
            {
                "envelope_id": raw["envelope_id"],
                "exists": True,
                "state": "durable",
                "object_hash": raw["object_hash"],
                "commit_seq": "2",
                "receipt": committed["receipt"],
            },
            {
                "envelope_id": "f" * 64,
                "exists": False,
                "state": "missing",
                "object_hash": None,
                "commit_seq": None,
                "receipt": None,
            },
        ]

        identity_mismatch = {**raw, "envelope_id": "0" * 64}
        with pytest.raises(CatalogRemoteError) as invalid_identity:
            await client.call("storage.raw_object.commit.v2", identity_mismatch)
        assert invalid_identity.value.code == "invalid_request"

        same_range_other_content = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"other\n",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as exact_conflict:
            await client.call("storage.raw_object.commit.v2", same_range_other_content)
        assert exact_conflict.value.code == "source_epoch_conflict"

        partial_overlap = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=5,
            end=8,
            records=(b"abc",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as overlap_conflict:
            await client.call("storage.raw_object.commit.v2", partial_overlap)
        assert overlap_conflict.value.code == "source_epoch_conflict"

        manifest = await client.call(
            "storage.source_epoch.manifest.v2",
            {"source_epoch": str(epoch), "after_position": None, "limit": 100},
        )
        assert manifest["commit_seq"] == "2"
        assert manifest["source_epoch"]["accepted_through"] == "6"
        assert manifest["source_epoch"]["object_count"] == 1
        assert [row["envelope_id"] for row in manifest["objects"]] == [raw["envelope_id"]]

        replacement = await client.call(
            "storage.source_epoch.open.v2",
            _epoch_params(epoch=next_epoch, opened_at=now, predecessor=epoch),
        )
        assert replacement["commit_seq"] == "3"
        old_manifest = await client.call(
            "storage.source_epoch.manifest.v2",
            {"source_epoch": str(epoch), "after_position": None, "limit": 100},
        )
        assert old_manifest["source_epoch"]["state"] == "closed"
        assert old_manifest["source_epoch"]["replaced_by_source_epoch"] == str(next_epoch)
        closed_epoch_raw = _raw_params(
            epoch=epoch,
            session_id=session_id,
            start=6,
            end=7,
            records=(b"c",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as closed_epoch:
            await client.call("storage.raw_object.commit.v2", closed_epoch_raw)
        assert closed_epoch.value.code == "source_epoch_conflict"

        contiguous = _raw_params(
            epoch=next_epoch,
            predecessor=epoch,
            session_id=session_id,
            start=6,
            end=7,
            records=(b"z",),
            sealed_at=now,
        )
        assert (await client.call("storage.raw_object.commit.v2", contiguous))["receipt"]["commit_seq"] == "4"
        high_start = (1 << 64) - 2
        high_raw = _raw_params(
            epoch=next_epoch,
            predecessor=epoch,
            session_id=session_id,
            start=high_start,
            end=high_start + 1,
            records=(b"x",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as gap_error:
            await client.call("storage.raw_object.commit.v2", high_raw)
        assert gap_error.value.code == "source_epoch_conflict"
        assert gap_error.value.details == {
            "reason": "range_gap",
            "accepted_through": "7",
            "requested_range_start": str(high_start),
            "requested_range_end": str(high_start + 1),
            "overlapping_envelope_ids": [],
        }
        out_of_order = _raw_params(
            epoch=next_epoch,
            session_id=session_id,
            start=6,
            end=7,
            records=(b"o",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as out_of_order_error:
            await client.call("storage.raw_object.commit.v2", out_of_order)
        assert out_of_order_error.value.code == "source_epoch_conflict"

        await client.close()
        await daemon.close()
        engine = create_catalog_engine(database_path)
        with engine.begin() as connection:
            connection.execute(
                LiveSourceEpoch.__table__.update()
                .where(LiveSourceEpoch.__table__.c.source_epoch == str(next_epoch))
                .values(accepted_through=f"{999:020d}")
            )
        engine.dispose()
        daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
        await daemon.start()
        client = CatalogClient(socket_path)
        high_manifest = await client.call(
            "storage.source_epoch.manifest.v2",
            {"source_epoch": str(next_epoch), "after_position": 0, "limit": 100},
        )
        assert high_manifest["objects"][0]["range_start"] == "6"
        assert high_manifest["source_epoch"]["accepted_through"] == "999"
        reclaimed = _raw_params(
            epoch=next_epoch,
            predecessor=epoch,
            session_id=session_id,
            start=7,
            end=8,
            records=(b"y",),
            sealed_at=now,
        )
        assert (await client.call("storage.raw_object.commit.v2", reclaimed))["created"] is True
        reclaimed_manifest = await client.call(
            "storage.source_epoch.manifest.v2",
            {"source_epoch": str(next_epoch), "after_position": 0, "limit": 100},
        )
        assert reclaimed_manifest["source_epoch"]["accepted_through"] == "8"
        assert (await client.call("ping.v2"))["commit_seq"] == "5"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_storage_health_reports_owner_freshness_without_legacy_database(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    raw = _raw_params(
        epoch=uuid4(),
        session_id=session_id,
        start=0,
        end=6,
        records=(b"hello\n",),
        sealed_at=now,
    )
    raw["media_refs"] = [
        {
            "media_hash": hashlib.sha256(b"missing").hexdigest(),
            "source_position": 0,
            "ref_key": "missing:0",
            "availability": "missing",
        }
    ]
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveHeartbeatStamp.__table__.insert().values(
                device_id="cinder",
                received_at=now,
                is_offline=0,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call("storage.raw_object.commit.v2", raw)
        health = await client.call("storage.health.v2", {"owner_id": "42"})
        assert health["session_count"] == 1
        assert health["last_session_at"] == now.isoformat()
        assert health["last_heartbeat_at"] == now.isoformat()
        assert health["media_repair_refs"] == 1
        assert health["media_repair_bytes"] == 0

        other_owner = await client.call("storage.health.v2", {"owner_id": "7"})
        assert other_owner["session_count"] == 0
        assert other_owner["last_session_at"] is None
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_raw_manifest_distinguishes_session_tombstone_from_retired_epoch(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    deleted_session = uuid4()
    epoch = uuid4()
    with engine.begin() as connection:
        connection.execute(
            LiveSessionTombstone.__table__.insert().values(
                session_id=str(deleted_session),
                deletion_revision=9,
                deleted_at=now,
                commit_seq=1,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call("storage.source_epoch.open.v2", _epoch_params(epoch=epoch, opened_at=now))
        deleted_raw = _raw_params(
            epoch=epoch,
            session_id=deleted_session,
            start=0,
            end=1,
            records=(b"x",),
            sealed_at=now,
        )
        with pytest.raises(CatalogRemoteError) as deleted:
            await client.call("storage.raw_object.commit.v2", deleted_raw)
        assert deleted.value.code == "session_deleted"
        assert deleted.value.details["deletion_revision"] == "9"

        live_raw = _raw_params(
            epoch=epoch,
            session_id=uuid4(),
            start=0,
            end=1,
            records=(b"y",),
            sealed_at=now,
        )
        await client.call("storage.raw_object.commit.v2", live_raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.begin() as connection:
        connection.execute(
            LiveRawObject.__table__.update()
            .where(LiveRawObject.envelope_id == live_raw["envelope_id"])
            .values(retired_at=now, retirement_revision=10)
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as retired:
            await client.call("storage.raw_object.commit.v2", live_raw)
        assert retired.value.code == "source_epoch_conflict"
    finally:
        await client.close()
        await daemon.close()


def test_storage_v2_tables_are_catalog_schema_owned(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    assert {
        "source_epochs",
        "raw_objects",
        "render_generations",
        "render_objects",
        "session_tombstones",
        "media_objects",
        "session_media_refs",
        "projector_state",
        "sessions",
    }.issubset(set(CatalogBase.metadata.tables))
    with engine.connect() as connection:
        table_names = {row[0] for row in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type='table'")}
    engine.dispose()
    assert set(CatalogBase.metadata.tables).issubset(table_names)


def test_storage_projector_registration_is_provider_specific():
    assert storage_projectors_for_provider("claude") == (
        SEMANTIC_PROJECTOR_ID,
        "search-v2",
        EMBEDDING_PROJECTOR_ID,
    )
    assert storage_projectors_for_provider("codex") == ("search-v2", EMBEDDING_PROJECTOR_ID)
    assert storage_projectors_for_provider(None) == ("search-v2", EMBEDDING_PROJECTOR_ID)


@pytest.mark.asyncio
async def test_startup_reaps_non_claude_semantic_debt_without_losing_claude_debt(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    identities = {"claude": (uuid4(), uuid4()), "codex": (uuid4(), uuid4())}
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for provider, (epoch, session_id) in identities.items():
            opaque_source_id = f"{provider}-history.jsonl"
            record = f"{provider}\n".encode()
            raw = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=0,
                end=len(record),
                records=(record,),
                sealed_at=now,
                provider=provider,
                opaque_source_id=opaque_source_id,
            )
            raw.update(
                render_state="ready",
                render_manifest=_render_manifest(
                    uuid4(),
                    seed=f"{provider}-render".encode(),
                    provider=provider,
                    source_epoch=epoch,
                    opaque_source_id=opaque_source_id,
                ),
                projectors=list(storage_projectors_for_provider("claude")),
            )
            await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    repaired = _repair_projector_ledger(engine)
    with engine.connect() as connection:
        rows = connection.exec_driver_sql("SELECT projector, session_id FROM projector_state ORDER BY projector, session_id").all()
    engine.dispose()

    by_session = {
        str(session_id): {str(row.projector) for row in rows if str(row.session_id) == str(session_id)}
        for _provider, (_epoch, session_id) in identities.items()
    }
    assert repaired["reaped_irrelevant_semantic"] == 1
    assert by_session[str(identities["claude"][1])] == set(storage_projectors_for_provider("claude"))
    assert by_session[str(identities["codex"][1])] == set(storage_projectors_for_provider("codex"))


def test_existing_v1_catalog_additively_creates_storage_v2_tables(daemon_paths):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        for table_name in CatalogBase.metadata.tables:
            connection.exec_driver_sql(f'DROP TABLE "{table_name}"')
        # Model a catalog from the preceding v2 build, before the additive
        # reducer marker and tables existed.
        connection.exec_driver_sql("UPDATE catalog_meta SET fact_reducer_generation = NULL")

    metadata = initialize_catalog_schema(engine)
    with engine.connect() as connection:
        table_names = {row[0] for row in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type='table'")}
        projector_indexes = {str(row[1]) for row in connection.exec_driver_sql("PRAGMA index_list('projector_state')")}
        active_claim_index = connection.exec_driver_sql(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'ix_projector_state_active_claim_order'"
        ).scalar_one()
        claim_plan = " ".join(
            str(row[3])
            for row in connection.exec_driver_sql(
                """
                EXPLAIN QUERY PLAN
                SELECT * FROM projector_state
                WHERE projector = 'search-v2'
                  AND desired_revision > completed_revision
                  AND (claim_expires_at IS NULL OR claim_expires_at <= CURRENT_TIMESTAMP)
                  AND (retry_at IS NULL OR retry_at <= CURRENT_TIMESTAMP)
                ORDER BY updated_at, session_id
                LIMIT 1
                """
            )
        )
    engine.dispose()

    assert metadata.schema_version == CATALOG_SCHEMA_VERSION
    assert set(CatalogBase.metadata.tables).issubset(table_names)
    assert "ix_projector_state_claim_order" in projector_indexes
    assert "ix_projector_state_active_claim_order" in projector_indexes
    assert "WHERE desired_revision > completed_revision" in active_claim_index
    assert "ix_projector_state_active_claim_order" in claim_plan


@pytest.mark.asyncio
async def test_active_embedding_projector_state_becomes_claimable_on_render_completion(daemon_paths):
    """Regression guard for a real bug: the embedding projector never got a
    projector_state row at all, because every site that creates/advances one
    was hardcoded to the literal string "search-v2". claim.v2 itself is
    generic across projector names, so a test that only mocks a claim
    response proves nothing about this -- it has to go through a real
    CatalogDaemon and the actual render-generation-completion write path.
    """
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=_render_manifest(generation_id), projectors=["search-v2", EMBEDDING_PROJECTOR_ID])
        committed = await client.call("storage.raw_object.commit.v2", raw)
        revision = committed["receipt"]["commit_seq"]

        search_token = str(uuid4())
        search_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": search_token,
                "now": (now + timedelta(seconds=1)).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert search_claim["claimed"][0]["session_id"] == str(session_id)
        assert search_claim["claimed"][0]["claimed_revision"] == revision
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": "search-v2",
                "session_id": str(session_id),
                "claim_token": search_token,
                "completed_revision": int(revision),
                "completed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )

        embeddings_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": EMBEDDING_PROJECTOR_ID,
                "worker_id": "embeddings-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=1)).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert embeddings_claim["claimed"], "the active embedding space must get its own claimable projector_state row"
        assert embeddings_claim["claimed"][0]["session_id"] == str(session_id)
        assert embeddings_claim["claimed"][0]["claimed_revision"] == revision

        # Model an existing catalog created before this projector identity was
        # introduced. Startup must synthesize the missing state or the bumped
        # projector will never see the historical corpus.
        engine = create_catalog_engine(database_path)
        with engine.begin() as connection:
            # Session metadata can advance after the render/search revision,
            # including a transition back to pending for semantic repair. A
            # newly introduced embedding projector must still mirror the
            # already-published search ledger and inherit its revision, not
            # this unrelated catalog commit sequence.
            connection.exec_driver_sql(
                "UPDATE sessions SET commit_seq = commit_seq + 10, render_state = 'pending' WHERE session_id = ?",
                (str(session_id),),
            )
            connection.exec_driver_sql(
                "DELETE FROM projector_state WHERE projector = ? AND session_id = ?",
                (EMBEDDING_PROJECTOR_ID, str(session_id)),
            )
        assert _repair_projector_ledger(engine)["inserted"] == 1
        with engine.connect() as connection:
            restored = connection.exec_driver_sql(
                "SELECT desired_revision, completed_revision, status FROM projector_state WHERE projector = ? AND session_id = ?",
                (EMBEDDING_PROJECTOR_ID, str(session_id)),
            ).one()
        engine.dispose()
        assert tuple(restored) == (int(revision), 0, "idle")

        engine = create_catalog_engine(database_path)
        with engine.begin() as connection:
            connection.exec_driver_sql(
                "UPDATE projector_state SET desired_revision = ?, claimed_revision = ?, claim_token = ?, "
                "worker_id = ?, status = 'failed', failure_count = 3, last_error_code = 'stale', "
                "last_error_message = 'stale revision', retry_at = ? "
                "WHERE projector = ? AND session_id = ?",
                (
                    int(revision) + 10,
                    int(revision) + 10,
                    str(uuid4()),
                    "stale-worker",
                    now + timedelta(minutes=5),
                    EMBEDDING_PROJECTOR_ID,
                    str(session_id),
                ),
            )
        repaired = _repair_projector_ledger(engine)
        assert repaired["aligned_embeddings"] == 1
        with engine.connect() as connection:
            aligned = connection.exec_driver_sql(
                "SELECT desired_revision, claimed_revision, claim_token, worker_id, status, "
                "failure_count, last_error_code, last_error_message, retry_at "
                "FROM projector_state WHERE projector = ? AND session_id = ?",
                (EMBEDDING_PROJECTOR_ID, str(session_id)),
            ).one()
        engine.dispose()
        assert tuple(aligned) == (int(revision), None, None, None, "idle", 0, None, None, None)
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_source_epoch_replacement_advances_retired_projectors(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    old_epoch = uuid4()
    new_epoch = uuid4()
    old_session = uuid4()
    new_session = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        old_raw = _raw_params(
            epoch=old_epoch,
            session_id=old_session,
            start=0,
            end=6,
            records=(b"old\n",),
            sealed_at=now,
        )
        old_raw.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"old-render", source_epoch=old_epoch),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        old_commit = await client.call("storage.raw_object.commit.v2", old_raw)

        replacement = _raw_params(
            epoch=new_epoch,
            predecessor=old_epoch,
            session_id=new_session,
            start=6,
            end=7,
            records=(b"new\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        replacement.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"new-render", source_epoch=new_epoch, position=6),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        replaced = await client.call("storage.raw_object.commit.v2", replacement)
        assert int(replaced["receipt"]["commit_seq"]) > int(old_commit["receipt"]["commit_seq"])

        engine = create_catalog_engine(database_path)
        with engine.connect() as connection:
            retired = connection.exec_driver_sql(
                "SELECT render_state, commit_seq FROM sessions WHERE session_id = ?",
                (str(old_session),),
            ).one()
            states = connection.exec_driver_sql(
                "SELECT projector, desired_revision, claim_token, status FROM projector_state WHERE session_id = ? ORDER BY projector",
                (str(old_session),),
            ).all()
        assert retired[0] == "retired"
        assert all(row[1] == retired[1] and row[2] is None and row[3] == "idle" for row in states)

        with engine.begin() as connection:
            connection.exec_driver_sql(
                "UPDATE sessions SET hidden_from_default_timeline = 0 WHERE session_id = ?",
                (str(old_session),),
            )
        reconciled = CatalogStore(engine).reconcile_all_session_visibility(
            apply=True,
            observed_at=now + timedelta(seconds=3),
        )
        assert str(old_session) in reconciled["actionable_session_ids"]
        assert reconciled["reason_counts"]["retired_source"] == 1
        with Session(engine) as db:
            assert db.get(StorageSession, str(old_session)).hidden_from_default_timeline == 1

        with engine.begin() as connection:
            connection.exec_driver_sql(
                "UPDATE sessions SET hidden_from_default_timeline = 0 WHERE session_id = ?",
                (str(old_session),),
            )
        single = CatalogStore(engine).reconcile_session_visibility(
            session_id=str(old_session),
            system_hidden=False,
            observed_at=now + timedelta(seconds=4),
        )
        assert single["system_hidden"] is True
        retired_commit_seq = int(single["commit_seq"])
        with Session(engine) as db:
            assert db.get(StorageSession, str(old_session)).hidden_from_default_timeline == 1

        # Startup repair must also heal sessions retired before this invariant
        # was introduced, including stale claims stuck on the old snapshot.
        with engine.begin() as connection:
            connection.exec_driver_sql(
                "UPDATE projector_state SET desired_revision = ?, claimed_revision = ?, claim_token = ?, "
                "worker_id = ?, claim_expires_at = ?, status = ?, retry_at = ? WHERE session_id = ?",
                (
                    int(old_commit["receipt"]["commit_seq"]),
                    int(old_commit["receipt"]["commit_seq"]),
                    "stale-claim",
                    "dead-worker",
                    now + timedelta(minutes=5),
                    "retry",
                    now + timedelta(minutes=5),
                    str(old_session),
                ),
            )
        assert _repair_projector_ledger(engine)["advanced_retired"] == 2
        with engine.connect() as connection:
            repaired_states = connection.exec_driver_sql(
                "SELECT desired_revision, claimed_revision, claim_token, worker_id, claim_expires_at, status, retry_at "
                "FROM projector_state WHERE session_id = ?",
                (str(old_session),),
            ).all()
        engine.dispose()
        assert all(
            row[0] == retired_commit_seq
            and row[1] is None
            and row[2] is None
            and row[3] is None
            and row[4] is None
            and row[5] == "idle"
            and row[6] is None
            for row in repaired_states
        )

        page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(old_session),
                "generation_id": None,
                "snapshot_revision": int(retired[1]),
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert page["found"] is True
        assert page["retired"] is True
        assert page["objects"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_legacy_twin_retirement_requires_a_native_twin_and_keeps_raw_objects(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    legacy_session, native_session, other_provider, late_native = uuid4(), uuid4(), uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:

        async def commit(session_id, records, *, provenance, opaque, seed, provider="codex", offset=0):
            epoch = uuid4()
            params = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=0,
                end=sum(len(record) for record in records),
                records=records,
                sealed_at=now + timedelta(seconds=offset),
                opaque_source_id=opaque,
                provider=provider,
            )
            params.update(
                provenance_kind=provenance,
                render_state="ready",
                render_manifest=_render_manifest(uuid4(), seed=seed, source_epoch=epoch, opaque_source_id=opaque, provider=provider),
                projectors=["search-v2"],
            )
            await client.call("storage.raw_object.commit.v2", params)

        await commit(legacy_session, (b"legacy\n",), provenance="legacy_normalized_event", opaque="legacy-events", seed=b"legacy-render")
        await commit(native_session, (b"native\n",), provenance="native", opaque="history.jsonl", seed=b"native-render", offset=1)
        await commit(
            other_provider, (b"other\n",), provenance="native", opaque="other.jsonl", seed=b"other-render", provider="claude", offset=2
        )
        await commit(late_native, (b"late\n",), provenance="native", opaque="late.jsonl", seed=b"late-render", offset=600)

        def retire(session_id, twin_id, offset):
            return client.call(
                "storage.session.legacy_twin.retire.v2",
                {
                    "session_id": str(session_id),
                    "twin_session_id": str(twin_id),
                    "window_seconds": 120,
                    "observed_at": (now + timedelta(seconds=offset)).isoformat(),
                },
            )

        # The native copy is never the one retired, and a twin must match provider and machine.
        for session_id, twin_id, reason in (
            (native_session, legacy_session, "active_nonlegacy_source_present"),
            (legacy_session, other_provider, "twin_identity_mismatch"),
            (legacy_session, legacy_session, "twin_is_session"),
            (legacy_session, late_native, "twin_outside_window"),
        ):
            with pytest.raises(CatalogRemoteError) as conflict:
                await retire(session_id, twin_id, 3)
            assert conflict.value.details == {"reason": reason}

        retired = await retire(legacy_session, native_session, 4)
        assert retired["changed"] is True
        assert retired["preserved_raw_objects"] == 1
        assert retired["retired_render_objects"] == 1

        legacy_row = (await client.call("storage.session.read.v2", {"session_id": str(legacy_session)}))["session"]
        assert legacy_row["render_state"] == "retired"
        assert legacy_row["raw_state"] == "durable"
        assert legacy_row["hidden_from_default_timeline"] is True
        native_row = (await client.call("storage.session.read.v2", {"session_id": str(native_session)}))["session"]
        assert native_row["render_state"] == "ready"
        assert native_row["hidden_from_default_timeline"] is False

        replay = await retire(legacy_session, native_session, 5)
        assert replay["changed"] is False
        assert replay["already_retired"] is True
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_relinked_legacy_reconciliation_requires_duplicate_proof_and_retires_projection(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    old_session, canonical_session = uuid4(), uuid4()
    legacy_epoch, native_epoch, replacement_epoch = uuid4(), uuid4(), uuid4()
    generation_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        legacy = _raw_params(
            epoch=legacy_epoch,
            session_id=old_session,
            start=0,
            end=6,
            records=(b"legacy\n",),
            sealed_at=now,
            opaque_source_id="legacy-source-lines",
        )
        legacy["provenance_kind"] = "legacy_source_lines"
        await client.call("storage.raw_object.commit.v2", legacy)

        native = _raw_params(
            epoch=native_epoch,
            session_id=old_session,
            start=0,
            end=6,
            records=(b"native\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        native.update(
            render_state="ready",
            render_manifest=_render_manifest(generation_id, source_epoch=native_epoch),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", native)

        replacement = _raw_params(
            epoch=replacement_epoch,
            predecessor=native_epoch,
            session_id=canonical_session,
            start=0,
            end=6,
            records=(b"native\n",),
            sealed_at=now + timedelta(seconds=2),
        )
        replacement.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"replacement-render", source_epoch=replacement_epoch),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", replacement)

        stale = await client.call("storage.session.read.v2", {"session_id": str(old_session)})
        assert stale["session"]["render_state"] == "ready"
        assert stale["session"]["current_render_generation"] == str(generation_id)

        repaired = await client.call(
            "storage.session.relinked_legacy.reconcile.v2",
            {"session_id": str(old_session), "observed_at": (now + timedelta(seconds=3)).isoformat()},
        )
        assert repaired["changed"] is True
        assert repaired["preserved_raw_objects"] == 1
        assert repaired["replacement_proofs"][0]["replacement_session_id"] == str(canonical_session)

        retired = await client.call("storage.session.read.v2", {"session_id": str(old_session)})
        assert retired["session"]["raw_state"] == "durable"
        assert retired["session"]["render_state"] == "retired"
        assert retired["session"]["hidden_from_default_timeline"] is True
        page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": str(old_session),
                "generation_id": None,
                "snapshot_revision": int(repaired["commit_seq"]),
                "after_object_id": None,
                "limit": 10,
            },
        )
        assert page["retired"] is True

        replay = await client.call(
            "storage.session.relinked_legacy.reconcile.v2",
            {"session_id": str(old_session), "observed_at": (now + timedelta(seconds=4)).isoformat()},
        )
        assert replay["changed"] is False
        assert replay["already_retired"] is True

        with pytest.raises(CatalogRemoteError) as current_conflict:
            await client.call(
                "storage.session.relinked_legacy.reconcile.v2",
                {"session_id": str(canonical_session), "observed_at": (now + timedelta(seconds=4)).isoformat()},
            )
        assert current_conflict.value.code == "conflict"
        assert current_conflict.value.details == {"reason": "current_generation_not_retired"}
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_restore_generation_requires_retired_current_and_durable_target(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id, replacement_session = uuid4(), uuid4()
    legacy_epoch, native_epoch, replacement_epoch = uuid4(), uuid4(), uuid4()
    legacy_generation, native_generation = uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        legacy = _raw_params(
            epoch=legacy_epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"legacy\n",),
            sealed_at=now,
            opaque_source_id="legacy-source-lines",
        )
        legacy.update(
            provenance_kind="legacy_source_lines",
            render_state="ready",
            render_manifest=_render_manifest(
                legacy_generation,
                seed=b"legacy-render",
                opaque_source_id="legacy-source-lines",
                source_epoch=legacy_epoch,
            ),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        legacy["render_manifest"]["parser_revision"] = "legacy-normalized-v1"
        await client.call("storage.raw_object.commit.v2", legacy)

        native = _raw_params(
            epoch=native_epoch,
            session_id=session_id,
            start=0,
            end=6,
            records=(b"native\n",),
            sealed_at=now + timedelta(seconds=1),
        )
        native.update(
            render_state="ready",
            render_manifest=_render_manifest(native_generation, seed=b"native-render", source_epoch=native_epoch),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", native)

        replacement = _raw_params(
            epoch=replacement_epoch,
            predecessor=native_epoch,
            session_id=replacement_session,
            start=0,
            end=6,
            records=(b"native\n",),
            sealed_at=now + timedelta(seconds=2),
        )
        replacement.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"replacement-render", source_epoch=replacement_epoch),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", replacement)

        restored = await client.call(
            "storage.session.render_generation.restore.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(legacy_generation),
                "observed_at": (now + timedelta(seconds=3)).isoformat(),
            },
        )
        assert restored["changed"] is True
        assert restored["object_count"] == 1
        assert restored["event_count"] == 1

        session = await client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert session["session"]["current_render_generation"] == str(legacy_generation)
        assert session["session"]["render_state"] == "ready"
        replay = await client.call(
            "storage.session.render_generation.restore.v2",
            {
                "session_id": str(session_id),
                "generation_id": str(legacy_generation),
                "observed_at": (now + timedelta(seconds=4)).isoformat(),
            },
        )
        assert replay["changed"] is False
        assert replay["already_current"] is True

        with pytest.raises(CatalogRemoteError) as retired_target:
            await client.call(
                "storage.session.render_generation.restore.v2",
                {
                    "session_id": str(session_id),
                    "generation_id": str(native_generation),
                    "observed_at": (now + timedelta(seconds=4)).isoformat(),
                },
            )
        assert retired_target.value.code == "conflict"
        assert retired_target.value.details == {"reason": "current_generation_still_durable"}
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_plain_fork_keeps_its_parent_edge_without_becoming_a_subagent(daemon_paths):
    """A branch records where it came from and still shows up.

    Codex marks a provider subagent and an ordinary fork with the same parent
    id, so the shipper sends a parent for both and distinguishes them with
    is_subagent. Catalogd used to persist the parent only inside the subagent
    branch, which meant a fork -- the thing session branching creates -- arrived
    with its lineage silently dropped. A parent pointer and a hidden worker are
    two different facts.
    """

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    fork_facts = {
        "is_subagent": False,
        "parent_provider_session_id": "codex-parent-thread",
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        epoch = uuid4()
        record = b"branch\n"
        raw = _raw_params(
            epoch=epoch,
            session_id=child_id,
            start=0,
            end=len(record),
            records=(record,),
            sealed_at=now,
            provider="codex",
            opaque_source_id="rollout-branch.jsonl",
            subagent=fork_facts,
        )
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(), source_epoch=epoch, seed=b"branch", opaque_source_id="rollout-branch.jsonl", provider="codex"
            ),
        )
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        session_row = db.get(StorageSession, str(child_id))
        assert session_row.subagent_parent_provider_session_id == "codex-parent-thread"
        # Not a worker, so not hidden: a branch is a session of its own.
        assert session_row.is_subagent == 0
        assert session_row.hidden_from_default_timeline == 0


@pytest.mark.asyncio
async def test_subagent_ingest_stays_hidden_across_reingest(daemon_paths):
    """A worker transcript must not land in the timeline as a session.

    The regression this guards is specific: the engine ships
    hidden_from_default_timeline=True, and the visibility recomputation used to
    overwrite it with "not hidden" because nothing on the storage-v2 path marked
    the primary thread as a subagent. A replay re-runs that recomputation, so
    hiding has to survive a second commit, not just the first.
    """

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    subagent_facts = {
        "is_subagent": True,
        "parent_provider_session_id": "claude-parent-1",
        "parent_tool_call_id": "toolu_parent_call",
        "workflow_run_id": "wf_test-run",
    }

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        epoch = uuid4()
        record = b"worker\n"
        raw = _raw_params(
            epoch=epoch,
            session_id=child_id,
            start=0,
            end=len(record),
            records=(record,),
            sealed_at=now,
            provider="claude",
            opaque_source_id="agent-child.jsonl",
            subagent=subagent_facts,
        )
        raw.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(), source_epoch=epoch, seed=b"worker", opaque_source_id="agent-child.jsonl", provider="claude"
            ),
        )
        await client.call("storage.raw_object.commit.v2", raw)

    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    store = CatalogStore(engine)
    with Session(engine) as db:
        session_row = db.get(StorageSession, str(child_id))
        assert session_row.hidden_from_default_timeline == 1
        assert session_row.is_subagent == 1
        assert session_row.subagent_parent_provider_session_id == "claude-parent-1"
        assert session_row.subagent_parent_tool_call_id == "toolu_parent_call"
        assert session_row.subagent_run_id == "wf_test-run"
        # The parent has not shipped, so the resolved edge stays open.
        assert session_row.subagent_parent_session_id is None

    # The visibility sweep recomputes from scratch for the whole corpus. It is
    # the same recomputation that overwrote the shipped fact at ingest, so a
    # worker it can still see is a worker that comes back to the timeline.
    applied = store.reconcile_all_session_visibility(apply=True, observed_at=now + timedelta(seconds=5))
    assert str(child_id) not in applied["actionable_session_ids"]
    with Session(engine) as db:
        assert db.get(StorageSession, str(child_id)).hidden_from_default_timeline == 1
    engine.dispose()


@pytest.mark.asyncio
async def test_late_parent_adopts_its_orphan_subagents(daemon_paths):
    """Workers routinely ship before the session that spawned them."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    parent_id = uuid4()
    parent_path = "/isolated/home/.local/share/omp/sessions/late-parent.jsonl"
    parent_source_id = f"path-sha256:{hashlib.sha256(parent_path.encode()).hexdigest()}"

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        child_epoch = uuid4()
        child = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=0,
            end=10,
            records=(b"worker",),
            sealed_at=now,
            provider="omp",
            opaque_source_id="path-sha256:late-child",
            subagent={
                "is_subagent": True,
                "parent_provider_session_id": parent_path,
                "parent_tool_call_id": "toolu_late",
                "workflow_run_id": None,
            },
        )
        child.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(), source_epoch=child_epoch, seed=b"child-render", opaque_source_id="path-sha256:late-child", provider="omp"
            ),
        )
        await client.call("storage.raw_object.commit.v2", child)

        parent_epoch = uuid4()
        parent = _raw_params(
            epoch=parent_epoch,
            session_id=parent_id,
            start=0,
            end=10,
            records=(b"parent",),
            sealed_at=now,
            provider="omp",
            opaque_source_id=parent_source_id,
            provider_session_id="omp-parent-late",
        )
        parent.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(), source_epoch=parent_epoch, seed=b"parent-render", opaque_source_id=parent_source_id, provider="omp"
            ),
        )
        await client.call("storage.raw_object.commit.v2", parent)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        child_row = db.get(StorageSession, str(child_id))
        assert child_row.subagent_parent_session_id == str(parent_id)
        assert child_row.hidden_from_default_timeline == 1
        # The parent is ordinary work and stays in the timeline.
        assert db.get(StorageSession, str(parent_id)).hidden_from_default_timeline == 0
    engine.dispose()


@pytest.mark.parametrize("child_first", [True, False])
@pytest.mark.asyncio
async def test_cold_shadow_native_parent_binding_without_live_aliases(daemon_paths, child_first):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id, child_id = uuid4(), uuid4()
    native_parent, native_child = "codex-shadow-parent", "codex-shadow-child"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        parent = _raw_params(
            epoch=uuid4(),
            session_id=parent_id,
            start=0,
            end=10,
            records=(b"parent",),
            sealed_at=now,
            opaque_source_id="path-sha256:cold-parent",
            provider_session_id=native_parent,
        )
        child = _raw_params(
            epoch=uuid4(),
            session_id=child_id,
            start=0,
            end=10,
            records=(b"child",),
            sealed_at=now,
            opaque_source_id="path-sha256:cold-child",
            provider_session_id=native_child,
            subagent={"is_subagent": True, "parent_provider_session_id": native_parent},
        )
        # The same native handle outside this owner/machine/provider scope
        # cannot make the authoritative same-scope source ambiguous.
        for field, value in (("owner_id", "other-owner"), ("machine_id", "other-machine"), ("provider", "omp")):
            foreign = _raw_params(
                epoch=uuid4(),
                session_id=uuid4(),
                start=0,
                end=10,
                records=(b"foreign-parent",),
                sealed_at=now,
                opaque_source_id=f"path-sha256:foreign-{field}",
                provider_session_id=native_parent,
                **({field: value} if field != "owner_id" else {}),
            )
            if field == "owner_id":
                foreign["owner_id"] = value
            await client.call("storage.raw_object.commit.v2", foreign)
        for raw in (child, parent) if child_first else (parent, child):
            await client.call("storage.raw_object.commit.v2", raw)
        graph = await client.call("session.subagents.list.v2", {"session_id": str(parent_id), "owner_id": "42"})
        assert [(row["session_id"], row["provider_session_id"]) for row in graph["children"]] == [(str(child_id), native_child)]
        resolved = await client.call("session.alias.resolve.v2", {"provider_session_id": native_child, "owner_id": 42})
        assert resolved["session_id"] == str(child_id)
    finally:
        await client.close()
        await daemon.close()
    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            row = db.get(StorageSession, str(child_id))
            assert row.subagent_parent_session_id == str(parent_id)
            assert row.provider_session_id == native_child
    finally:
        engine.dispose()


@pytest.mark.parametrize("child_first", [True, False])
@pytest.mark.asyncio
async def test_omp_absolute_parent_session_commits_in_both_arrival_orders(daemon_paths, child_first):
    """The real commit API resolves OMP parentSession in either arrival order."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    parent_id = uuid4()
    parent_path = "/isolated/home/.local/share/omp/sessions/parent-native.jsonl"
    parent_source_id = f"path-sha256:{hashlib.sha256(parent_path.encode()).hexdigest()}"

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        child_epoch = uuid4()
        child = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=0,
            end=10,
            records=(b"worker",),
            sealed_at=now,
            provider="omp",
            opaque_source_id="path-sha256:child-native",
            provider_session_id="omp-child-native",
            subagent={
                "is_subagent": True,
                "parent_provider_session_id": parent_path,
            },
        )
        child.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(),
                source_epoch=child_epoch,
                seed=b"omp-child-render",
                opaque_source_id="path-sha256:child-native",
                provider="omp",
            ),
        )
        unrelated_id = uuid4()
        unrelated_path = "/isolated/home/.local/share/omp/sessions/unrelated-parent.jsonl"
        unrelated = _raw_params(
            epoch=uuid4(),
            session_id=unrelated_id,
            start=0,
            end=10,
            records=(b"unrelated-worker",),
            sealed_at=now,
            provider="omp",
            opaque_source_id="path-sha256:unrelated-child",
            provider_session_id="omp-unrelated-child",
            subagent={
                "is_subagent": True,
                "parent_provider_session_id": unrelated_path,
            },
        )
        unrelated.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(),
                source_epoch=UUID(unrelated["source_epoch"]),
                seed=b"omp-unrelated-render",
                opaque_source_id="path-sha256:unrelated-child",
                provider="omp",
            ),
        )
        parent_epoch = uuid4()
        parent = _raw_params(
            epoch=parent_epoch,
            session_id=parent_id,
            start=0,
            end=10,
            records=(b"parent",),
            sealed_at=now,
            provider="omp",
            opaque_source_id=parent_source_id,
            provider_session_id="omp-parent-native",
        )
        parent.update(
            render_state="ready",
            render_manifest=_render_manifest(
                uuid4(),
                source_epoch=parent_epoch,
                seed=b"omp-parent-render",
                opaque_source_id=parent_source_id,
                provider="omp",
            ),
        )
        ordered = (child, unrelated, parent) if child_first else (parent, child, unrelated)
        for raw in ordered:
            await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        child_row = db.get(StorageSession, str(child_id))
        assert child_row.subagent_parent_session_id == str(parent_id)
        # The raw provider pointer is evidence, not a canonicalized alias.
        assert child_row.subagent_parent_provider_session_id == parent_path
        assert child_row.hidden_from_default_timeline == 1
        unrelated_row = db.get(StorageSession, str(unrelated_id))
        assert unrelated_row.subagent_parent_session_id is None
        assert unrelated_row.subagent_parent_provider_session_id == unrelated_path
        assert child_row.is_subagent == 1
        assert db.get(StorageSession, str(parent_id)).hidden_from_default_timeline == 0
    engine.dispose()


@pytest.mark.parametrize("child_first", [True, False])
@pytest.mark.parametrize("provider", ["opencode", "antigravity"])
@pytest.mark.asyncio
async def test_native_parent_id_from_spawn_fact_commits_in_both_arrival_orders(daemon_paths, child_first, provider):
    """An exact native spawn binds a worker even without a child-side parent."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    parent_id = uuid4()
    parent_native_id = "ses_parent_opencode_native" if provider == "opencode" else "66666666-6666-4666-8666-666666666666"
    child_native_id = "ses_child_opencode_native" if provider == "opencode" else "77777777-7777-4777-8777-777777777777"
    parent_tool_call_id = "call_parent_opencode" if provider == "opencode" else "antigravity-10-0"
    parent_epoch = uuid4()
    child_epoch = uuid4()
    spawn_fact = {
        "kind": "delegation.spawn",
        "at": now.isoformat(),
        "source_position": 6,
        "payload": {
            "children": [
                {
                    "provider_session_id": child_native_id,
                    "parent_tool_call_id": parent_tool_call_id,
                    "metadata": (
                        {"parentSessionId": parent_native_id, "sessionId": child_native_id}
                        if provider == "opencode"
                        else {"conversationId": child_native_id, "logAbsoluteUri": "file:///native/child.log"}
                    ),
                }
            ]
        },
    }
    parent = _raw_params(
        epoch=parent_epoch,
        session_id=parent_id,
        start=0,
        end=10,
        records=(b"opencode-parent",),
        sealed_at=now,
        provider=provider,
        provider_session_id=parent_native_id if provider == "antigravity" else None,
        opaque_source_id="path-sha256:opencode-parent",
        provider_facts=(spawn_fact,),
    )
    parent.update(
        render_state="ready",
        render_manifest=_render_manifest(
            uuid4(),
            source_epoch=parent_epoch,
            seed=b"opencode-parent-render",
            opaque_source_id="path-sha256:opencode-parent",
            provider=provider,
        ),
    )
    child = _raw_params(
        epoch=child_epoch,
        session_id=child_id,
        start=0,
        end=10,
        records=(b"opencode-child",),
        sealed_at=now,
        provider=provider,
        provider_session_id=child_native_id if provider == "antigravity" else None,
        opaque_source_id="path-sha256:opencode-child",
        subagent={"is_subagent": True, "parent_provider_session_id": parent_native_id} if provider == "opencode" else None,
    )
    child.update(
        render_state="ready",
        render_manifest=_render_manifest(
            uuid4(),
            source_epoch=child_epoch,
            seed=b"opencode-child-render",
            opaque_source_id="path-sha256:opencode-child",
            provider=provider,
        ),
    )
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    thread_id = str(uuid4())
    with Session(engine) as db:
        materialized = {
            "session_id": str(child_id),
            "provider": provider,
            "environment": "local",
            "project": "longhouse",
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "started_at": now,
            "last_activity_at": now,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": 0,
            "updated_at": now,
        }
        db.add(LiveSessionCatalog(**materialized, primary_thread_id=thread_id, created_at=now))
        db.add(LiveTimelineCard(**materialized, parser_revision="test"))
        db.add(
            LiveSessionThread(
                id=thread_id,
                session_id=str(child_id),
                provider=provider,
                device_id="cinder",
                cwd="/workspace/longhouse",
                branch_kind="root",
                is_primary=1,
                hidden_from_default_timeline=0,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for raw in (child, parent) if child_first else (parent, child):
            await client.call("storage.raw_object.commit.v2", raw)
        later_child = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=10,
            end=20,
            records=(b"later-child",),
            sealed_at=now + timedelta(seconds=1),
            provider=provider,
            provider_session_id=child_native_id if provider == "antigravity" else None,
            opaque_source_id="path-sha256:opencode-child",
        )
        later_child["epoch_opened_at"] = child["epoch_opened_at"]
        later_receipt = await client.call("storage.raw_object.commit.v2", later_child)
        assert later_receipt["delegation_parent_session_id"] == str(parent_id)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        child_row = db.get(StorageSession, str(child_id))
        assert child_row.subagent_parent_session_id == str(parent_id)
        assert child_row.subagent_parent_provider_session_id == parent_native_id
        assert child_row.subagent_parent_tool_call_id == parent_tool_call_id
        assert child_row.is_subagent == 1
        assert child_row.hidden_from_default_timeline == 1
        assert db.get(LiveSessionCatalog, str(child_id)).hidden_from_default_timeline == 1
        assert db.get(LiveTimelineCard, str(child_id)).hidden_from_default_timeline == 1
        assert db.get(LiveSessionThread, thread_id).hidden_from_default_timeline == 1
        assert db.get(StorageSession, str(parent_id)).hidden_from_default_timeline == 0
        served = CatalogStore(engine).list_session_subagents(session_id=str(parent_id), owner_id="42")
        assert served["children"][0]["session_id"] == str(child_id)
        assert served["children"][0]["parent_tool_call_id"] == parent_tool_call_id
        assert served["child_references"][0]["session_id"] == str(child_id)
    engine.dispose()


@pytest.mark.parametrize("scope_case", ["ambiguous", "machine", "provider", "owner"])
@pytest.mark.asyncio
async def test_omp_parent_path_refuses_ambiguous_or_cross_scope_links(daemon_paths, scope_case):
    """Path identity must not bind across owners, machines, providers, or ambiguity."""

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    child_id = uuid4()
    parent_path = "/isolated/home/.local/share/omp/sessions/../sessions/reused-parent.jsonl"
    normalized_path = "/isolated/home/.local/share/omp/sessions/reused-parent.jsonl"
    parent_source_id = f"path-sha256:{hashlib.sha256(normalized_path.encode()).hexdigest()}"
    alternate_source_id = f"path-sha256:{hashlib.sha256(parent_path.encode()).hexdigest()}"
    parent_specs = [(uuid4(), "cinder", "omp", "42", parent_source_id)]
    if scope_case == "ambiguous":
        # Distinct source identities for the same raw path and its normalized
        # spelling are both legitimate durable instances; the child must refuse
        # the resulting two-owner candidates rather than pick one.
        parent_specs.append((uuid4(), "cinder", "omp", "42", alternate_source_id))
    elif scope_case == "machine":
        parent_specs[0] = (parent_specs[0][0], "other-machine", "omp", "42", parent_source_id)
    elif scope_case == "provider":
        parent_specs[0] = (parent_specs[0][0], "cinder", "codex", "42", parent_source_id)
    else:
        parent_specs[0] = (parent_specs[0][0], "cinder", "omp", "other-owner", parent_source_id)

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for parent_id, machine_id, provider, owner_id, source_id in parent_specs:
            parent = _raw_params(
                epoch=uuid4(),
                session_id=parent_id,
                start=0,
                end=10,
                records=(f"parent-{source_id}".encode(),),
                sealed_at=now,
                provider=provider,
                machine_id=machine_id,
                opaque_source_id=source_id,
                provider_session_id=f"{provider}-parent-{parent_id}",
            )
            parent["owner_id"] = owner_id
            parent["render_manifest"] = _render_manifest(
                uuid4(),
                source_epoch=UUID(parent["source_epoch"]),
                seed=f"{provider}-{machine_id}-{owner_id}-{source_id}".encode(),
                opaque_source_id=source_id,
                provider=provider,
            )
            parent["render_state"] = "ready"
            await client.call("storage.raw_object.commit.v2", parent)
        child = _raw_params(
            epoch=uuid4(),
            session_id=child_id,
            start=0,
            end=10,
            records=(b"worker",),
            sealed_at=now,
            provider="omp",
            opaque_source_id="path-sha256:isolated-child",
            provider_session_id="omp-child-native",
            subagent={"is_subagent": True, "parent_provider_session_id": parent_path},
        )
        child["render_state"] = "ready"
        child["render_manifest"] = _render_manifest(
            uuid4(),
            source_epoch=UUID(child["source_epoch"]),
            seed=b"isolated-child",
            opaque_source_id="path-sha256:isolated-child",
            provider="omp",
        )
        await client.call("storage.raw_object.commit.v2", child)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        child_row = db.get(StorageSession, str(child_id))
        assert child_row.subagent_parent_session_id is None
        assert child_row.subagent_parent_provider_session_id == parent_path
        assert child_row.hidden_from_default_timeline == 1
    engine.dispose()


@pytest.mark.asyncio
async def test_startup_raises_search_targets_left_behind_by_a_rerender(daemon_paths, monkeypatch):
    """A generation newer than search's target made its frozen snapshot empty.

    The repair runs once catalogd is serving: reads and writes must not wait
    for its catalog-wide scans, and the raised target must still be claimable.
    """

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        params = _raw_params(epoch=uuid4(), session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        params.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"rerender"),
            projectors=["search-v2", EMBEDDING_PROJECTOR_ID],
        )
        await client.call("storage.raw_object.commit.v2", params)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    try:
        with engine.begin() as connection:
            target = connection.exec_driver_sql(
                "SELECT desired_revision FROM projector_state WHERE projector = 'search-v2' AND session_id = ?", (str(session_id),)
            ).scalar_one()
            # The re-render: a newer current generation and session revision,
            # search marked complete at its old target.
            connection.exec_driver_sql("UPDATE render_generations SET commit_seq = ? WHERE session_id = ?", (target + 500, str(session_id)))
            connection.exec_driver_sql("UPDATE sessions SET commit_seq = ? WHERE session_id = ?", (target + 600, str(session_id)))
            # Production also had the objects rewritten past both revisions.
            connection.exec_driver_sql("UPDATE render_objects SET commit_seq = ? WHERE session_id = ?", (target + 900, str(session_id)))
            connection.exec_driver_sql(
                "UPDATE projector_state SET completed_revision = desired_revision, status = 'idle' WHERE session_id = ?",
                (str(session_id),),
            )
    finally:
        engine.dispose()

    scan_released = threading.Event()
    scan = CatalogStore.scan_projector_repairs

    def held_scan(store):
        assert scan_released.wait(timeout=30)
        return scan(store)

    monkeypatch.setattr(CatalogStore, "scan_projector_repairs", held_scan)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        # Served while the scan is held: the stale target is still complete.
        coverage = await client.call("projector.coverage.read.v2", {"projector": "search-v2"})
        assert coverage["lag_count"] == 0
        later = _raw_params(
            epoch=uuid4(),
            session_id=uuid4(),
            start=0,
            end=6,
            records=(b"later\n",),
            sealed_at=now,
            opaque_source_id="later.jsonl",
        )
        await client.call("storage.raw_object.commit.v2", later)
        assert not daemon._projector_repair_task.done()
        # The checkpoint thread is not the scan's thread: a held (or 305 s)
        # scan must not queue the WAL checkpoint behind it.
        await asyncio.wait_for(daemon._run_maintenance(daemon._store.checkpoint_passive), timeout=5)

        scan_released.set()
        await daemon._projector_repair_task
        claimed = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": datetime.now(UTC).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert {row["session_id"]: row["claimed_revision"] for row in claimed["claimed"]}[str(session_id)] == str(target + 900)
    finally:
        scan_released.set()
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    try:
        with engine.connect() as connection:
            rows = dict(
                connection.exec_driver_sql(
                    "SELECT projector, desired_revision FROM projector_state WHERE session_id = ?", (str(session_id),)
                ).all()
            )
        assert rows["search-v2"] == target + 900
        assert rows[EMBEDDING_PROJECTOR_ID] == target + 900
        assert _repair_projector_ledger(engine)["advanced_render_consumers"] == 0
    finally:
        engine.dispose()


@pytest.mark.parametrize("child_first", [True, False])
@pytest.mark.asyncio
async def test_spawn_reference_cannot_promote_a_native_less_fork_to_worker(daemon_paths, child_first):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id, fork_id = uuid4(), uuid4()
    parent_native_id = "66666666-6666-4666-8666-666666666666"
    spawned_native_id = "77777777-7777-4777-8777-777777777777"
    parent = _raw_params(
        epoch=uuid4(),
        session_id=parent_id,
        start=0,
        end=10,
        records=(b"parent-spawn",),
        sealed_at=now,
        provider="antigravity",
        provider_session_id=parent_native_id,
        opaque_source_id="path-sha256:parent",
        provider_facts=(
            {
                "kind": "delegation.spawn",
                "at": now.isoformat(),
                "source_position": 6,
                "payload": {
                    "children": [
                        {
                            "provider_session_id": spawned_native_id,
                            "parent_tool_call_id": "antigravity-10-0",
                            "metadata": {"conversationId": spawned_native_id},
                        }
                    ]
                },
            },
        ),
    )
    fork = _raw_params(
        epoch=uuid4(),
        session_id=fork_id,
        start=0,
        end=10,
        records=(b"history-fork",),
        sealed_at=now,
        provider="antigravity",
        opaque_source_id="path-sha256:fork",
        subagent={"is_subagent": False, "parent_provider_session_id": parent_native_id},
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        for raw in (fork, parent) if child_first else (parent, fork):
            await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        fork_row = db.get(StorageSession, str(fork_id))
        assert fork_row.subagent_parent_session_id == str(parent_id)
        assert fork_row.subagent_parent_tool_call_id is None
        assert not fork_row.is_subagent
        assert fork_row.hidden_from_default_timeline == 0
        graph = CatalogStore(engine).list_session_subagents(session_id=str(parent_id), owner_id="42")
        assert graph["children"] == []
        reference = next(row for row in graph["child_references"] if row["provider_session_id"] == spawned_native_id)
        assert reference["session_id"] is None
    engine.dispose()


@pytest.mark.asyncio
async def test_primary_thread_worker_evidence_wakes_parent_without_a_storage_worker_marker(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id, child_id = uuid4(), uuid4()
    parent_native_id = "legacy-native-parent"
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(
            LiveSessionThread(
                id=str(uuid4()),
                session_id=str(child_id),
                provider="claude",
                device_id="cinder",
                branch_kind="subagent",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()
    engine.dispose()
    parent = _raw_params(
        epoch=uuid4(),
        session_id=parent_id,
        start=0,
        end=10,
        records=(b"parent",),
        sealed_at=now,
        provider="claude",
        provider_session_id=parent_native_id,
        opaque_source_id="legacy-parent",
    )
    child = _raw_params(
        epoch=uuid4(),
        session_id=child_id,
        start=0,
        end=10,
        records=(b"child",),
        sealed_at=now,
        provider="claude",
        opaque_source_id="legacy-worker",
        subagent={"is_subagent": False, "parent_provider_session_id": parent_native_id},
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        await client.call("storage.raw_object.commit.v2", parent)
        receipt = await client.call("storage.raw_object.commit.v2", child)
        assert receipt["delegation_parent_session_id"] == str(parent_id)
        served = await client.call("session.subagents.list.v2", {"session_id": str(parent_id), "owner_id": "42"})
        assert [row["session_id"] for row in served["children"]] == [str(child_id)]
    finally:
        await client.close()
        await daemon.close()


def _turn(event_id: str, position: int, *, turn: bool = True) -> dict:
    return {
        "event_id": event_id,
        "order_key": [
            1_700_000_000_000_000 + position,
            "cinder",
            "claude",
            "history.jsonl",
            "018f0c3a-7b2d-7f10-8a11-123456789abc",
            position,
            0,
        ],
        "parent_uuid": None,
        "branch_kind": None,
        "turn": turn,
        "preview": event_id if turn else None,
    }


@pytest.mark.asyncio
async def test_turn_index_reads_settled_turn_lists_and_marks_what_needs_decoding(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id, generation_id = uuid4(), uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    # One stream, oldest first: a pre-index object with a user message, an
    # assistant-only object, a settled turn, two more objects, and a fresh
    # object still waiting for semantic repair.
    layout = [
        ("legacy", 1, None, 1),
        ("assistant", 0, [], 1),
        ("settled", 1, [_turn("u2", 2)], 1),
        ("quiet", 0, [], 1),
        ("near", 1, [_turn("u4", 4)], 1),
        ("pending", 1, [_turn("u5", 5)], 0),
    ]
    object_ids = []
    try:
        for position, (seed, user_messages, user_turns, version) in enumerate(layout):
            raw = _raw_params(
                epoch=epoch,
                session_id=session_id,
                start=position * 6,
                end=position * 6 + 6,
                records=(f"line{position}\n".encode(),),
                sealed_at=now,
                provider="claude",
            )
            manifest = _render_manifest(generation_id, seed=seed.encode(), position=position, source_epoch=epoch, provider="claude")
            manifest.update(user_messages=user_messages, semantic_projection_version=version)
            if user_turns is not None:
                manifest["user_turns"] = user_turns
            raw.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
            if position:
                raw["predecessor_source_epoch"] = None
            await client.call("storage.raw_object.commit.v2", raw)
            object_ids.append(manifest["object_id"])

        index = await client.call("storage.session.turn_index.v2", {"session_id": str(session_id), "owner_id": "42"})

        assert index["found"] is True
        assert index["generation_id"] == str(generation_id)
        returned = {item["object_id"]: item["user_turns"] for item in index["objects"]}
        legacy, _assistant, settled, quiet, near, pending = object_ids
        # The assistant-only object is never read; the pending object's two
        # stream neighbors are decoded with it even though they are settled.
        assert list(returned) == [legacy, settled, quiet, near, pending]
        assert returned[settled] == [_turn("u2", 2)]
        assert returned[legacy] is None and returned[quiet] is None and returned[near] is None and returned[pending] is None

        await client.call(
            "storage.session.semantic_projection.repair.v2",
            {
                "session_id": str(session_id),
                "owner_id": "42",
                "generation_id": str(generation_id),
                "objects": [
                    {
                        "object_id": pending,
                        "event_count": 1,
                        "user_messages": 1,
                        "assistant_messages": 0,
                        "tool_calls": 0,
                        "abandoned_events": 0,
                        "first_user_message_preview": "u5",
                        "last_visible_text_preview": "u5",
                        "user_turns": [_turn("u5", 5)],
                    }
                ],
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        repaired = await client.call("storage.session.turn_index.v2", {"session_id": str(session_id), "owner_id": "42"})
        returned = {item["object_id"]: item["user_turns"] for item in repaired["objects"]}
        assert list(returned) == [legacy, settled, near, pending]
        assert returned[pending] == [_turn("u5", 5)] and returned[near] == [_turn("u4", 4)]
        assert returned[legacy] is None

        # A turn list the catalog cannot accept never fails the commit: it is
        # stored as missing, and the turn index decodes that object instead.
        bad = _raw_params(epoch=epoch, session_id=session_id, start=36, end=42, records=(b"line6\n",), sealed_at=now, provider="claude")
        manifest = _render_manifest(generation_id, seed=b"bad", position=6, source_epoch=epoch, provider="claude")
        manifest["user_turns"] = []  # disagrees with user_messages=1
        bad.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", bad)
        after_bad = await client.call("storage.session.turn_index.v2", {"session_id": str(session_id), "owner_id": "42"})
        assert {item["object_id"]: item["user_turns"] for item in after_bad["objects"]}[manifest["object_id"]] is None

        missing = await client.call("storage.session.turn_index.v2", {"session_id": str(uuid4()), "owner_id": "42"})
        assert missing["found"] is False and missing["objects"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("child_first", [False, True])
async def test_antigravity_swarm_spawn_hides_worker_and_exposes_roster_metadata(daemon_paths, child_first):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    parent_id, worker_id = uuid4(), uuid4()
    parent_native_id = "11111111-1111-4111-8111-111111111111"
    worker_native_id = "22222222-2222-4222-8222-222222222222"
    parent = _raw_params(
        epoch=uuid4(),
        session_id=parent_id,
        start=0,
        end=10,
        records=(b"swarm-add",),
        sealed_at=now,
        provider="antigravity",
        provider_session_id=parent_native_id,
        opaque_source_id="path-sha256:swarm-parent",
        provider_facts=(
            {
                "kind": "delegation.spawn",
                "at": now.isoformat(),
                "source_position": 6,
                "payload": {
                    "children": [
                        {
                            "provider_session_id": worker_native_id,
                            "parent_tool_call_id": "antigravity-20-1",
                            "metadata": {
                                "name": "data-worker",
                                "role": "swarm",
                                "model": "gemini-2.5-pro",
                            },
                        }
                    ]
                },
            },
        ),
    )
    worker = _raw_params(
        epoch=uuid4(),
        session_id=worker_id,
        start=0,
        end=10,
        records=(b"worker-turn",),
        sealed_at=now,
        provider="antigravity",
        provider_session_id=worker_native_id,
        opaque_source_id="path-sha256:swarm-worker",
    )
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        for raw in (worker, parent) if child_first else (parent, worker):
            await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    try:
        with Session(engine) as db:
            worker_row = db.get(StorageSession, str(worker_id))
            assert worker_row is not None
            assert worker_row.subagent_parent_session_id == str(parent_id)
            assert worker_row.subagent_parent_tool_call_id == "antigravity-20-1"
            assert worker_row.is_subagent == 1
            assert worker_row.hidden_from_default_timeline == 1

        graph = CatalogStore(engine).list_session_subagents(session_id=str(parent_id), owner_id="42")
        assert len(graph["children"]) == 1
        child = graph["children"][0]
        assert child["session_id"] == str(worker_id)
        assert child["parent_tool_call_id"] == "antigravity-20-1"
        assert child["description"] == "data-worker"
        assert child["agent_type"] == "swarm"
        assert child["model"] == "gemini-2.5-pro"
    finally:
        engine.dispose()


@pytest.mark.asyncio
async def test_commits_fold_turn_tails_into_the_served_turn(daemon_paths):
    """Each served render object's turn tail folds onto the session row, and the
    facts snapshot carries it, so the served turn needs no transcript read."""

    from zerg.catalogd.store import _assemble_session_facts
    from zerg.services.session_state_facts_projector import project_turn_facts

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    turn_at_us = 1_700_000_000_000_000

    def call(call_id: str, tool: str, at_us: int, intent: str | None) -> dict:
        return {"id": call_id, "tool": tool, "at_us": at_us, "intent": intent}

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"first\n",), sealed_at=now)
        first_manifest = _render_manifest(generation_id)
        first_manifest["turn_tail"] = {
            "turn_at_us": turn_at_us,
            "cleared": True,
            "open": [call("a", "Bash", turn_at_us + 1, "Run the tests"), call("b", "Read", turn_at_us + 2, None)],
            "closed": [],
        }
        first.update(render_state="ready", render_manifest=first_manifest)
        await client.call("storage.raw_object.commit.v2", first)

        second = _raw_params(epoch=epoch, session_id=session_id, start=6, end=13, records=(b"second\n",), sealed_at=now)
        second_manifest = _render_manifest(generation_id, seed=b"second-render", position=6)
        second_manifest["turn_tail"] = {"turn_at_us": None, "cleared": False, "open": [], "closed": ["a"]}
        second.update(render_state="ready", render_manifest=second_manifest)
        await client.call("storage.raw_object.commit.v2", second)

        engine = create_catalog_engine(database_path)
        with engine.connect() as connection:
            facts = _assemble_session_facts(connection, session_ids=[str(session_id)], observed_at=now, compact=True)
        turn = project_turn_facts(facts[0]["catalog"]["turn_state"])
        assert turn.started_at == datetime(2023, 11, 14, 22, 13, 20, tzinfo=UTC)
        assert turn.active_call_count == 1
        assert turn.lead_call is not None
        assert (turn.lead_call.tool_call_id, turn.lead_call.tool, turn.lead_call.status) == ("b", "Read", "Reading files")
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_an_object_landing_before_the_folded_tail_refolds_in_transcript_order(daemon_paths):
    """Ingest folds in commit order; an object that sorts before what is already
    folded must not let a stale prompt or a finished call win."""

    from zerg.catalogd.store import _assemble_session_facts
    from zerg.services.session_state_facts_projector import project_turn_facts

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    generation_id = uuid4()
    base = 1_700_000_000_000_000

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        # Committed first but later in the transcript: the newest prompt.
        later = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"first\n",), sealed_at=now)
        later_manifest = _render_manifest(generation_id, position=10)
        later_manifest["turn_tail"] = {"turn_at_us": base + 10, "cleared": True, "open": [], "closed": []}
        later.update(render_state="ready", render_manifest=later_manifest)
        await client.call("storage.raw_object.commit.v2", later)

        # Committed second but earlier in the transcript: an older prompt and call.
        earlier = _raw_params(epoch=epoch, session_id=session_id, start=6, end=13, records=(b"second\n",), sealed_at=now)
        earlier_manifest = _render_manifest(generation_id, seed=b"second-render", position=2)
        earlier_manifest["turn_tail"] = {
            "turn_at_us": base + 2,
            "cleared": True,
            "open": [{"id": "old", "tool": "Bash", "at_us": base + 3, "intent": None}],
            "closed": [],
        }
        earlier.update(render_state="ready", render_manifest=earlier_manifest)
        await client.call("storage.raw_object.commit.v2", earlier)

        engine = create_catalog_engine(database_path)
        with engine.connect() as connection:
            facts = _assemble_session_facts(connection, session_ids=[str(session_id)], observed_at=now, compact=True)
        turn = project_turn_facts(facts[0]["catalog"]["turn_state"])
        assert turn.started_at == datetime.fromtimestamp((base + 10) / 1_000_000, tz=UTC)
        assert turn.active_call_count == 0
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_commit_binds_only_itself_not_every_recent_spawn_child(daemon_paths, monkeypatch):
    """A commit's late-child scan may bind only the committing session.

    Each commit used to re-resolve every child of the newest 256 spawn facts on
    the machine. Claude children carry no native id at spawn time, so on the
    dogfood catalog that cost 0.3-2 s of single-writer time per commit and timed
    out user input receipts queued behind it.
    """

    # Patch where the commit path looks the function up, not the store facade.
    import zerg.catalogd.store_mixins._provider_facts as store_module

    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    unrelated_parents = 30
    calls: list[str] = []
    real_bind = store_module._bind_spawn_child

    def counting_bind(*args, **kwargs):
        calls.append(str(kwargs.get("parent_session_id")))
        return real_bind(*args, **kwargs)

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for index in range(unrelated_parents):
            parent_native = f"parent-native-{index}"
            spawn = {
                "kind": "delegation.spawn",
                "at": now.isoformat(),
                "source_position": 1,
                "payload": {
                    "children": [
                        {
                            "provider_session_id": f"agent{index:04d}",
                            "parent_tool_call_id": f"toolu_{index}",
                            "metadata": {"agent_id": f"agent{index:04d}"},
                        }
                    ]
                },
            }
            await client.call(
                "storage.raw_object.commit.v2",
                _raw_params(
                    epoch=uuid4(),
                    session_id=uuid4(),
                    start=0,
                    end=10,
                    records=(f"parent-{index}".encode(),),
                    sealed_at=now,
                    provider="claude",
                    provider_session_id=parent_native,
                    opaque_source_id=f"path-sha256:parent-{index}",
                    provider_facts=(spawn,),
                ),
            )

        # The parent this test's real child belongs to; its spawn names no native child id.
        parent_id = uuid4()
        parent_native = "parent-native-real"
        await client.call(
            "storage.raw_object.commit.v2",
            _raw_params(
                epoch=uuid4(),
                session_id=parent_id,
                start=0,
                end=10,
                records=(b"real-parent",),
                sealed_at=now,
                provider="claude",
                provider_session_id=parent_native,
                opaque_source_id="path-sha256:real-parent",
                provider_facts=(
                    {
                        "kind": "delegation.spawn",
                        "at": now.isoformat(),
                        "source_position": 1,
                        "payload": {
                            "children": [
                                {
                                    "provider_session_id": "agentreal",
                                    "parent_tool_call_id": "toolu_real",
                                    "metadata": {"agent_id": "agentreal"},
                                }
                            ]
                        },
                    },
                ),
            ),
        )

        monkeypatch.setattr(store_module, "_bind_spawn_child", counting_bind)

        # An ordinary top-level session: no parent pointer, so no spawn child can be it.
        await client.call(
            "storage.raw_object.commit.v2",
            _raw_params(
                epoch=uuid4(),
                session_id=uuid4(),
                start=0,
                end=10,
                records=(b"ordinary",),
                sealed_at=now,
                provider="claude",
                provider_session_id="ordinary-native",
                opaque_source_id="path-sha256:ordinary",
            ),
        )
        assert calls == []

        # A late child of the real parent still binds, and only that parent's spawn is consulted.
        child_id = uuid4()
        receipt = await client.call(
            "storage.raw_object.commit.v2",
            _raw_params(
                epoch=uuid4(),
                session_id=child_id,
                start=0,
                end=10,
                records=(b"late-child",),
                sealed_at=now,
                provider="claude",
                opaque_source_id="path-sha256:late-child",
                subagent={"is_subagent": True, "parent_provider_session_id": parent_native},
            ),
        )
        assert set(calls) == {str(parent_id)}
        assert receipt["delegation_parent_session_id"] == str(parent_id)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        child_row = db.get(StorageSession, str(child_id))
        assert child_row.subagent_parent_session_id == str(parent_id)
        assert child_row.is_subagent == 1
    engine.dispose()


@pytest.mark.asyncio
async def test_hatch_label_hides_and_links_a_session_shipped_before_it(daemon_paths):
    """A Hatch run's first batch can ship before its label. The next labelled
    batch hides it, records the label on the timeline rows too, and binds it
    under its caller even though the caller is another provider's session."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    caller_id = uuid4()
    child_id = uuid4()
    stranger_id = uuid4()
    caller_epoch = uuid4()
    child_epoch = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:

        def listing(include_hidden: bool) -> dict:
            return {
                "owner_id": 42,
                "include_state_heads": True,
                "project": None,
                "provider": None,
                "environment": None,
                "device_id": None,
                "days_back": 14,
                "include_test": False,
                "hide_autonomous": True,
                "include_automation": False,
                "include_hidden": include_hidden,
                "limit": 10,
                "offset": 0,
            }

        def listed(rows: list) -> set[str]:
            return {row["facts"]["catalog"]["session_id"] for row in rows}

        caller = _raw_params(
            epoch=caller_epoch,
            session_id=caller_id,
            start=0,
            end=7,
            records=(b"caller\n",),
            sealed_at=now,
            provider="claude",
            opaque_source_id="caller.jsonl",
        )
        await client.call("storage.raw_object.commit.v2", caller)

        first = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=0,
            end=6,
            records=(b"first\n",),
            sealed_at=now,
            provider="antigravity",
            opaque_source_id="brain/transcript.jsonl",
        )
        first["session_facts"]["cwd"] = None
        manifest = _render_manifest(uuid4(), source_epoch=child_epoch, provider="antigravity", opaque_source_id="brain/transcript.jsonl")
        manifest.update(user_messages=1)
        first.update(render_state="ready", render_manifest=manifest, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", first)
        session = await client.call("storage.session.read.v2", {"session_id": str(child_id)})
        assert session["session"]["hidden_from_default_timeline"] is False
        before = await client.call("session.timeline.list.v2", listing(False))
        assert str(child_id) in listed(before["rows"])

        # A label naming a session that is not this owner's links nothing.
        stray = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=6,
            end=12,
            records=(b"stray\n",),
            sealed_at=now + timedelta(seconds=1),
            provider="antigravity",
            opaque_source_id="brain/transcript.jsonl",
        )
        stray["epoch_opened_at"] = now.isoformat()
        stray["session_facts"].update(
            origin_kind="hatch_automation",
            launch_actor="automation",
            launch_surface="hatch",
            parent_longhouse_session_id=str(stranger_id),
        )
        await client.call("storage.raw_object.commit.v2", stray)
        session = await client.call("storage.session.read.v2", {"session_id": str(child_id)})
        assert session["session"]["origin_kind"] == "hatch_automation"
        assert session["session"]["hidden_from_default_timeline"] is True
        assert session["session"]["subagent_parent_session_id"] is None

        labelled = _raw_params(
            epoch=child_epoch,
            session_id=child_id,
            start=12,
            end=17,
            records=(b"done\n",),
            sealed_at=now + timedelta(seconds=2),
            provider="antigravity",
            opaque_source_id="brain/transcript.jsonl",
        )
        labelled["epoch_opened_at"] = now.isoformat()
        labelled["session_facts"].update(
            origin_kind="hatch_automation",
            launch_actor="automation",
            launch_surface="hatch",
            parent_longhouse_session_id=str(caller_id).upper(),
        )
        await client.call("storage.raw_object.commit.v2", labelled)

        session = await client.call("storage.session.read.v2", {"session_id": str(child_id)})
        assert session["session"]["origin_kind"] == "hatch_automation"
        assert session["session"]["hidden_from_default_timeline"] is True
        assert session["session"]["launch_surface"] == "hatch"
        assert session["session"]["subagent_parent_session_id"] == str(caller_id)
        assert session["session"]["is_subagent"] is True
        caller_session = await client.call("storage.session.read.v2", {"session_id": str(caller_id)})
        assert caller_session["session"]["hidden_from_default_timeline"] is False
        assert caller_session["session"]["is_subagent"] is False

        default = await client.call("session.timeline.list.v2", listing(False))
        assert str(child_id) not in listed(default["rows"])
        everything = await client.call("session.timeline.list.v2", listing(True))
        assert str(child_id) in listed(everything["rows"])
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_hatch_label_never_moves_a_human_launch_under_another_session(daemon_paths):
    """A conversation a person launched through Longhouse keeps its place even
    if a launcher's label names a caller for the same provider session."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    caller_id = uuid4()
    human_id = uuid4()
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    CatalogStore(engine).create_console_session(
        data={
            "session_id": str(human_id),
            "thread_id": str(uuid4()),
            "owner_id": 42,
            "provider": "cursor",
            "device_id": "cinder",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "provider_config": {},
            "launch_actor": "human_ui",
            "launch_surface": "web",
            "started_at": now,
        }
    )
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        caller = _raw_params(
            epoch=uuid4(),
            session_id=caller_id,
            start=0,
            end=7,
            records=(b"caller\n",),
            sealed_at=now,
            provider="claude",
            opaque_source_id="caller.jsonl",
        )
        await client.call("storage.raw_object.commit.v2", caller)
        labelled = _raw_params(
            epoch=uuid4(),
            session_id=human_id,
            start=0,
            end=5,
            records=(b"work\n",),
            sealed_at=now,
            provider="cursor",
            opaque_source_id="store.db",
        )
        labelled["session_facts"].update(
            origin_kind="hatch_automation",
            launch_actor="automation",
            launch_surface="hatch",
            parent_longhouse_session_id=str(caller_id),
        )
        await client.call("storage.raw_object.commit.v2", labelled)
        session = await client.call("storage.session.read.v2", {"session_id": str(human_id)})
        assert session["session"]["subagent_parent_session_id"] is None
        assert session["session"]["hidden_from_default_timeline"] is False
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_ready_render_manifest_records_title_source(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        manifest = _render_manifest(uuid4())
        manifest["first_user_message_title_source"] = "Build it, the whole request with the task at the end"
        raw.update(render_state="ready", render_manifest=manifest)
        await client.call("storage.raw_object.commit.v2", raw)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        row = db.get(StorageSession, str(session_id))
        assert row.first_user_message_preview == "Build it"
        assert row.title_source_text == "Build it, the whole request with the task at the end"
    store = CatalogStore(engine)
    with Session(engine) as db:
        db.get(StorageSession, str(session_id)).semantic_projection_version = 1
        db.commit()
    candidates = store.list_storage_title_candidates(limit=10)["sessions"]
    assert [item["first_user_message"] for item in candidates if item["session_id"] == str(session_id)] == [
        "Build it, the whole request with the task at the end"
    ]
    engine.dispose()


@pytest.mark.asyncio
async def test_render_manifest_without_title_source_still_validates(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    session_id = uuid4()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        raw = _raw_params(epoch=epoch, session_id=session_id, start=0, end=6, records=(b"hello\n",), sealed_at=now)
        raw.update(render_state="ready", render_manifest=_render_manifest(uuid4()))
        await client.call("storage.raw_object.commit.v2", raw)
        oversized = _raw_params(epoch=epoch, session_id=uuid4(), start=0, end=6, records=(b"other\n",), sealed_at=now)
        manifest = _render_manifest(uuid4(), seed=b"oversized")
        manifest["first_user_message_title_source"] = "x" * 40_000
        oversized.update(render_state="ready", render_manifest=manifest)
        with pytest.raises(Exception):
            await client.call("storage.raw_object.commit.v2", oversized)
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with Session(engine) as db:
        row = db.get(StorageSession, str(session_id))
        assert row.first_user_message_preview == "Build it"
        assert row.title_source_text is None
    store = CatalogStore(engine)
    with Session(engine) as db:
        db.get(StorageSession, str(session_id)).semantic_projection_version = 1
        db.commit()
    candidates = store.list_storage_title_candidates(limit=10)["sessions"]
    assert [item["first_user_message"] for item in candidates if item["session_id"] == str(session_id)] == ["Build it"]
    engine.dispose()
