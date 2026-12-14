from __future__ import annotations

import hashlib
import json
import os
import shutil
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import uuid4

import pytest

from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon
from tests_lite.test_storage_v2_object_store import real_b2_store_or_skip
from zerg.catalogd.backup import BackupProofError
from zerg.catalogd.backup import restore_rehearsal
from zerg.catalogd.backup import verify_restore_point
from zerg.catalogd.backup import verify_staged
from zerg.catalogd.client import CatalogClient
from zerg.config import resolve_live_database_url
from zerg.config import sqlite_file_path
from zerg.storage_v2.media_objects import MediaObjectSpec
from zerg.storage_v2.media_objects import seal_media_object
from zerg.storage_v2.object_store import B2BackupMirrorObjectStore
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import RawRecord
from zerg.storage_v2.raw_objects import seal_raw_object
from zerg.storage_v2.remote_backup import mirror_restore_point
from zerg.storage_v2.remote_backup import restore_remote_rehearsal
from zerg.storage_v2.remote_backup import scrub_remote_restore_point
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import read_render_object
from zerg.storage_v2.render_objects import seal_render_object


@pytest.fixture
def backup_root() -> Path:
    root = Path("/tmp") / f"lhbk-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    yield root
    shutil.rmtree(root, ignore_errors=True)


def _render_manifest(*, sealed, generation_id) -> dict[str, object]:
    return {
        "generation_id": str(generation_id),
        "parser_revision": "backup-restore-v1",
        "ordering_revision": "semantic-order-v2",
        "object_id": sealed.object_id,
        "object_hash": sealed.object_hash,
        "payload_hash": sealed.payload_hash,
        "object_path": sealed.object_path,
        "uncompressed_size": sealed.uncompressed_size,
        "compressed_size": sealed.compressed_size,
        "event_count": sealed.event_count,
        "first_order_key": sealed.first_order_key,
        "last_order_key": sealed.last_order_key,
        "user_messages": sealed.user_messages,
        "assistant_messages": sealed.assistant_messages,
        "tool_calls": sealed.tool_calls,
        "abandoned_events": sealed.abandoned_events,
        "first_user_message_preview": sealed.first_user_message_preview,
        "last_visible_text_preview": sealed.last_visible_text_preview,
    }


def _raw_commit_params(
    *,
    sealed,
    spec: RawObjectSpec,
    now: datetime,
    render_state: str = "pending",
    render_manifest: dict[str, object] | None = None,
) -> dict[str, object]:
    return {
        "protocol_version": 2,
        "tenant_id": spec.tenant_id,
        "owner_id": "42",
        "session_id": str(spec.session_id),
        "machine_id": spec.machine_id,
        "provider": spec.provider,
        "opaque_source_id": spec.opaque_source_id,
        "source_epoch": str(spec.source_epoch),
        "predecessor_source_epoch": None,
        "epoch_opened_at": now.isoformat(),
        "range_kind": spec.range_kind,
        "range_start": spec.range_start,
        "range_end": spec.range_end,
        "record_hashes": list(sealed.record_hashes),
        "envelope_id": sealed.envelope_id,
        "object_hash": sealed.object_hash,
        "payload_hash": sealed.payload_hash,
        "compressed_hash": sealed.compressed_hash,
        "object_path": sealed.object_path,
        "uncompressed_size": sealed.uncompressed_size,
        "compressed_size": sealed.compressed_size,
        "provenance_kind": "native",
        "render_state": render_state,
        "media_refs": [],
        "projectors": ["render-v2", "search-v2"],
        "render_manifest": render_manifest,
        "session_facts": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": now.isoformat(),
            "last_activity_at": now.isoformat(),
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
        },
        "sealed_at": now.isoformat(),
    }


@pytest.mark.asyncio
@pytest.mark.timeout(60)
@pytest.mark.parametrize("remote_backend", ("filesystem", "b2"))
async def test_exact_backup_verify_and_blank_root_restore_without_monolith(backup_root: Path, remote_backend: str) -> None:
    if remote_backend == "b2" and os.environ.get("LONGHOUSE_B2_REAL_PROOF") != "1":
        pytest.skip("set LONGHOUSE_B2_REAL_PROOF=1 to run the disposable B2 proof")
    tmp_path = backup_root
    database_path = tmp_path / "live-catalog.db"
    socket_path = tmp_path / "catalogd.sock"
    data_root = tmp_path / "data"
    data_root.mkdir(mode=0o700)
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = uuid4()
    raw_spec = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=uuid4(),
        range_kind="byte_offset",
        range_start=0,
        range_end=6,
        records=(RawRecord(source_position=0, data=b"hello\n"),),
    )
    sealed_raw = seal_raw_object(data_root, raw_spec)
    render_generation = uuid4()
    render_spec = RenderObjectSpec(
        session_id=session_id,
        render_generation=render_generation,
        parser_revision="backup-restore-v1",
        ordering_revision="semantic-order-v2",
        machine_id=raw_spec.machine_id,
        provider=raw_spec.provider,
        opaque_source_id=raw_spec.opaque_source_id,
        source_epoch=raw_spec.source_epoch,
        source_envelope_id=sealed_raw.envelope_id,
        records=(
            RenderRecord(
                event_id="backup-restore-event",
                order_time_us=int(now.timestamp() * 1_000_000),
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="hello",
            ),
        ),
    )
    sealed_render = seal_render_object(data_root, render_spec)
    media_bytes = b"lossless-media"
    media_hash = hashlib.sha256(media_bytes).hexdigest()
    sealed_media = seal_media_object(
        data_root,
        MediaObjectSpec(media_hash=media_hash, mime_type="application/octet-stream", data=media_bytes),
    )
    (data_root / "search.db").write_bytes(b"disposable")
    (data_root / "longhouse.db").write_bytes(b"must-not-restore")

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    restore_point = tmp_path / "restore-point"
    try:
        await client.call(
            "storage.raw_object.commit.v2",
            _raw_commit_params(
                sealed=sealed_raw,
                spec=raw_spec,
                now=now,
                render_state="ready",
                render_manifest=_render_manifest(sealed=sealed_render, generation_id=render_generation),
            ),
        )
        await client.call(
            "storage.media.commit.v2",
            {
                "media_hash": sealed_media.media_hash,
                "state": "present",
                "mime_type": sealed_media.mime_type,
                "byte_size": sealed_media.byte_size,
                "object_path": sealed_media.object_path,
                "session_refs": [{"session_id": str(session_id), "envelope_id": sealed_raw.envelope_id, "ref_key": "inline:0"}],
                "observed_at": now.isoformat(),
            },
        )
        backup = await client.call(
            "backup.snapshot.create.v2",
            {"output_dir": str(restore_point), "data_root": str(data_root)},
            timeout_seconds=10,
        )
        assert int(backup["commit_seq"]) >= 2
        assert backup["object_count"] == 3
    finally:
        await client.close()
        await daemon.close()

    manifest_path = restore_point / "restore-manifest.json"
    manifest = json.loads(manifest_path.read_text())
    assert manifest["objects"] == sorted(manifest["objects"], key=lambda item: (item["path"], item["kind"], item["sha256"]))
    assert {item["kind"] for item in manifest["objects"]} == {"raw", "render", "media"}
    assert "created_at" not in manifest
    staged = verify_staged(snapshot=restore_point / "catalog.db", data_root=data_root, expected_sha256=manifest["catalog"]["sha256"])
    assert staged["objects"] == {"raw": 1, "media": 1, "render": 1}
    assert staged["object_bytes"] == sum(item["size"] for item in manifest["objects"])
    proof = verify_restore_point(manifest_path=manifest_path, data_root=data_root)
    assert proof["ok"] is True and proof["object_count"] == 3

    # Drop the loose tree from the read path before verifying backup, mirror
    # and a real catalog restart. No accidental reliance on the originals.
    from zerg.catalogd.pack import pack_snapshot
    from zerg.catalogd.pack import restore_pack
    from zerg.storage_v2.media_objects import read_media_object
    from zerg.storage_v2.raw_objects import read_raw_object

    bundle = tmp_path / "bundle"
    working = tmp_path / "working"
    catalog_digest = manifest["catalog"]["sha256"]
    pack_snapshot(snapshot=restore_point / "catalog.db", expected_sha256=catalog_digest, data_root=data_root, history=None, output=bundle)
    restore_pack(source=bundle, expected_sha256=catalog_digest, output=working)
    assert read_raw_object(working, sealed_raw.object_path, expected_object_hash=sealed_raw.object_hash).spec == raw_spec
    assert read_media_object(working, sealed_media.object_path, expected_media_hash=media_hash).data == media_bytes
    assert read_render_object(working, sealed_render.object_path, expected_object_hash=sealed_render.object_hash).spec == render_spec
    assert verify_staged(snapshot=working / "catalog.db", data_root=working, expected_sha256=catalog_digest) == staged

    packed_daemon = CatalogDaemon(database_path=working / "catalog.db", socket_path=tmp_path / "packed.sock")
    await packed_daemon.start()
    packed_client = CatalogClient(tmp_path / "packed.sock")
    try:
        second = await packed_client.call(
            "backup.snapshot.create.v2", {"output_dir": str(tmp_path / "next-backup"), "data_root": str(working)}, timeout_seconds=10
        )
        assert second["object_count"] == 3
        assert verify_restore_point(manifest_path=tmp_path / "next-backup" / "restore-manifest.json", data_root=working)["ok"]
    finally:
        await packed_client.close()
        await packed_daemon.close()
    restored = tmp_path / "blank-root"
    deployed_catalog = sqlite_file_path(resolve_live_database_url(f"sqlite:///{restored / 'longhouse.db'}"))
    assert deployed_catalog is not None
    rehearsal = restore_rehearsal(
        manifest_path=manifest_path,
        source_data_root=working,
        destination_root=restored,
        catalog_destination=deployed_catalog,
    )
    assert rehearsal["ok"] is True
    assert deployed_catalog.is_file()
    assert not (restored / "catalog.db").exists()
    assert not (restored / "longhouse.db").exists()
    assert not (restored / "search.db").exists()

    remote_store: FilesystemImmutableObjectStore | B2BackupMirrorObjectStore
    if remote_backend == "filesystem":
        remote_store = FilesystemImmutableObjectStore(tmp_path / "remote-mirror", tenant_id=raw_spec.tenant_id)
    else:
        remote_store = real_b2_store_or_skip()
    remote = mirror_restore_point(
        store=remote_store,
        tenant_id=raw_spec.tenant_id,
        manifest_path=manifest_path,
        data_root=working,
    )
    assert remote["object_count"] == 3 and remote["artifact_count"] == 5
    assert (
        scrub_remote_restore_point(
            store=remote_store,
            tenant_id=raw_spec.tenant_id,
            remote_manifest_key=str(remote["remote_manifest_key"]),
            remote_manifest_sha256=str(remote["remote_manifest_sha256"]),
        )["ok"]
        is True
    )
    remote_restored = tmp_path / "remote-blank-root"
    remote_catalog = sqlite_file_path(resolve_live_database_url(f"sqlite:///{remote_restored / 'longhouse.db'}"))
    assert remote_catalog is not None
    remote_rehearsal = restore_remote_rehearsal(
        store=remote_store,
        tenant_id=raw_spec.tenant_id,
        remote_manifest_key=str(remote["remote_manifest_key"]),
        remote_manifest_sha256=str(remote["remote_manifest_sha256"]),
        destination_root=remote_restored,
        catalog_destination=remote_catalog,
    )
    assert remote_rehearsal["ok"] is True and remote_rehearsal["object_count"] == 3
    assert (
        read_render_object(
            remote_restored,
            sealed_render.object_path,
            expected_object_hash=sealed_render.object_hash,
        ).spec
        == render_spec
    )

    restored_daemon = CatalogDaemon(database_path=deployed_catalog, socket_path=restored / "catalogd.sock")
    await restored_daemon.start()
    restored_client = CatalogClient(restored / "catalogd.sock")
    try:
        assert (await restored_client.call("ping.v2"))["ready"] is True
        timeline = await restored_client.call(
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
        detail = await restored_client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert detail["found"] is True
        raw_manifest = await restored_client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(session_id), "owner_id": "42", "after_source_key": None, "limit": 10},
        )
        assert raw_manifest["objects"][0]["object_hash"] == sealed_raw.object_hash
        assert (
            read_render_object(
                restored,
                sealed_render.object_path,
                expected_object_hash=sealed_render.object_hash,
            ).spec
            == render_spec
        )
    finally:
        await restored_client.close()
        await restored_daemon.close()

    deleted_daemon = CatalogDaemon(database_path=database_path, socket_path=tmp_path / "deleted-catalogd.sock")
    await deleted_daemon.start()
    deleted_client = CatalogClient(tmp_path / "deleted-catalogd.sock")
    deleted_restore_point = tmp_path / "deleted-restore-point"
    try:
        await deleted_client.call(
            "storage.session.delete.v2",
            {
                "session_id": str(session_id),
                "deletion_id": str(uuid4()),
                "reason": "user_requested",
                "deleted_at": (now.replace(microsecond=0)).isoformat(),
            },
        )
        deleted_backup = await deleted_client.call(
            "backup.snapshot.create.v2",
            {"output_dir": str(deleted_restore_point), "data_root": str(data_root)},
            timeout_seconds=10,
        )
        assert deleted_backup["object_count"] == 0
    finally:
        await deleted_client.close()
        await deleted_daemon.close()

    deleted_remote = mirror_restore_point(
        store=remote_store,
        tenant_id=raw_spec.tenant_id,
        manifest_path=deleted_restore_point / "restore-manifest.json",
        data_root=data_root,
    )
    deleted_destination = tmp_path / "deleted-remote-blank-root"
    assert (
        restore_remote_rehearsal(
            store=remote_store,
            tenant_id=raw_spec.tenant_id,
            remote_manifest_key=str(deleted_remote["remote_manifest_key"]),
            remote_manifest_sha256=str(deleted_remote["remote_manifest_sha256"]),
            destination_root=deleted_destination,
        )["ok"]
        is True
    )
    deleted_restored_daemon = CatalogDaemon(
        database_path=deleted_destination / "catalog.db", socket_path=deleted_destination / "catalogd.sock"
    )
    await deleted_restored_daemon.start()
    deleted_restored_client = CatalogClient(deleted_destination / "catalogd.sock")
    try:
        restored_deleted = await deleted_restored_client.call("storage.session.read.v2", {"session_id": str(session_id)})
        assert restored_deleted["found"] is False and restored_deleted["deleted"] is True
    finally:
        await deleted_restored_client.close()
        await deleted_restored_daemon.close()

    raw_path = data_root / sealed_raw.object_path
    original = raw_path.read_bytes()
    raw_path.write_bytes(original + b"corrupt")
    with pytest.raises(BackupProofError, match="raw object is missing or truncated"):
        verify_restore_point(manifest_path=manifest_path, data_root=data_root)


@pytest.mark.asyncio
async def test_write_completes_during_frozen_snapshot(backup_root: Path) -> None:
    import asyncio
    import sqlite3
    import time

    database = backup_root / "live.db"
    socket = backup_root / "writer.sock"
    output = backup_root / "snapshot"
    with sqlite3.connect(database) as seed:
        seed.execute("CREATE TABLE padding(data BLOB)")
        seed.execute("INSERT INTO padding VALUES (zeroblob(33554432))")
    seed.close()
    daemon = CatalogDaemon(database_path=database, socket_path=socket)
    await daemon.start()
    client = CatalogClient(socket)
    writer = CatalogClient(socket)
    start = time.monotonic()
    task = asyncio.create_task(
        client.call("backup.snapshot.create.v2", {"output_dir": str(output), "data_root": str(backup_root)}, timeout_seconds=15)
    )
    try:
        async with asyncio.timeout(10):
            while not any(p.stat().st_size > 0 for p in output.glob(".catalog-snapshot-*.db")):
                if task.done():
                    await task
                    pytest.fail("snapshot finished before the overlap test")
                await asyncio.sleep(0.001)
        email = "during-copy@example.test"
        sent = time.monotonic()
        await writer.call(
            "auth.user.resolve_local.v2",
            {
                "email": email,
                "provider": "local",
                "provider_user_id": email,
                "role": "USER",
                "adopt_existing": False,
                "require_email_match": False,
                "max_users": None,
                "promote_role": True,
            },
            timeout_seconds=10,
        )
        elapsed = time.monotonic() - sent
        overlap = not (output / "catalog.db").exists()
        await task
        print(f"snapshot_ms={(time.monotonic() - start) * 1000:.1f} writer_ms={elapsed * 1000:.1f} overlapped={overlap}")
        for path, expected in [(database, 1), (output / "catalog.db", 0)]:
            with sqlite3.connect(path) as db:
                assert db.execute("SELECT count(*) FROM users WHERE email=?", (email,)).fetchone()[0] == expected
            db.close()
        assert overlap
    finally:
        await asyncio.gather(task, return_exceptions=True)
        await client.close()
        await writer.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_snapshot_requires_superseded_raw_until_reclaimed(backup_root: Path) -> None:
    from tests_lite.test_reclaim_retired_raw import _replace

    socket = backup_root / "writer.sock"
    output = backup_root / "snapshot"
    daemon = CatalogDaemon(database_path=backup_root / "live.db", socket_path=socket)
    await daemon.start()
    client = CatalogClient(socket)
    try:
        previous, _ = await _replace(
            client, backup_root, source="rewritten", old=(b"unique history\n",), new=(b"replacement\n",), now=datetime.now(UTC)
        )
        result = await client.call(
            "backup.snapshot.create.v2", {"output_dir": str(output), "data_root": str(backup_root)}, timeout_seconds=10
        )
        assert result["object_count"] == 2
    finally:
        await client.close()
        await daemon.close()

    manifest = output / "restore-manifest.json"
    assert verify_restore_point(manifest_path=manifest, data_root=backup_root)["ok"]
    catalog = output / "catalog.db"
    digest = json.loads(manifest.read_text())["catalog"]["sha256"]
    with pytest.raises(BackupProofError, match="catalog snapshot hash mismatch"):
        verify_staged(snapshot=catalog, data_root=backup_root, expected_sha256="0" * 64)
    wal = output / "catalog.db-wal"
    wal.write_bytes(b"pending")
    with pytest.raises(BackupProofError, match="standalone"):
        verify_staged(snapshot=catalog, data_root=backup_root, expected_sha256=digest)
    wal.unlink()
    old = backup_root / previous["object_path"]
    old.write_bytes(b"x" * old.stat().st_size)
    with pytest.raises(BackupProofError, match="raw object hash mismatch"):
        verify_staged(snapshot=catalog, data_root=backup_root, expected_sha256=digest)
    old.unlink()
    with pytest.raises(BackupProofError, match="raw object is missing or truncated"):
        verify_staged(snapshot=catalog, data_root=backup_root, expected_sha256=digest)
    with pytest.raises(BackupProofError, match="raw object is missing or truncated"):
        verify_restore_point(manifest_path=manifest, data_root=backup_root)


@pytest.mark.asyncio
async def test_transfer_omits_only_proven_duplicates_and_boots_without_source(backup_root: Path) -> None:
    import sqlite3

    from tests_lite.test_reclaim_retired_raw import _replace
    from zerg.catalogd.transfer import prepare_transfer
    from zerg.storage_v2.raw_objects import read_raw_object

    root = backup_root / "objects"
    root.mkdir()
    frozen = backup_root / "snapshot"
    socket = backup_root / "writer.sock"
    daemon = CatalogDaemon(database_path=backup_root / "live.db", socket_path=socket)
    await daemon.start()
    client = CatalogClient(socket)
    try:
        now = datetime.now(UTC)
        duplicate, live = await _replace(client, root, source="dup", old=(b"a\n", b"a\n"), new=(b"a\n", b"a\n", b"b\n"), now=now)
        unique, other = await _replace(client, root, source="unique", old=(b"a\n", b"lost\n"), new=(b"a\n",), now=now)
        await client.call("backup.snapshot.create.v2", {"output_dir": str(frozen), "data_root": str(root)}, timeout_seconds=10)
    finally:
        await client.close()
        await daemon.close()
    catalog = frozen / "catalog.db"
    with sqlite3.connect(catalog) as db:
        db.execute("PRAGMA journal_mode=WAL")
        db.execute("CREATE TABLE scratch(payload BLOB)")
        db.execute("INSERT INTO scratch VALUES (zeroblob(2097152))")
        db.execute("DROP TABLE scratch")
    db.close()
    digest = hashlib.sha256(catalog.read_bytes()).hexdigest()
    output = backup_root / "out"
    args = dict(snapshot=catalog, data_root=root, expected_sha256=digest, output=output)
    result = prepare_transfer(**args)
    assert result["catalog_bytes_before"] - result["catalog_bytes_after"] > 1024 * 1024
    assert result["duplicates_omitted"] == 1
    assert result["bytes_avoided"] == duplicate["compressed_size"]
    assert verify_staged(snapshot=catalog, data_root=root, expected_sha256=digest)["objects"]["raw"] == 4
    with pytest.raises(BackupProofError, match="new output"):
        prepare_transfer(**args)
    paths = (output / "objects.list").read_bytes().decode().split("\0")
    assert paths.pop() == ""
    assert sorted(paths) == sorted(item["object_path"] for item in (live, unique, other))
    target = output / "objects"
    for path in paths:
        (target / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(root / path, target / path)
    (root / duplicate["object_path"]).write_bytes(b"broken")
    with pytest.raises(BackupProofError, match="unreadable raw"):
        prepare_transfer(**{**args, "output": backup_root / "failed"})
    assert not (backup_root / "failed").exists()
    shutil.rmtree(root)
    staged = output / "catalog.db"
    assert staged.read_bytes()[18:20] == catalog.read_bytes()[18:20] == b"\x02\x02"
    verified = verify_staged(snapshot=staged, data_root=target, expected_sha256=result["catalog_sha256"])
    assert verified["object_bytes"] == result["object_bytes"]
    assert verified["objects"]["raw"] == 3
    assert read_raw_object(target, unique["object_path"], expected_object_hash=unique["object_hash"]).spec.records[-1].data == b"lost\n"
    daemon = CatalogDaemon(database_path=staged, socket_path=socket)
    await daemon.start()
    client = CatalogClient(socket)
    try:
        for item in (live, other):
            assert (await client.call("storage.session.read.v2", {"session_id": item["session_id"]}))["found"]
    finally:
        await client.close()
        await daemon.close()
