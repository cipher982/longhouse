"""The tenant stored-byte ceiling counts what the tenant actually stores on disk.

It used to sum only the catalog's raw, render and media objects, so the catalog
and search databases (and their WAL), the native-state cache, input
attachments, bug reports and the older archive grew past any ceiling unseen,
and several write paths never asked for admission at all.
"""

from __future__ import annotations

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import time
from types import SimpleNamespace
from uuid import uuid4

import pytest
from fastapi import FastAPI
from fastapi import HTTPException
from fastapi.testclient import TestClient

from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.routers import agents_storage_v2
from zerg.services import storage_telemetry_snapshot as telemetry
from zerg.services.historical_admission import reset_historical_admission_for_tests
from zerg.services.tenant_disk_usage import last_tenant_disk_scan
from zerg.services.tenant_disk_usage import scan_tenant_disk_usage

OBJECT_BYTES = 1_000


def _write(path, size: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"x" * size)


@pytest.fixture
def data_dir(tmp_path, monkeypatch):
    root = tmp_path / "data"
    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(root / "objects-v2"))
    monkeypatch.setenv("LONGHOUSE_EXPORT_ROOT", str(root / "exports"))
    # Counted: databases and WAL, caches and uploads, the older archive.
    _write(root / "longhouse-live.db", 1_000)
    _write(root / "longhouse-live.db-wal", 500)
    _write(root / "search.db", 300)
    _write(root / "continuation-state" / "1" / "snapshot.zst", 200)
    _write(root / "bug-reports" / "r1" / "image.png", 100)
    _write(root / "attachments" / "s1" / "a.bin", 50)
    _write(root / "archive" / "tenants" / "t" / "chunk", 25)
    # Not counted here: catalog-counted objects, a user's own export, the model.
    _write(root / "objects-v2" / "raw" / "aa" / "object", 10_000)
    _write(root / "exports" / "42" / "e1" / "files" / "export.zip", 9_999)
    _write(root / "models" / "embedding" / "model.onnx", 7_777)
    reset_historical_admission_for_tests()
    telemetry.reset_storage_telemetry_snapshot_for_tests()
    yield root
    telemetry.reset_storage_telemetry_snapshot_for_tests()
    reset_historical_admission_for_tests()


def _install_snapshot(monkeypatch, *, disk_bytes: int | None) -> None:
    payload = {
        "objects": {
            "raw": {"count": 1, "bytes": OBJECT_BYTES},
            "render": {"count": 0, "bytes": 0},
            "media": {"count": 0, "bytes": 0},
        },
        "projectors": [],
    }
    monkeypatch.setattr(
        telemetry,
        "_snapshot",
        telemetry.StorageTelemetrySnapshot(payload, time.monotonic(), time.time(), None, disk_bytes),
    )


def test_disk_scan_counts_everything_but_catalog_objects_exports_and_the_model(data_dir):
    usage = scan_tenant_disk_usage(data_dir)
    assert usage.bytes == 1_000 + 500 + 300 + 200 + 100 + 50 + 25
    assert usage.files == 7


@pytest.mark.asyncio
async def test_refresh_folds_the_disk_scan_into_total_stored_bytes(data_dir, monkeypatch):
    _install_snapshot(monkeypatch, disk_bytes=None)
    monkeypatch.setattr(telemetry, "scan_tenant_disk_usage", lambda: scan_tenant_disk_usage(data_dir))
    assert telemetry.get_storage_telemetry_snapshot().total_stored_bytes == OBJECT_BYTES

    usage = await telemetry.refresh_tenant_disk_usage(force=True)

    assert usage is not None and usage.bytes == 2_175
    assert telemetry.get_storage_telemetry_snapshot().total_stored_bytes == OBJECT_BYTES + 2_175


@pytest.mark.asyncio
async def test_database_and_cache_bytes_hold_writes_at_the_ceiling(data_dir, monkeypatch):
    # Objects alone (1000) are under a 3000-byte ceiling; with the 2175 bytes
    # of databases, caches and uploads the tenant is over it.
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "3000")
    _install_snapshot(monkeypatch, disk_bytes=None)
    await agents_storage_v2.admit_storage_write(admitted_bytes=10, path="input_attachments")

    _install_snapshot(monkeypatch, disk_bytes=scan_tenant_disk_usage(data_dir).bytes)
    with pytest.raises(HTTPException) as refused:
        await agents_storage_v2.admit_storage_write(admitted_bytes=10, path="input_attachments")
    assert refused.value.status_code == 503
    assert refused.value.detail["details"]["reason"] == "stored_byte_ceiling"
    assert refused.value.detail["details"]["stored_bytes"] == OBJECT_BYTES + 2_175

    # A data export is never refused for the ceiling, only for a full disk.
    await agents_storage_v2.admit_storage_write(admitted_bytes=0, path="data_export", enforce_stored_ceiling=False)


def test_native_state_upload_asks_for_admission_before_writing(data_dir, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "3000")
    _install_snapshot(monkeypatch, disk_bytes=scan_tenant_disk_usage(data_dir).bytes)

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.raw_manifest.v2"
            return {"found": True, "deleted": False}

    async def never_store(**_kwargs):
        raise AssertionError("native state was written past the ceiling")

    monkeypatch.setattr(agents_storage_v2, "get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr("zerg.services.continuation_native_state.store_native_state_stream", never_store)
    app = FastAPI()
    app.include_router(agents_storage_v2.router)
    app.dependency_overrides[verify_agents_caller] = lambda: SimpleNamespace(owner_id=1, device_id="laptop")
    app.dependency_overrides[require_single_tenant] = lambda: None

    response = TestClient(app).put(
        f"/agents/storage/v2/sessions/{uuid4()}/native-state",
        content=b"z" * 64,
        headers={"X-Longhouse-Provider": "antigravity", "X-Longhouse-State-Sha256": "a" * 64},
    )

    assert response.status_code == 503
    assert response.json()["detail"]["details"]["reason"] == "stored_byte_ceiling"
    assert response.headers["retry-after"] == "300"


@pytest.mark.asyncio
async def test_small_user_writes_get_headroom_past_the_ceiling_then_a_final_answer(data_dir, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "3000")
    monkeypatch.setenv("LONGHOUSE_SMALL_WRITE_HEADROOM_BYTES", "1000")
    # 1000 objects + 2175 on disk = 3175: over the ceiling, inside the headroom.
    _install_snapshot(monkeypatch, disk_bytes=scan_tenant_disk_usage(data_dir).bytes)
    await agents_storage_v2.admit_storage_write(admitted_bytes=10, path="input_attachments", small_write=True)
    with pytest.raises(HTTPException) as history:
        await agents_storage_v2.admit_storage_write(admitted_bytes=10, path="native_state")
    assert history.value.status_code == 503  # bulk writes still pause, retryably

    # Past the headroom too: a distinct, final answer the phone must not retry.
    _install_snapshot(monkeypatch, disk_bytes=5_000)
    with pytest.raises(HTTPException) as full:
        await agents_storage_v2.admit_storage_write(admitted_bytes=10, path="input_attachments", small_write=True)
    assert full.value.status_code == 507
    assert full.value.detail["code"] == "storage_ceiling"
    assert "out of storage" in full.value.detail["message"]


@pytest.mark.asyncio
async def test_image_send_checks_session_ownership_before_storage(data_dir, monkeypatch):
    import io

    from starlette.datastructures import Headers
    from starlette.datastructures import UploadFile

    import zerg.routers.session_inputs_attachments as route

    png = (
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00"
        b"\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9c"
        b"c\xfc\xcf\xc0P\x0f\x00\x05\x01\x01\x02\xb4\x9d\xb1\xa6\x00\x00\x00"
        b"\x00IEND\xaeB`\x82"
    )
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "3000")
    monkeypatch.setenv("LONGHOUSE_SMALL_WRITE_HEADROOM_BYTES", "0")
    _install_snapshot(monkeypatch, disk_bytes=5_000)
    owned = {"yes": False}

    def load_session(_db, session_id, *, owner_id):
        if not owned["yes"]:
            raise HTTPException(status_code=404, detail="Session not found")
        return SimpleNamespace(id=session_id)

    monkeypatch.setattr(route, "_load_session_for_continuation", load_session)

    async def send():
        return await route.create_session_input_with_attachments(
            model=None,
            effort=None,
            session_id=str(uuid4()),
            request=SimpleNamespace(headers={}, url=SimpleNamespace(scheme="http", netloc="testserver")),
            text="look",
            intent="auto",
            client_request_id=f"req-{uuid4()}",
            attachments=[UploadFile(file=io.BytesIO(png), filename="a.png", headers=Headers({"content-type": "image/png"}))],
            user_agent="Longhouse-iOS",
            db=None,
            current_user=SimpleNamespace(id=7),
        )

    with pytest.raises(HTTPException) as not_yours:
        await send()
    assert not_yours.value.status_code == 404

    owned["yes"] = True
    with pytest.raises(HTTPException) as full:
        await send()
    assert full.value.status_code == 507
    assert full.value.detail["error_code"] == "storage_ceiling"
    assert full.value.detail["disposition"] == "rejected"
    assert "out of storage" in full.value.detail["message"]


@pytest.mark.asyncio
async def test_a_restart_starts_from_the_kept_scan_and_defers_the_walk(data_dir, monkeypatch):
    # A boot used to walk the data directory at once (7 s of a Python thread on
    # david010) while every client reconnected. The last scan is kept, not
    # counted, and a restarted host starts from it with the next walk deferred.
    first = scan_tenant_disk_usage(data_dir)
    assert (data_dir / ".tenant-disk-usage.json").exists()
    assert scan_tenant_disk_usage(data_dir).bytes == first.bytes == 2_175

    monkeypatch.setattr(telemetry, "last_tenant_disk_scan", lambda: telemetry.__dict__["_kept"])
    monkeypatch.setitem(
        telemetry.__dict__, "_kept", __import__("zerg.services.tenant_disk_usage", fromlist=["x"]).last_tenant_disk_scan(data_dir)
    )
    walks: list[int] = []
    monkeypatch.setattr(telemetry, "scan_tenant_disk_usage", lambda: walks.append(1) or scan_tenant_disk_usage(data_dir))
    _install_snapshot(monkeypatch, disk_bytes=None)

    seeded = telemetry.seed_tenant_disk_usage_from_last_scan()
    assert seeded is not None and seeded.bytes == 2_175
    assert telemetry.get_storage_telemetry_snapshot().total_stored_bytes == OBJECT_BYTES + 2_175
    assert await telemetry.refresh_tenant_disk_usage() is seeded
    assert walks == []
