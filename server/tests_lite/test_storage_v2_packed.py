import base64
import hashlib
import json
import os
import sqlite3
from contextlib import closing
from uuid import uuid4

import pytest
import zstandard

from zerg.catalogd.pack import build
from zerg.catalogd.pack import verify_archive
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreCorruptError
from zerg.storage_v2.object_store import ObjectStoreError
from zerg.storage_v2.packed import PACK
from zerg.storage_v2.packed import Reader
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import RawRecord
from zerg.storage_v2.raw_objects import seal_raw_object


def test_shared_media_nested_legacy_and_corrupt_layer(tmp_path):
    base = tmp_path / PACK
    base.mkdir()
    image = os.urandom(12000)
    media = tmp_path / "image"
    media.write_bytes(image)
    record = b'{"image":"' + base64.b64encode(image) + b'"}\n'
    spec = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="machine",
        session_id=uuid4(),
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=uuid4(),
        range_kind="byte_offset",
        range_start=0,
        range_end=len(record),
        records=(RawRecord(source_position=0, data=record),),
    )
    raw = seal_raw_object(tmp_path / "loose", spec)
    src = tmp_path / "loose" / raw.object_path
    old = tmp_path / "old"
    old.write_bytes(zstandard.ZstdCompressor().compress((json.dumps({"raw_b64": base64.b64encode(record).decode()}) + "\n").encode() * 3))
    path = base / "source.db"

    def items():
        for k, p, key in [("media", media, None), ("raw", src, None), ("legacy", old, "archive/old.zst")]:
            yield k, key, p, hashlib.sha256(p.read_bytes()).digest(), p.stat().st_size

    assert build(path, items()) == 3
    proof = verify_archive(path, history_output=tmp_path / "recovered")
    assert proof["counts"] == {"media": 1, "raw": 1, "legacy": 1}
    assert (tmp_path / "recovered/archive/old.zst").read_bytes() == old.read_bytes()
    with closing(Reader(path)) as reader:
        assert reader.db.execute("SELECT count(*) FROM files WHERE level=0").fetchone()[0] == 1
        assert reader.db.execute("SELECT sum(length(data)) FROM blocks").fetchone()[0] < len(image) + 2048
    store = FilesystemImmutableObjectStore(tmp_path, tenant_id=spec.tenant_id)
    args = dict(tenant_id=spec.tenant_id, key=raw.object_path, sha256=raw.object_hash, max_bytes=src.stat().st_size)
    assert store.read_verified(**args) == src.read_bytes()
    with pytest.raises(ObjectStoreError, match="repacking"):
        store.delete_verified(tenant_id=spec.tenant_id, key=raw.object_path, sha256=raw.object_hash)
    for bad in [dict(tenant_id="other"), dict(max_bytes=1), dict(key=raw.object_path.replace("raw", "render"))]:
        with pytest.raises(ObjectStoreCorruptError):
            store.read_verified(**(args | bad))
    overlay = tmp_path / raw.object_path
    overlay.parent.mkdir(parents=True)
    overlay.write_bytes(b"corrupt")
    with pytest.raises(ObjectStoreCorruptError):
        store.read_verified(**args)
    overlay.unlink()
    with closing(sqlite3.connect(path)) as db:
        db.execute("UPDATE blocks SET data=x'00'")
        db.commit()
    with pytest.raises(ObjectStoreCorruptError):
        store.read_verified(**args)


def test_transfer_requires_source_for_every_superseded_object():
    from zerg.catalogd.transfer import _omit_old_renders

    with closing(sqlite3.connect(":memory:")) as db:
        db.executescript("""
        CREATE TABLE sessions(session_id,current_render_generation,render_state);
        CREATE TABLE session_tombstones(session_id);
        CREATE TABLE render_generations(generation_id,session_id,state);
        CREATE TABLE render_objects(generation_id,session_id,source_envelope_id);
        CREATE TABLE raw_objects(envelope_id,session_id,reclaimed_at);
        INSERT INTO sessions VALUES (1,'active','ready'),(2,'working','pending');
        INSERT INTO render_generations VALUES
         ('active',1,'current'),('old',1,'superseded'),('partial',1,'superseded'),
         ('building',1,'pending'),('working',2,'current'),('only',2,'superseded');
        INSERT INTO render_objects VALUES
         ('active',1,'a'),('old',1,'a'),('partial',1,'a'),('partial',1,'b'),
         ('building',1,'a'),('working',2,'c'),('only',2,'c');
        INSERT INTO raw_objects VALUES ('a',1,NULL),('b',1,1),('c',2,NULL);
        """)
        assert _omit_old_renders(db) == 1
        assert _omit_old_renders(db) == 0
        assert db.execute("SELECT count(*) FROM render_objects").fetchone() == (6,)
        assert db.execute("SELECT count(*) FROM render_generations WHERE generation_id='old'").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM raw_objects").fetchone() == (3,)
