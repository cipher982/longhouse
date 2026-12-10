"""Retired render objects are reclaimed, rows and files, and nothing else is.

A source-epoch replacement retires the predecessor's raw and render rows. Raw
stays (it may hold turns the replacement dropped); render is derived, so the
reclaim deletes retired render rows older than a cutoff and then their files.
"""

from __future__ import annotations

import hashlib
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy import text

from tests_lite.test_catalogd_storage_v2 import _catalog_client
from tests_lite.test_catalogd_storage_v2 import _raw_params
from tests_lite.test_catalogd_storage_v2 import _render_manifest
from tests_lite.test_catalogd_storage_v2 import daemon_paths  # noqa: F401
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.services.render_reclaim import reclaim_retired_render
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore


def _write_object(root: Path, object_path: str, data: bytes) -> str:
    path = root / object_path
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return hashlib.sha256(data).hexdigest()


async def _replace_one_epoch(client, *, now: datetime) -> tuple[dict, dict]:
    session_id = uuid4()
    generation_id = uuid4()
    old_epoch = uuid4()
    new_epoch = uuid4()
    old = _raw_params(epoch=old_epoch, session_id=session_id, start=0, end=4, records=(b"old\n",), sealed_at=now)
    old.update(
        render_state="ready",
        render_manifest=_render_manifest(generation_id, seed=b"old", source_epoch=old_epoch),
        projectors=["search-v2"],
    )
    await client.call("storage.raw_object.commit.v2", old)
    new = _raw_params(
        epoch=new_epoch,
        predecessor=old_epoch,
        session_id=session_id,
        start=0,
        end=4,
        records=(b"new\n",),
        sealed_at=now + timedelta(seconds=1),
    )
    new.update(
        render_state="ready",
        render_manifest=_render_manifest(generation_id, seed=b"new", source_epoch=new_epoch),
        projectors=["search-v2"],
    )
    receipt = await client.call("storage.raw_object.commit.v2", new)
    new["_commit_seq"] = int(receipt["receipt"]["commit_seq"])
    return old, new


def _counts(database_path: Path) -> dict[str, int]:
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        return {
            "render_live": connection.execute(text("SELECT count(*) FROM render_objects WHERE retired_at IS NULL")).scalar_one(),
            "render_retired": connection.execute(text("SELECT count(*) FROM render_objects WHERE retired_at IS NOT NULL")).scalar_one(),
            "raw_retired": connection.execute(text("SELECT count(*) FROM raw_objects WHERE retired_at IS NOT NULL")).scalar_one(),
            "raw_live": connection.execute(text("SELECT count(*) FROM raw_objects WHERE retired_at IS NULL")).scalar_one(),
        }


@pytest.mark.asyncio
async def test_reclaim_deletes_old_retired_render_rows_and_files_and_keeps_raw(daemon_paths, tmp_path):  # noqa: F811
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    store_root = tmp_path / "objects-v2"
    try:
        old, new = await _replace_one_epoch(client, now=now)
        assert _counts(database_path) == {"render_live": 1, "render_retired": 1, "raw_retired": 1, "raw_live": 1}
        old_render = old["render_manifest"]
        new_render = new["render_manifest"]
        # The manifests' object_hash stands in for the hash of the file bytes.
        engine = create_catalog_engine(database_path)
        with engine.begin() as connection:
            for manifest, data in ((old_render, b"old-bytes"), (new_render, b"new-bytes")):
                digest = _write_object(store_root, manifest["object_path"], data)
                connection.execute(
                    text("UPDATE render_objects SET object_hash = :h WHERE object_id = :o"),
                    {"h": digest, "o": manifest["object_id"]},
                )
        store = FilesystemImmutableObjectStore(store_root)

        # Retired just now: younger than the cutoff, so nothing moves.
        young = await reclaim_retired_render(client, store, retired_before=now - timedelta(days=7), max_rows=None, pause_seconds=0)
        assert young["rows_deleted"] == 0
        assert (store_root / old_render["object_path"]).exists()

        reclaimed = await reclaim_retired_render(client, store, retired_before=now + timedelta(days=1), max_rows=None, pause_seconds=0)
        assert reclaimed["rows_deleted"] == 1
        assert reclaimed["files_deleted"] == 1
        assert reclaimed["bytes_freed"] == int(old_render["compressed_size"])
        assert reclaimed["files_unverifiable"] == 0
        assert not (store_root / old_render["object_path"]).exists()
        assert (store_root / new_render["object_path"]).exists()
        # Raw is never touched: the retired predecessor may hold dropped turns.
        assert _counts(database_path) == {"render_live": 1, "render_retired": 0, "raw_retired": 1, "raw_live": 1}

        # The live render is still served.
        page = await client.call(
            "storage.session.render_objects.list.v2",
            {
                "session_id": new["session_id"],
                "generation_id": new_render["generation_id"],
                "snapshot_revision": new["_commit_seq"],
                "after_object_id": None,
                "limit": 100,
            },
        )
        assert [row["source_envelope_id"] for row in page["objects"]] == [new["envelope_id"]]

        # A rerun finds nothing left.
        again = await reclaim_retired_render(client, store, retired_before=now + timedelta(days=1), max_rows=None, pause_seconds=0)
        assert again["rows_deleted"] == 0
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_reclaim_rejects_a_half_cursor(daemon_paths):  # noqa: F811
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as error:
            await client.call(
                "storage.render.retired.reclaim.v2",
                {"retired_before": datetime.now(UTC).isoformat(), "limit": 10, "after_revision": "5", "after_rowid": None},
            )
        assert error.value.code == "invalid_cursor"
    finally:
        await client.close()
        await daemon.close()


def _insert_render(connection, *, object_id: str, object_hash: str, retired_at: datetime | None, revision: int | None) -> None:
    connection.execute(
        text(
            "INSERT INTO render_objects (object_id, generation_id, session_id, source_envelope_id, object_hash, payload_hash,"
            " object_path, uncompressed_size, compressed_size, event_count, commit_seq, created_at, retired_at,"
            " retirement_revision) VALUES (:o, :g, :s, :e, :h, :h, :p, 10, 8, 1, 1, :c, :r, :v)"
        ),
        {
            "o": object_id,
            "g": str(uuid4()),
            "s": str(uuid4()),
            "e": hashlib.sha256(object_id.encode()).hexdigest(),
            "h": object_hash,
            "p": f"render/v2/{object_hash[:2]}/{object_hash}.zst",
            "c": datetime(2026, 1, 1, tzinfo=UTC),
            "r": retired_at,
            "v": revision,
        },
    )


def test_reclaim_pages_in_revision_order_skips_shared_hashes_and_stops_at_the_cutoff(tmp_path):
    engine = create_catalog_engine(tmp_path / "live.db")
    initialize_catalog_schema(engine)
    old = datetime(2026, 1, 1, tzinfo=UTC)
    shared_hash = "a" * 64
    with engine.begin() as connection:
        _insert_render(connection, object_id="live", object_hash=shared_hash, retired_at=None, revision=None)
        _insert_render(connection, object_id="shared", object_hash=shared_hash, retired_at=old, revision=1)
        for index in range(5):
            _insert_render(connection, object_id=f"old-{index}", object_hash=f"{index:064x}", retired_at=old, revision=2 + index)
        _insert_render(connection, object_id="young", object_hash="b" * 64, retired_at=datetime(2026, 6, 1, tzinfo=UTC), revision=99)
    store = CatalogStore(engine)
    cutoff = datetime(2026, 3, 1, tzinfo=UTC)

    first = store.reclaim_retired_render_objects(retired_before=cutoff, limit=3)
    assert first["skipped_shared"] == 1
    assert first["deleted_rows"] == 2
    assert first["done"] is False
    pages = [first]
    while not pages[-1]["done"]:
        pages.append(
            store.reclaim_retired_render_objects(
                retired_before=cutoff,
                limit=3,
                after_revision=int(pages[-1]["next_revision"]),
                after_rowid=int(pages[-1]["next_rowid"]),
            )
        )
    assert sum(page["deleted_rows"] for page in pages) == 5
    # The shared row is not read again once the cursor passes it.
    assert sum(page["skipped_shared"] for page in pages) == 1
    with engine.connect() as connection:
        remaining = {row[0] for row in connection.execute(text("SELECT object_id FROM render_objects"))}
    assert remaining == {"live", "shared", "young"}


@pytest.mark.asyncio
async def test_reclaim_keeps_the_retired_render_while_its_replacement_is_unrendered(daemon_paths, tmp_path):  # noqa: F811
    """A raw-only replacement leaves the retired render as the only rendering of that history."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    store_root = tmp_path / "objects-v2"
    try:
        session_id = uuid4()
        old_epoch, new_epoch = uuid4(), uuid4()
        old = _raw_params(epoch=old_epoch, session_id=session_id, start=0, end=4, records=(b"old\n",), sealed_at=now, provider="cursor")
        old.update(
            render_state="ready",
            render_manifest=_render_manifest(uuid4(), seed=b"old", source_epoch=old_epoch, provider="cursor"),
            projectors=["search-v2"],
        )
        await client.call("storage.raw_object.commit.v2", old)
        new = _raw_params(
            epoch=new_epoch,
            predecessor=old_epoch,
            session_id=session_id,
            start=0,
            end=4,
            records=(b"new\n",),
            sealed_at=now + timedelta(seconds=1),
            provider="cursor",
        )
        new.update(render_state="pending", render_manifest=None, projectors=["search-v2"])
        await client.call("storage.raw_object.commit.v2", new)
        assert _counts(database_path)["render_retired"] == 1
        store = FilesystemImmutableObjectStore(store_root)

        result = await reclaim_retired_render(client, store, retired_before=now + timedelta(days=1), max_rows=None, pause_seconds=0)

        assert result["rows_deleted"] == 0
        assert result["skipped_unrendered"] == 1
        assert _counts(database_path)["render_retired"] == 1
    finally:
        await client.close()
        await daemon.close()
