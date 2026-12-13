"""Retired raw files are reclaimed only when every record lives on in live raw of the same source."""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy import text

from tests_lite._storage_v2_helpers import _catalog_client
from tests_lite._storage_v2_helpers import _raw_params
from tests_lite._storage_v2_helpers import daemon_paths  # noqa: F401
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon
from zerg.catalogd.schema import create_catalog_engine
from zerg.services.raw_reclaim import reclaim_cutoff
from zerg.services.raw_reclaim import reclaim_retired_raw
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import RawRecord
from zerg.storage_v2.raw_objects import seal_raw_object


def _sealed(
    root: Path,
    *,
    epoch: UUID,
    session_id: UUID,
    records: tuple[bytes, ...],
    sealed_at: datetime,
    source: str,
    predecessor: UUID | None = None,
) -> dict:
    end = sum(len(record) for record in records)
    params = _raw_params(
        epoch=epoch,
        session_id=session_id,
        start=0,
        end=end,
        records=records,
        sealed_at=sealed_at,
        predecessor=predecessor,
        opaque_source_id=source,
    )
    positions, offset = [], 0
    for record in records:
        positions.append(RawRecord(source_position=offset, data=record))
        offset += len(record)
    sealed = seal_raw_object(
        root,
        RawObjectSpec(
            tenant_id="tenant-a",
            machine_id="cinder",
            session_id=session_id,
            provider="codex",
            opaque_source_id=source,
            source_epoch=epoch,
            range_kind="byte_offset",
            range_start=0,
            range_end=end,
            records=tuple(positions),
        ),
    )
    params.update(
        envelope_id=sealed.envelope_id,
        object_hash=sealed.object_hash,
        payload_hash=sealed.payload_hash,
        compressed_hash=sealed.compressed_hash,
        object_path=sealed.object_path,
        uncompressed_size=sealed.uncompressed_size,
        compressed_size=sealed.compressed_size,
        record_hashes=list(sealed.record_hashes),
    )
    return params


async def _replace(client, root: Path, *, source: str, old: tuple[bytes, ...], new: tuple[bytes, ...], now: datetime) -> tuple[dict, dict]:
    session_id, old_epoch, new_epoch = uuid4(), uuid4(), uuid4()
    first = _sealed(root, epoch=old_epoch, session_id=session_id, records=old, sealed_at=now, source=source)
    await client.call("storage.raw_object.commit.v2", first)
    second = _sealed(
        root,
        epoch=new_epoch,
        session_id=session_id,
        records=new,
        sealed_at=now + timedelta(seconds=1),
        source=source,
        predecessor=old_epoch,
    )
    await client.call("storage.raw_object.commit.v2", second)
    return first, second


def _rows(database_path: Path) -> dict[str, tuple]:
    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        return {
            row[0]: (row[1], row[2])
            for row in connection.execute(text("SELECT envelope_id, retired_at IS NOT NULL, reclaimed_at IS NOT NULL FROM raw_objects"))
        }


@pytest.mark.asyncio
async def test_reclaims_a_duplicate_and_keeps_a_copy_with_dropped_records(daemon_paths, tmp_path):  # noqa: F811
    database_path, socket_path = daemon_paths
    root = tmp_path / "objects-v2"
    root.mkdir()
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    store = FilesystemImmutableObjectStore(root)
    try:
        # A parser replay: the same records shipped again, plus one more.
        replay_old, replay_new = await _replace(
            client, root, source="replay.jsonl", old=(b"a\n", b"b\n"), new=(b"a\n", b"b\n", b"c\n"), now=now
        )
        # A replacement that dropped a turn: the retired copy is its only home.
        dropped_old, dropped_new = await _replace(client, root, source="dropped.jsonl", old=(b"a\n", b"lost\n"), new=(b"a\n",), now=now)
        retired_before = datetime.now(UTC) + timedelta(minutes=1)

        counted = await reclaim_retired_raw(client, store, retired_before=retired_before, dry_run=True)
        assert counted["error"] is None and counted["complete"] is True
        assert (counted["objects_checked"], counted["objects_covered"], counted["objects_unique"]) == (2, 1, 1)
        assert counted["objects_reclaimed"] == 0
        assert (root / replay_old["object_path"]).exists()

        result = await reclaim_retired_raw(client, store, retired_before=retired_before)
        assert result["error"] is None and result["complete"] is True
        assert (result["objects_reclaimed"], result["files_deleted"], result["objects_unique"]) == (1, 1, 1)
        assert not (root / replay_old["object_path"]).exists()
        for kept in (replay_new, dropped_old, dropped_new):
            assert (root / kept["object_path"]).exists()
        rows = _rows(database_path)
        assert rows[replay_old["envelope_id"]] == (1, 1)
        assert rows[dropped_old["envelope_id"]] == (1, 0)
        assert rows[replay_new["envelope_id"]] == (0, 0)

        again = await reclaim_retired_raw(client, store, retired_before=retired_before)
        assert (again["objects_checked"], again["objects_reclaimed"]) == (1, 0)

        # Rows retired after the cutoff are not candidates.
        early = await reclaim_retired_raw(client, store, retired_before=now - timedelta(days=1), dry_run=True)
        assert early["objects_checked"] == 0
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_mark_refuses_a_proof_that_was_retired(daemon_paths, tmp_path):  # noqa: F811
    database_path, socket_path = daemon_paths
    root = tmp_path / "objects-v2"
    root.mkdir()
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        old, _new = await _replace(client, root, source="x.jsonl", old=(b"a\n",), new=(b"a\n",), now=now)
        retired_before = (datetime.now(UTC) + timedelta(minutes=1)).isoformat()
        _, unrelated = await _replace(client, root, source="other.jsonl", old=(b"a\n",), new=(b"a\n",), now=now)
        for proofs in ([], [old["envelope_id"]], [unrelated["envelope_id"]]):
            stale = await client.call(
                "storage.raw.reclaim.mark.v2",
                {"retired_before": retired_before, "envelope_ids": [old["envelope_id"]], "proof_envelope_ids": proofs},
            )
            assert stale == {"marked": [], "stale_proof": True}
            assert _rows(database_path)[old["envelope_id"]] == (1, 0)
    finally:
        await client.close()
        await daemon.close()


def test_cutoff_stops_at_the_oldest_recovery_point(tmp_path):
    now = datetime(2026, 12, 10, tzinfo=UTC)
    assert reclaim_cutoff(tmp_path, now=now) == now - timedelta(days=7)
    folder = tmp_path / ".longhouse-recovery"
    for name, age_days in (("older", 20), ("newer", 2)):
        point = folder / name
        point.mkdir(parents=True)
        stamp = (now - timedelta(days=age_days)).timestamp()
        os.utime(point, (stamp, stamp))
    (folder / "older.digests.json").write_text("{}")
    assert reclaim_cutoff(tmp_path, now=now) == now - timedelta(days=20)


def test_proof_preserves_order_multiplicity_and_session_identity(tmp_path):
    from zerg.services.raw_reclaim import _prove_source

    store = FilesystemImmutableObjectStore(tmp_path)
    session = uuid4()

    def seal(*records, owner=session):
        return _sealed(tmp_path, epoch=uuid4(), session_id=owner, records=records, sealed_at=datetime.now(UTC), source="same")

    original = seal(b"a", b"a", b"b")
    source = {"machine_id": original["machine_id"], "provider": "codex", "opaque_source_id": "same", "candidates": [original]}
    for live in (
        [seal(b"a", b"b")],
        [seal(b"a", b"b", b"a")],
        [seal(b"a", b"a", b"b", owner=uuid4())],
        [seal(b"a", b"a", b"x"), seal(b"x", b"x", b"b")],
    ):
        covered, counts = _prove_source(store, {**source, "live": live})
        assert not covered and counts["objects_unique"] == 1
    exact = seal(b"a", b"a", b"b", b"new")
    assert _prove_source(store, {**source, "live": [exact]})[0] == [original]
    wrong = {**exact, "envelope_id": original["envelope_id"]}
    covered, counts = _prove_source(store, {**source, "live": [wrong]})
    assert not covered and counts["live_unreadable"] == 1
