from __future__ import annotations

import asyncio
import os
import stat
import threading
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest

from tests_lite._catalog_store_patch import patch_store_global
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import read_frame
from zerg.catalogd.protocol import write_frame
from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.server import CatalogDaemonError
from zerg.catalogd.server import CatalogReaderBusy
from zerg.catalogd.server import CatalogWriterBusy
from zerg.catalogd.server import CatalogWriterClosed
from zerg.catalogd.server import CatalogWriterExpired
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveDeviceToken


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


@pytest.mark.asyncio
async def test_daemon_publishes_private_socket_and_serves_ping_schema(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    metadata = await daemon.start()
    # Startup's projector repair is the writer's only work before this ping.
    await daemon._projector_repair_task
    client = CatalogClient(socket_path)
    try:
        ping = await client.call("ping.v2")
        # Per-label timings and per-operation write bytes are the nondeterministic
        # fields; write bytes appear only where the OS reports per-thread IO.
        ping["writer_admission"].pop("labels")
        write_chars = ping["writer_admission"].pop("write_chars_by_op", {})
        assert all(isinstance(op, str) and isinstance(chars, int) and chars >= 0 for op, chars in write_chars.items())
        schema = await client.call("schema.v2")
        assert ping == {
            "catalog_id": str(metadata.catalog_id),
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "schema_version": CATALOG_SCHEMA_VERSION,
            "commit_seq": "0",
            "pid": os.getpid(),
            "runtime_boot_id": None,
            "ready": True,
            "writer_admission": {
                "depth": 0,
                "derived_depth": 0,
                "derived_rejected": 0,
                "max_depth": 128,
                "accepting": True,
                "peak_depth": 1,
                "active_label": None,
                "active_age_ms": 0.0,
                "rejected_busy": 0,
                "expired_before_execution": 0,
            },
        }
        assert schema["catalog_id"] == ping["catalog_id"]
        assert schema["minimum_reader_schema_version"] == CATALOG_SCHEMA_VERSION
        assert schema["maximum_reader_schema_version"] == CATALOG_SCHEMA_VERSION
        assert stat.S_IMODE(socket_path.stat().st_mode) == 0o600
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_catalogd_does_not_register_e2e_reset_without_both_test_flags(daemon_paths, monkeypatch):
    monkeypatch.setenv("ENVIRONMENT", "test:e2e")
    monkeypatch.delenv("TESTING", raising=False)
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("test.user_data.reset.v2")
        assert exc_info.value.code == "unknown_method"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_ping_does_not_queue_behind_catalog_write_lane(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    entered = threading.Event()
    release = threading.Event()

    def block_write_lane() -> None:
        entered.set()
        release.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(block_write_lane))
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        ping = await client.call("ping.v2", timeout_seconds=1.5)
        assert ping["ready"] is True
    finally:
        release.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_interactive_reads_do_not_queue_behind_projector_read_lane(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    entered = threading.Event()
    release = threading.Event()

    def block_projector_read_lane() -> None:
        entered.set()
        release.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_projector_read_store(block_projector_read_lane))
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        ping = await client.call("ping.v2", timeout_seconds=1.5)
        assert ping["ready"] is True
    finally:
        release.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_interactive_read_lane_queues_and_refuses_only_a_full_line(daemon_paths):
    from zerg.catalogd.server import CATALOG_INTERACTIVE_READ_WORKERS

    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    entered = threading.Event()
    release = threading.Event()
    lock = threading.Lock()
    entered_count = 0

    def block_interactive_read_lane() -> None:
        nonlocal entered_count
        with lock:
            entered_count += 1
            if entered_count == CATALOG_INTERACTIVE_READ_WORKERS:
                entered.set()
        release.wait(timeout=5)

    blocked = [asyncio.create_task(daemon._run_read_store(block_interactive_read_lane)) for _ in range(daemon._read_max_depth)]
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        await asyncio.sleep(0.05)
        # Every worker is busy and the rest wait their turn instead of failing.
        assert entered_count == CATALOG_INTERACTIVE_READ_WORKERS
        assert not any(task.done() for task in blocked)
        with pytest.raises(CatalogReaderBusy):
            await daemon._run_read_store(lambda: None)
        ping = await client.call("ping.v2", timeout_seconds=1.5)
        assert ping["ready"] is True
    finally:
        release.set()
        await asyncio.gather(*blocked)
        await client.close()
        await daemon.close()
    assert entered_count == daemon._read_max_depth


@pytest.mark.asyncio
async def test_background_reads_do_not_consume_interactive_lane(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    entered = threading.Event()
    release = threading.Event()
    lock = threading.Lock()
    entered_count = 0

    from zerg.catalogd.server import CATALOG_INTERACTIVE_READ_WORKERS

    def block_interactive_read_lane() -> None:
        nonlocal entered_count
        with lock:
            entered_count += 1
            if entered_count == CATALOG_INTERACTIVE_READ_WORKERS:
                entered.set()
        release.wait(timeout=2)

    blocked = [asyncio.create_task(daemon._run_read_store(block_interactive_read_lane)) for _ in range(CATALOG_INTERACTIVE_READ_WORKERS)]
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        assert (await client.call("session.input.queued.list.v2", {"limit": 10}))["session_ids"] == []
        assert (await client.call("storage.session.title.candidates.v2", {"limit": 10}))["sessions"] == []
        assert (await client.call("storage.telemetry.summary.v2", {}))["objects"]["raw"]["count"] == 0
        assert (
            await client.call(
                "storage.session.projector.read.v2",
                {"session_id": "11111111-1111-4111-8111-111111111111"},
            )
        )["found"] is False
        assert (
            await client.call(
                "storage.session.projector.raw_manifest.v2",
                {
                    "session_id": "11111111-1111-4111-8111-111111111111",
                    "owner_id": "1",
                    "after_source_key": None,
                    "limit": 100,
                },
            )
        )["found"] is False
        assert (
            await client.call(
                "storage.source_epoch.manifest.v2",
                {
                    "source_epoch": "11111111-1111-4111-8111-111111111111",
                    "after_position": None,
                    "limit": 100,
                },
            )
        )["found"] is False
        assert (await client.call("storage.session.title.dependency.health.v2"))["status"] == "healthy"
    finally:
        release.set()
        await asyncio.gather(*blocked)
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_cancelled_interactive_read_holds_slot_until_worker_exits(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    daemon._read_max_depth = 1
    await daemon.start()
    entered = threading.Event()
    release = threading.Event()

    def block_interactive_read_lane() -> None:
        entered.set()
        release.wait(timeout=2)

    blocked = asyncio.create_task(daemon._run_read_store(block_interactive_read_lane))
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        blocked.cancel()
        with pytest.raises(asyncio.CancelledError):
            await blocked
        assert daemon._read_depth == 1
        with pytest.raises(CatalogReaderBusy):
            await daemon._run_read_store(lambda: None)
    finally:
        release.set()
        for _ in range(100):
            if daemon._read_depth == 0:
                break
            await asyncio.sleep(0.01)
        assert daemon._read_depth == 0
        await daemon.close()


@pytest.mark.asyncio
async def test_identical_timeline_reads_share_one_inflight_snapshot(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, max_concurrency=2)
    calls = 0

    def slow_timeline(**params):
        nonlocal calls
        calls += 1
        time.sleep(0.1)
        return {"commit_seq": "0", "provider": params["provider"]}

    assert daemon._store is not None
    monkeypatch.setattr(daemon._store, "list_session_timeline", slow_timeline)
    params = {
        "project": None,
        "provider": None,
        "environment": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "device_id": None,
        "days_back": 14,
        "limit": 20,
        "offset": 0,
    }
    try:
        identical = await asyncio.gather(
            client.call("session.timeline.list.v2", params),
            client.call("session.timeline.list.v2", params),
        )
        assert identical == [
            {"commit_seq": "0", "provider": None},
            {"commit_seq": "0", "provider": None},
        ]
        assert calls == 1

        await asyncio.gather(
            client.call("session.timeline.list.v2", {**params, "provider": "provider-a"}),
            client.call("session.timeline.list.v2", {**params, "provider": "provider-b"}),
        )
        assert calls == 3
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_identical_session_detail_reads_share_one_inflight_snapshot(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, max_concurrency=2)
    calls = 0

    def slow_session(*, session_id, owner_id):
        nonlocal calls
        calls += 1
        time.sleep(0.1)
        return {"found": False, "session_id": session_id, "owner_id": owner_id}

    assert daemon._store is not None
    monkeypatch.setattr(daemon._store, "read_session", slow_session)
    session_id = "11111111-1111-4111-8111-111111111111"
    params = {"session_id": session_id, "owner_id": 1}
    try:
        identical = await asyncio.gather(
            client.call("session.read.v2", params),
            client.call("session.read.v2", params),
        )
        assert identical == [
            {"found": False, "session_id": session_id, "owner_id": 1},
            {"found": False, "session_id": session_id, "owner_id": 1},
        ]
        assert calls == 1
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_identical_shadow_session_detail_reads_share_one_inflight_snapshot(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, max_concurrency=8)
    calls = 0

    def slow_shadow_session(*, session_id, owner_id):
        nonlocal calls
        calls += 1
        time.sleep(0.1)
        return {"found": False, "session_id": session_id, "owner_id": owner_id}

    assert daemon._store is not None
    monkeypatch.setattr(daemon._store, "read_shadow_session_state", slow_shadow_session)
    session_id = "11111111-1111-4111-8111-111111111111"
    params = {"session_id": session_id, "owner_id": 1}
    try:
        identical = await asyncio.gather(
            *(client.call("session.shadow_state.read.v2", params) for _ in range(8)),
        )
        assert identical == [{"found": False, "session_id": session_id, "owner_id": 1}] * 8
        assert calls == 1
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_auth_is_typed_read_only_and_reports_commit_seq(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    created_at = datetime.now(UTC) - timedelta(days=2)
    token_hash = "a" * 64
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id="token-1",
                owner_id=7,
                device_id="cinder",
                token_hash=token_hash,
                created_at=created_at,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = await client.call("auth.device.validate.v2", {"token_hash": token_hash})
        retry = await client.call("auth.device.validate.v2", {"token_hash": token_hash})
        invalid = await client.call("auth.device.validate.v2", {"token_hash": "b" * 64})
        ping = await client.call("ping.v2")

        assert first == {
            "valid": True,
            "commit_seq": "0",
            "token": {
                "id": "token-1",
                "owner_id": 7,
                "device_id": "cinder",
                "created_at": created_at.isoformat(),
                "last_used_at": None,
                "revoked_at": None,
            },
        }
        assert retry == first
        assert invalid == {"valid": False, "commit_seq": "0"}
        assert ping["commit_seq"] == "0"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_auth_rejects_malformed_params_without_touching_store(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call(
                "auth.device.validate.v2",
                {"token_hash": "NOT-A-HASH"},
            )
        assert exc_info.value.code == "invalid_request"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_list_is_owner_scoped_ordered_and_snapshot_versioned(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert(),
            [
                {
                    "id": "older-live",
                    "owner_id": 7,
                    "device_id": "cinder",
                    "token_hash": "a" * 64,
                    "created_at": now - timedelta(days=2),
                    "revoked_at": None,
                },
                {
                    "id": "newer-revoked",
                    "owner_id": 7,
                    "device_id": "clifford",
                    "token_hash": "b" * 64,
                    "created_at": now - timedelta(days=1),
                    "revoked_at": now,
                },
                {
                    "id": "other-owner",
                    "owner_id": 8,
                    "device_id": "private",
                    "token_hash": "c" * 64,
                    "created_at": now,
                    "revoked_at": None,
                },
            ],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        active = await client.call("auth.device.list.v2", {"owner_id": 7, "include_revoked": False})
        all_tokens = await client.call("auth.device.list.v2", {"owner_id": 7, "include_revoked": True})

        assert active["commit_seq"] == "0"
        assert active["total"] == 1
        assert [token["id"] for token in active["tokens"]] == ["older-live"]
        assert active["tokens"][0]["is_valid"] is True
        assert all_tokens["commit_seq"] == "0"
        assert all_tokens["total"] == 2
        assert [token["id"] for token in all_tokens["tokens"]] == ["newer-revoked", "older-live"]
        assert all_tokens["tokens"][0]["is_valid"] is False
    finally:
        await client.close()
        await daemon.close()


def test_device_list_holds_real_sqlite_snapshot_across_commit_seq_and_rows(daemon_paths, monkeypatch):
    from zerg.catalogd import store as store_module

    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    original_current_commit_seq = store_module._current_commit_seq
    inserted = False

    def read_seq_then_commit_other_writer(connection):
        nonlocal inserted
        value = original_current_commit_seq(connection)
        if not inserted:
            inserted = True
            writer = create_catalog_engine(database_path)
            try:
                with writer.begin() as writer_connection:
                    writer_connection.execute(
                        LiveDeviceToken.__table__.insert().values(
                            id="concurrent-token",
                            owner_id=7,
                            device_id="clifford",
                            token_hash="d" * 64,
                            created_at=datetime.now(UTC),
                        )
                    )
            finally:
                writer.dispose()
        return value

    patch_store_global(monkeypatch, "_current_commit_seq", read_seq_then_commit_other_writer)
    try:
        result = CatalogStore(engine).list_devices(owner_id=7, include_revoked=True)
    finally:
        engine.dispose()

    assert inserted is True
    assert result == {
        "commit_seq": "0",
        "tokens": [],
        "total": 0,
        "limit_exceeded": False,
    }


def test_device_create_limit_counts_only_active_credentials(daemon_paths, monkeypatch):
    database_path, _socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert(),
            [
                {
                    "id": "active-token",
                    "owner_id": 7,
                    "device_id": "active",
                    "token_hash": "a" * 64,
                    "created_at": now,
                    "revoked_at": None,
                },
                {
                    "id": "revoked-token-1",
                    "owner_id": 7,
                    "device_id": "retired-1",
                    "token_hash": "b" * 64,
                    "created_at": now - timedelta(days=2),
                    "revoked_at": now - timedelta(days=1),
                },
                {
                    "id": "revoked-token-2",
                    "owner_id": 7,
                    "device_id": "retired-2",
                    "token_hash": "c" * 64,
                    "created_at": now - timedelta(days=4),
                    "revoked_at": now - timedelta(days=3),
                },
            ],
        )

    patch_store_global(monkeypatch, "DEVICE_TOKEN_LIMIT_PER_OWNER", 2)
    try:
        created = CatalogStore(engine).create_device(
            owner_id=7,
            token_id="new-active-token",
            device_id="github-cohort-journey",
            token_hash="d" * 64,
        )
        rejected = CatalogStore(engine).create_device(
            owner_id=7,
            token_id="one-too-many",
            device_id="overflow",
            token_hash="e" * 64,
        )
    finally:
        engine.dispose()

    assert created["created"] is True
    assert created["limit_exceeded"] is False
    assert rejected["created"] is False
    assert rejected["limit_exceeded"] is True

    engine = create_catalog_engine(database_path)
    try:
        retained = CatalogStore(engine).list_devices(owner_id=7, include_revoked=True)
    finally:
        engine.dispose()
    assert retained["limit_exceeded"] is False
    assert retained["total"] == 2
    assert [token["id"] for token in retained["tokens"]] == ["new-active-token", "active-token"]


@pytest.mark.asyncio
async def test_device_create_is_atomic_idempotent_and_visible_to_auth(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    token_id = "00000000-0000-4000-8000-000000000001"
    params = {
        "owner_id": 7,
        "token_id": token_id,
        "device_id": "cinder",
        "token_hash": "a" * 64,
    }
    try:
        first = await client.call("auth.device.create.v2", params)
        replay = await client.call("auth.device.create.v2", params)
        auth = await client.call("auth.device.validate.v2", {"token_hash": "a" * 64})
        listed = await client.call("auth.device.list.v2", {"owner_id": 7, "include_revoked": False})

        assert first["created"] is True
        assert first["commit_seq"] == "1"
        assert replay == {**first, "created": False, "exact_replay": True}
        assert auth["valid"] is True
        assert auth["commit_seq"] == "1"
        assert [token["id"] for token in listed["tokens"]] == [token_id]
        assert listed["commit_seq"] == "1"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_create_rejects_token_id_collision(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    token_id = "00000000-0000-4000-8000-000000000001"
    try:
        await client.call(
            "auth.device.create.v2",
            {"owner_id": 7, "token_id": token_id, "device_id": "cinder", "token_hash": "a" * 64},
        )
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call(
                "auth.device.create.v2",
                {"owner_id": 7, "token_id": token_id, "device_id": "other", "token_hash": "b" * 64},
            )
        assert exc_info.value.code == "conflict"
        assert (await client.call("ping.v2"))["commit_seq"] == "1"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_revoke_is_atomic_idempotent_and_invalidates_auth(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    token_hash = "a" * 64
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id="token-1",
                owner_id=7,
                device_id="cinder",
                token_hash=token_hash,
                created_at=datetime.now(UTC),
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        first = await client.call("auth.device.revoke.v2", {"owner_id": 7, "token_id": "token-1"})
        replay = await client.call("auth.device.revoke.v2", {"owner_id": 7, "token_id": "token-1"})
        auth = await client.call("auth.device.validate.v2", {"token_hash": token_hash})
        ping = await client.call("ping.v2")

        assert first["found"] is True
        assert first["changed"] is True
        assert first["commit_seq"] == "1"
        assert replay == {**first, "changed": False}
        assert auth == {"valid": False, "commit_seq": "1"}
        assert ping["commit_seq"] == "1"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_revoke_cannot_cross_owner_or_advance_commit_seq(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id="token-1",
                owner_id=7,
                device_id="cinder",
                token_hash="a" * 64,
                created_at=datetime.now(UTC),
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        result = await client.call("auth.device.revoke.v2", {"owner_id": 8, "token_id": "token-1"})
        assert result == {"found": False, "changed": False, "commit_seq": "0"}
        assert (await client.call("ping.v2"))["commit_seq"] == "0"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_revoke_survives_daemon_restart(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    token_hash = "a" * 64
    with engine.begin() as connection:
        connection.execute(
            LiveDeviceToken.__table__.insert().values(
                id="token-1",
                owner_id=7,
                device_id="cinder",
                token_hash=token_hash,
                created_at=datetime.now(UTC),
            )
        )
    engine.dispose()

    first_daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await first_daemon.start()
    first_client = CatalogClient(socket_path)
    result = await first_client.call("auth.device.revoke.v2", {"owner_id": 7, "token_id": "token-1"})
    await first_client.close()
    await first_daemon.close()
    assert result["commit_seq"] == "1"

    second_daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await second_daemon.start()
    second_client = CatalogClient(socket_path)
    try:
        auth = await second_client.call("auth.device.validate.v2", {"token_hash": token_hash})
        assert auth == {"valid": False, "commit_seq": "1"}
        assert (await second_client.call("ping.v2"))["commit_seq"] == "1"
    finally:
        await second_client.close()
        await second_daemon.close()


@pytest.mark.asyncio
async def test_a_response_over_the_frame_limit_is_answered_not_dropped(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._store is not None
    daemon._store.read_render_rebuild_inputs = lambda **_kwargs: {"found": True, "blob": "x" * (9 * 1024 * 1024)}
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("storage.session.rebuild_inputs.v2", {"session_id": str(uuid4())})
        assert exc_info.value.code == "resource_exhausted"
        assert exc_info.value.retryable is False
        assert await client.call("ping.v2")
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_mutation_internal_error_is_not_marked_safe_to_retry(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._store is not None

    def fail_revoke(**_kwargs):
        raise RuntimeError("ambiguous mutation failure")

    daemon._store.revoke_device = fail_revoke
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("auth.device.revoke.v2", {"owner_id": 7, "token_id": "token-1"})
        assert exc_info.value.code == "internal"
        assert exc_info.value.retryable is False
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_catalog_operations_run_off_the_socket_event_loop(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._store is not None
    original = daemon._store.authenticate_device

    def slow_authenticate(**kwargs):
        time.sleep(0.08)
        return original(**kwargs)

    daemon._store.authenticate_device = slow_authenticate
    client = CatalogClient(socket_path)
    try:
        call = asyncio.create_task(client.call("auth.device.validate.v2", {"token_hash": "a" * 64}))
        started = time.monotonic()
        await asyncio.sleep(0.01)
        assert time.monotonic() - started < 0.05
        assert not call.done()
        assert await call == {"valid": False, "commit_seq": "0"}
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_device_auth_reads_remain_live_while_mutation_executor_is_busy(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    mutation_started = threading.Event()
    release_mutation = threading.Event()

    def block_mutations():
        mutation_started.set()
        release_mutation.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(block_mutations))
    client = CatalogClient(socket_path)
    try:
        assert await asyncio.to_thread(mutation_started.wait, 1)
        result = await asyncio.wait_for(
            client.call("auth.device.validate.v2", {"token_hash": "a" * 64}),
            timeout=1.5,
        )
        assert result == {"valid": False, "commit_seq": "0"}
        lag = await asyncio.wait_for(
            client.call(
                "projector.state.list_lag.v2",
                {"projector": "search-v2", "after_session_id": None, "limit": 1},
            ),
            timeout=1.5,
        )
        assert lag["lag_count"] == 0
        assert not blocked.done()
    finally:
        release_mutation.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_console_turn_current_read_answers_while_mutation_executor_is_busy(daemon_paths):
    """A send asks "is a turn running?" before it writes. On the writer queue
    that read timed out behind a held writer and every send failed with it
    (david010, 2026-12-08 and 12-09, minutes after deploys)."""
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    mutation_started = threading.Event()
    release_mutation = threading.Event()

    def block_mutations():
        mutation_started.set()
        release_mutation.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(block_mutations))
    client = CatalogClient(socket_path)
    try:
        assert await asyncio.to_thread(mutation_started.wait, 1)
        result = await asyncio.wait_for(
            client.call("session.console.turn.current.v2", {"session_id": str(uuid4()), "owner_id": 1}),
            timeout=1.5,
        )
        assert result == {"found": False}
        assert not blocked.done()
    finally:
        release_mutation.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_timeline_reads_remain_live_while_mutation_executor_is_busy(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    mutation_started = threading.Event()
    release_mutation = threading.Event()

    def block_mutations():
        mutation_started.set()
        release_mutation.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(block_mutations))
    client = CatalogClient(socket_path)
    try:
        assert await asyncio.to_thread(mutation_started.wait, 1)
        result = await asyncio.wait_for(
            client.call(
                "session.timeline.list.v2",
                {
                    "project": None,
                    "provider": None,
                    "environment": None,
                    "include_test": False,
                    "hide_autonomous": True,
                    "include_automation": False,
                    "device_id": None,
                    "days_back": 14,
                    "limit": 20,
                    "offset": 0,
                },
            ),
            timeout=1.5,
        )
        assert result["rows"] == []
        assert not blocked.done()
    finally:
        release_mutation.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_machine_workspace_reads_remain_live_while_mutation_executor_is_busy(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    mutation_started = threading.Event()
    release_mutation = threading.Event()

    def block_mutations():
        mutation_started.set()
        release_mutation.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(block_mutations))
    client = CatalogClient(socket_path)
    try:
        assert await asyncio.to_thread(mutation_started.wait, 1)
        result = await asyncio.wait_for(
            client.call(
                "machine.workspace.list.v2",
                {"owner_id": 7, "device_id": "cinder", "limit": 12, "days_back": 45},
            ),
            timeout=1.5,
        )
        assert result["workspaces"] == []
        assert not blocked.done()
    finally:
        release_mutation.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_catalogd_owns_periodic_passive_checkpoint(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(
        database_path=database_path,
        socket_path=socket_path,
        checkpoint_interval_seconds=0.01,
    )
    await daemon.start()
    assert daemon._store is not None
    original = daemon._store.checkpoint_passive
    checkpoints = 0

    def counted_checkpoint():
        nonlocal checkpoints
        checkpoints += 1
        return original()

    daemon._store.checkpoint_passive = counted_checkpoint
    try:
        deadline = time.monotonic() + 1
        while checkpoints == 0 and time.monotonic() < deadline:
            await asyncio.sleep(0.01)
        assert checkpoints > 0
    finally:
        await daemon.close()
    assert not socket_path.exists()


@pytest.mark.asyncio
async def test_daemon_restart_preserves_catalog_identity(daemon_paths):
    database_path, socket_path = daemon_paths
    first = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    first_meta = await first.start()
    await first.close()
    second = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    second_meta = await second.start()
    try:
        assert second_meta.catalog_id == first_meta.catalog_id
    finally:
        await second.close()


@pytest.mark.asyncio
async def test_second_daemon_cannot_steal_lock_or_socket(daemon_paths):
    database_path, socket_path = daemon_paths
    first = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await first.start()
    inode = socket_path.stat().st_ino
    second = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    try:
        with pytest.raises(CatalogDaemonError, match="lock is already held"):
            await second.start()
        assert socket_path.stat().st_ino == inode
    finally:
        await first.close()


@pytest.mark.asyncio
async def test_daemon_refuses_nonsocket_publication_target(daemon_paths):
    database_path, socket_path = daemon_paths
    socket_path.write_text("do not replace", encoding="utf-8")
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    with pytest.raises(CatalogDaemonError, match="not a socket"):
        await daemon.start()
    assert socket_path.read_text(encoding="utf-8") == "do not replace"


@pytest.mark.asyncio
async def test_expired_deadline_is_typed(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    reader, writer = await asyncio.open_unix_connection(socket_path)
    try:
        await write_frame(
            writer,
            CatalogRpcRequest(
                id="0" * 32,
                method="ping.v2",
                deadline_mono_ns="0",
                params={},
            ),
        )
        response = await read_frame(reader)
        assert isinstance(response, CatalogRpcResponse)
        assert response.error is not None
        assert response.error.code == "deadline_exceeded"
    finally:
        writer.close()
        await writer.wait_closed()
        await daemon.close()


@pytest.mark.asyncio
async def test_writer_queue_rejects_work_beyond_admission_bound(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    daemon._writer_max_depth = 1
    await daemon.start()
    await daemon._projector_repair_task
    entered = threading.Event()
    release = threading.Event()

    def hold_writer():
        entered.set()
        assert release.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(hold_writer))
    try:
        assert await asyncio.to_thread(entered.wait, 5)
        with pytest.raises(CatalogWriterBusy):
            await daemon._run_store(lambda: None)
    finally:
        release.set()
        await blocked
        await daemon.close()


def test_writer_retry_after_prices_the_queue_with_floor_and_cap():
    from zerg.catalogd.server import CatalogWriterStats

    stats = CatalogWriterStats()
    assert stats.suggested_retry_after_ms() == 1000  # nothing measured: the floor
    for _ in range(10):
        stats.record("ingest", 0.0, 400.0)
    for _ in range(5):
        stats.record_enqueue()
    assert stats.suggested_retry_after_ms() == 2000  # depth 5 x 400 ms mean
    for _ in range(100):
        stats.record_enqueue()
    assert stats.suggested_retry_after_ms() == 15000  # capped


@pytest.mark.asyncio
async def test_writer_busy_rejection_carries_retry_after_to_the_caller(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    daemon._writer_max_depth = 1
    await daemon.start()
    await daemon._projector_repair_task
    client = CatalogClient(socket_path, default_timeout_seconds=1.0)  # the test needs the production deadline
    entered = threading.Event()
    release = threading.Event()

    def hold_writer():
        entered.set()
        assert release.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(hold_writer))
    try:
        assert await asyncio.to_thread(entered.wait, 5)
        with pytest.raises(CatalogRemoteError) as raised:
            # A mutation: reads such as the device list run on the read lane, not the writer.
            await client.call("auth.device.revoke.v2", {"owner_id": 1, "token_id": "token-1"})
        error = raised.value
        assert error.code == "resource_exhausted"
        assert error.retryable is True
        assert error.retry_after_ms is not None and error.retry_after_ms >= 1000
    finally:
        release.set()
        await blocked
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_writer_admission_close_fences_late_work(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    await daemon._projector_repair_task
    client = CatalogClient(socket_path)
    entered = threading.Event()
    release = threading.Event()

    def hold_writer():
        entered.set()
        assert release.wait(timeout=5)

    blocked = asyncio.create_task(daemon._run_store(hold_writer))
    try:
        assert await asyncio.to_thread(entered.wait, 5)
        closed = await client.call("writer.admission.close.v2")
        assert closed["writer_admission"]["accepting"] is False
        assert closed["writer_admission"]["depth"] == 1
        with pytest.raises(CatalogWriterClosed):
            await daemon._run_store(lambda: None)
        release.set()
        await blocked
        assert daemon._writer_stats.snapshot()["depth"] == 0
        reopened = await client.call("writer.admission.open.v2")
        assert reopened["writer_admission"]["accepting"] is True
        assert await daemon._run_store(lambda: "accepted") == "accepted"
    finally:
        release.set()
        if not blocked.done():
            await blocked
        await client.close()
        await daemon.close()


def test_writer_drops_expired_work_before_mutation(daemon_paths):
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    mutated = False

    def mutate():
        nonlocal mutated
        mutated = True

    with pytest.raises(CatalogWriterExpired):
        daemon._run_store_timed("mutate", time.perf_counter(), 0, mutate, (), {})
    assert mutated is False
    assert daemon._writer_stats.snapshot()["expired_before_execution"] == 1


@pytest.mark.asyncio
async def test_activation_receipt_survives_catalogd_restart_and_fences_mismatch(daemon_paths, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    image = "sha256:" + "a" * 64
    try:
        recorded = await client.call(
            "writer.admission.activation.record.v2",
            {"image_digest": image, "generation": "7"},
        )
        assert recorded["activation"]["image_digest"] == image
        assert recorded["activation"]["generation"] == "7"
        assert recorded["writer_admission"]["accepting"] is True
    finally:
        await client.close()
        await daemon.close()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        assert (await client.call("writer.admission.activation.read.v2"))["activation"]["generation"] == "7"
        assert (await client.call("ping.v2"))["writer_admission"]["accepting"] is False
        replaced = await client.call(
            "writer.admission.activation.record.v2",
            {"image_digest": "sha256:" + "b" * 64, "generation": "8"},
        )
        assert replaced["activation"]["generation"] == "8"
        assert replaced["writer_admission"]["accepting"] is True
        reopened = await client.call("writer.admission.open.v2")
        assert reopened["writer_admission"]["accepting"] is True
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_a_pending_deployment_scans_projector_repairs_only_after_writes_reopen(daemon_paths, monkeypatch):
    """The scan ran in the cutover window and held catalogd's interpreter while the
    deployer's readiness and served-read probe read the catalog (david010, 2.5 s)."""
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    scanned = threading.Event()
    scan = CatalogStore.scan_projector_repairs

    def recorded_scan(store):
        scanned.set()
        return scan(store)

    monkeypatch.setattr(CatalogStore, "scan_projector_repairs", recorded_scan)
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await asyncio.sleep(0.6)
        assert not scanned.is_set(), "the repair scan waits while writes are closed"
        assert not daemon._projector_repair_task.done()
        await client.call("writer.admission.open.v2")
        await asyncio.wait_for(daemon._projector_repair_task, timeout=10)
        assert scanned.is_set()
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_backfill_hatch_run_lineage_binds_parent_session(daemon_paths, tmp_path, monkeypatch):
    import json
    from zerg.catalogd.models import StorageSession
    from zerg.services.agents.automation_backfill import backfill_hatch_run_lineage

    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    await daemon._projector_repair_task

    parent_id = str(uuid4())
    child_id = str(uuid4())
    native_id = "ses_hatch_child_123"
    now = datetime.now(UTC)

    with daemon._engine.begin() as conn:
        conn.execute(
            StorageSession.__table__.insert(),
            [
                {
                    "session_id": parent_id,
                    "tenant_id": "1",
                    "owner_id": "1",
                    "machine_id": "cinder",
                    "provider": "omp",
                    "provider_session_id": "omp-parent-1",
                    "environment": "local",
                    "started_at": now,
                    "last_activity_at": now,
                    "created_at": now,
                    "updated_at": now,
                    "commit_seq": 1,
                },
                {
                    "session_id": child_id,
                    "tenant_id": "1",
                    "owner_id": "1",
                    "machine_id": "cinder",
                    "provider": "opencode",
                    "provider_session_id": native_id,
                    "environment": "local",
                    "started_at": now,
                    "last_activity_at": now,
                    "created_at": now,
                    "updated_at": now,
                    "commit_seq": 2,
                },
            ],
        )

    runs_dir = tmp_path / "runs"
    run_folder = runs_dir / "hatch_20261025_test"
    run_folder.mkdir(parents=True)
    (run_folder / "manifest.json").write_text(
        json.dumps(
            {
                "run_id": "hatch_20261025_test",
                "provenance": {"caller_session_id": parent_id},
                "provider_state": {"native_id": native_id},
            }
        ),
        encoding="utf-8",
    )

    monkeypatch.setattr("zerg.services.catalogd_supervisor.catalogd_paths", lambda: (database_path, socket_path))

    try:
        res = await asyncio.to_thread(backfill_hatch_run_lineage, runs_dir=runs_dir, apply=True, owner_id=1)
        assert res["manifests_scanned"] == 1
        assert res["manifests_with_lineage"] == 1
        assert res["resolved_children"] == 1
        assert res["applied_count"] == 1

        # Second run is a true no-op (applied_count == 0, already_converged_count == 1)
        res2 = await asyncio.to_thread(backfill_hatch_run_lineage, runs_dir=runs_dir, apply=True, owner_id=1)
        assert res2["applied_count"] == 0
        assert res2["already_converged_count"] == 1

        client = CatalogClient(socket_path)
        try:
            subagents = await client.call(
                "session.subagents.list.v2",
                {"session_id": parent_id, "owner_id": "1", "limit": 20},
            )
            assert len(subagents["children"]) == 1
            assert subagents["children"][0]["session_id"] == child_id
        finally:
            await client.close()
    finally:
        await daemon.close()


@pytest.mark.asyncio
async def test_a_subagent_list_read_waits_out_a_full_read_lane(daemon_paths):
    """The detail page reads its subagents beside transcript reads; busy read
    workers must delay that read, not turn it into a 503."""
    import threading

    from zerg.catalogd.server import CATALOG_INTERACTIVE_READ_WORKERS

    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    assert daemon._store is not None
    release = threading.Event()
    real_list = daemon._store.list_session_subagents
    calls = {"slow": 0}

    def slow_read(**kwargs):
        calls["slow"] += 1
        release.wait(5)
        return real_list(**kwargs)

    client = CatalogClient(socket_path)
    try:
        daemon._store.list_session_subagents = slow_read
        # Distinct sessions: identical reads would share one worker.
        holders = [
            asyncio.create_task(client.call("session.subagents.list.v2", {"session_id": str(uuid4()), "owner_id": "7"}))
            for _ in range(CATALOG_INTERACTIVE_READ_WORKERS)
        ]
        while calls["slow"] < CATALOG_INTERACTIVE_READ_WORKERS:
            await asyncio.sleep(0.01)
        daemon._store.list_session_subagents = real_list
        waiting = asyncio.create_task(client.call("session.subagents.list.v2", {"session_id": str(uuid4()), "owner_id": "7"}))
        await asyncio.sleep(0.2)
        assert not waiting.done()
        release.set()
        result = await waiting
        assert "children" in result
        await asyncio.gather(*holders)
    finally:
        release.set()
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_close_does_not_wait_on_a_client_idle_between_calls(daemon_paths):
    """Clients keep connections open between calls; shutdown closes the idle ones."""

    from zerg.catalogd.client import CatalogClient

    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, reuse_connections=True)
    await client.call("ping.v2")
    assert sum(len(idle) for idle in client._idle.values()) == 1
    await asyncio.wait_for(daemon.close(), timeout=5.0)
    await client.close()


def test_patch_store_global_updates_catalogd_handler_modules(monkeypatch):
    """patch_store_global must update store constants bound in catalogd handler modules too."""
    import zerg.catalogd.handlers.storage_projectors as storage_projectors
    import zerg.catalogd.store as store

    patch_store_global(monkeypatch, "SOURCE_RESUME_MAX_SOURCES", 3)
    assert store.SOURCE_RESUME_MAX_SOURCES == 3
    assert storage_projectors.SOURCE_RESUME_MAX_SOURCES == 3
