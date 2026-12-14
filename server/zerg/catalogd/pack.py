"""Pack a frozen tenant, outside the live writer. Never modify source files."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import sqlite3
import struct
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from itertools import islice
from pathlib import Path

import zstandard

from zerg.catalogd.backup import _fsync_directory
from zerg.catalogd.backup import _required_objects
from zerg.catalogd.backup import _safe_relative_path
from zerg.catalogd.backup import _sha256
from zerg.catalogd.backup import check_frozen_catalog
from zerg.storage_v2.packed import B64
from zerg.storage_v2.packed import LIMIT
from zerg.storage_v2.packed import PACK
from zerg.storage_v2.packed import PTR
from zerg.storage_v2.packed import RECORD
from zerg.storage_v2.packed import SIZE
from zerg.storage_v2.packed import Reader
from zerg.storage_v2.packed import packed_key
from zerg.storage_v2.packed import read_packed

ENCODED = re.compile(rb"(?<![A-Za-z0-9+/])[A-Za-z0-9+/]{4096,}={0,2}")
LEGACY = re.compile(rb'"raw_b64":\s*"([A-Za-z0-9+/=]*)"')
# Tables of a pack index database (source.db, render.db). Rust catalogd reads
# them too; its SQL audit checks those statements against this schema.
INDEX_SCHEMA = """
CREATE TABLE blocks(id INTEGER PRIMARY KEY,data BLOB NOT NULL);
CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER,path TEXT);
"""


def digest(data):
    return hashlib.sha256(data).digest()


def literal(data):
    return SIZE.pack(len(data)) + data


def prepare(item):
    kind, key, path, expected, size = item
    if isinstance(path, bytes):
        data = path
    else:
        if path.stat().st_size > LIMIT:
            raise ValueError("oversized input")
        data = path.read_bytes()
    h = digest(data)
    if expected is not None and (h != expected or len(data) != size):
        raise ValueError("source object mismatch")
    if kind in ("raw", "render", "legacy"):
        if not 0 <= zstandard.frame_content_size(data) < LIMIT:
            return kind, key, h, len(data), 0, data
        raw = zstandard.ZstdDecompressor().decompress(data, max_output_size=LIMIT)
        default = 7 if kind == "render" else 5
        first = default if len(raw) >= 65536 and kind != "legacy" else 3
        checksum = zstandard.get_frame_parameters(data).has_checksum
        for level in dict.fromkeys((first, 3, default)):
            if zstandard.ZstdCompressor(level=level, write_checksum=checksum).compress(raw) == data:
                return kind, key, h, len(data), level if checksum else -level, raw
    # Preserve opaque frames exactly, even across compressor versions.
    return kind, key, h, len(data), 0, data


class Builder:
    def __init__(self, db):
        self.db = db
        self.seq = 1
        self.buffers = {}
        self.records = {}
        self.blobs = {}
        self.media = {}
        self.compressor = zstandard.ZstdCompressor(level=6, write_checksum=True)
        db.executescript("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-131072;" + INDEX_SCHEMA)

    def flush(self, lane):
        num, buf = self.buffers.pop(lane)
        frame = self.compressor.compress(buf)
        if zstandard.ZstdDecompressor().decompress(frame) != buf:
            raise ValueError("block round trip failed")
        self.db.execute("INSERT INTO blocks VALUES (?,?)", (num, frame))

    def save(self, lane, data):
        if lane not in self.buffers:
            self.buffers[lane] = (self.seq, bytearray())
            self.seq += 1
        num, buf = self.buffers[lane]
        address = (num << 32) | len(buf)
        buf.extend(literal(data))
        if len(buf) > LIMIT:
            raise ValueError("archive block too large")
        if len(buf) >= (256 << 10 if lane in ("render", "rendered") else 1 << 20):
            self.flush(lane)
        return address

    def encoded(self, data):
        h = digest(data)
        if h not in self.blobs:
            binary = None
            try:
                binary = base64.b64decode(data, validate=True)
                ref = self.media.get(digest(binary))
            except ValueError:
                ref = None
            if ref is not None and binary is not None and base64.b64encode(binary) == data:
                self.blobs[h] = ref | B64
            else:
                self.blobs[h] = self.save("encoded", data)
        return self.blobs[h]

    def record(self, data):
        h = digest(data)
        ref = self.records.get(h)
        if ref is None:
            parts = bytearray()
            start = 0
            if len(data) >= 4096:
                for match in ENCODED.finditer(data):
                    parts.extend(literal(data[start : match.start()]))
                    parts.extend(PTR.pack(self.encoded(match[0])))
                    start = match.end()
            if start:
                parts.extend(literal(data[start:]))
                ref = self.save("records", parts) | RECORD
            else:
                ref = self.save("records", data)
            self.records[h] = ref
        return ref

    def render_piece(self, data):
        h = digest(data)
        if h not in self.records:
            self.records[h] = self.save("rendered", data)
        return self.records[h]

    def recipe(self, kind, data):
        parts = bytearray()
        start = 0
        if kind == "raw":
            if data[:8] != b"LHRAW2\0\0":
                raise ValueError("unknown raw format")
            pos = 16 + int.from_bytes(data[12:16], "big")
            while pos < len(data):
                length = struct.unpack_from(">I", data, pos + 8)[0]
                pos += 12
                parts.extend(literal(data[start:pos]))
                parts.extend(PTR.pack(self.record(data[pos : pos + length])))
                pos += length
                start = pos
            if pos != len(data):
                raise ValueError("invalid raw length")
        elif kind == "legacy":
            for match in LEGACY.finditer(data):
                raw = base64.b64decode(match[1], validate=True)
                if base64.b64encode(raw) == match[1]:
                    parts.extend(literal(data[start : match.start(1)]))
                    parts.extend(PTR.pack(self.record(raw) | B64))
                    start = match.end(1)
        elif kind == "render":
            # Split at byte boundaries without normalizing JSON or changing ordering.
            for match in re.finditer(rb"\},\{", data):
                end = match.start() + 2
                if end - start >= 96:
                    parts.extend(SIZE.pack(0) + PTR.pack(self.render_piece(data[start:end])))
                    start = end
        parts.extend(literal(data[start:]))
        return parts

    def add(self, item):
        kind, key, h, size, level, data = item
        if level:
            address = self.save(kind, self.recipe(kind, data))
        elif h in self.media:
            address = self.media[h]
        else:
            address = self.save("opaque", data)
            if kind == "media":
                self.media[h] = address
        self.db.execute("INSERT INTO files VALUES (?,?,?,?,?,?)", (kind, h, size, level, address, key))

    def finish(self):
        for lane in list(self.buffers):
            self.flush(lane)
        self.db.execute("CREATE INDEX lookup ON files(kind,digest)")
        self.db.commit()


def inputs(db, root, history, render):
    for kind in ["render"] if render else ["media", "raw"]:
        for row in _required_objects(db):
            if row["kind"] != kind:
                continue
            key, sha256, size = row["path"], row["sha256"], row["size"]
            if not isinstance(key, str) or not isinstance(sha256, str) or type(size) is not int:
                raise ValueError("malformed catalog object row")
            path = root / _safe_relative_path(key)
            if path.resolve() != path:
                raise ValueError("unsafe object path")
            if packed_key(key) != (kind, sha256):
                raise ValueError("noncanonical catalog path")
            source = path if path.exists() else read_packed(root, key, size)
            yield kind, None, source, bytes.fromhex(sha256), size
    # Carry history through repeated compaction without extracting it. Refuse
    # conflicting versions of a historical path instead of losing either.
    if not render and (root / PACK / "source.db").is_file():
        with closing(Reader(root / PACK / "source.db")) as reader:
            for kind, key, h, n, level, address in reader.db.execute(
                "SELECT kind,path,digest,size,level,address FROM files WHERE path IS NOT NULL"
            ):
                rel = _safe_relative_path(key)
                if history and (history / rel).is_file():
                    if _sha256(history / rel) != h.hex():
                        raise ValueError("conflicting history")
                    continue
                yield kind, key, reader.decode(h, n, level, address), h, n
    if history and not render:
        for path in history.rglob("*"):
            if path.is_symlink():
                raise ValueError("unsafe historical path")
            if path.is_file():
                rel = path.relative_to(history)
                kind = "legacy" if rel.parts[0] == "archive" and path.suffix == ".zst" else "side"
                yield kind, rel.as_posix(), path, None, None


def check_coverage(snapshot, root):
    """Require every catalog entry in its original order, even if repeated."""
    with closing(sqlite3.connect(snapshot.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        db.row_factory = sqlite3.Row
        with closing(Reader(root / "source.db")) as source, closing(Reader(root / "render.db")) as render:
            cursors = {
                kind: reader.db.execute("SELECT digest,size FROM files WHERE kind=? ORDER BY rowid", (kind,))
                for kind, reader in [("raw", source), ("media", source), ("render", render)]
            }
            for item in _required_objects(db):
                kind, key, sha256 = item["kind"], item["path"], item["sha256"]
                if not isinstance(kind, str) or not isinstance(key, str) or not isinstance(sha256, str):
                    raise ValueError("archive does not match catalog")
                if packed_key(key) != (kind, sha256) or next(cursors[kind], None) != (
                    bytes.fromhex(sha256),
                    item["size"],
                ):
                    raise ValueError("archive does not match catalog")
            if any(next(c, None) is not None for c in cursors.values()):
                raise ValueError("unexpected packed objects")


def build(path, items):
    with closing(sqlite3.connect(path)) as db, ThreadPoolExecutor(8) as pool:
        writer = Builder(db)
        count = 0
        while batch := list(islice(items, 32)):
            for value in pool.map(prepare, batch):
                writer.add(value)
                count += 1
                if count % 25000 == 0:
                    print(path.name, count, path.stat().st_size, flush=True, file=sys.stderr)
        writer.finish()
    with path.open("rb") as f:
        os.fsync(f.fileno())
    return count


def verify_archive(path, *, history_output=None, cache_blocks=32):
    """Reconstruct every indexed file independently of its source, in insertion order."""
    counts = {}
    total = 0
    with closing(Reader(path, cache_blocks)) as reader:
        if reader.db.execute("PRAGMA quick_check").fetchone()[0] != "ok":
            raise ValueError("archive integrity check failed")
        for i, row in enumerate(reader.db.execute("SELECT kind,path,digest,size,level,address FROM files ORDER BY rowid"), 1):
            kind, key, *args = row
            data = reader.decode(*args)
            if key is not None:
                if kind not in ("side", "legacy"):
                    raise ValueError("unexpected historical path")
                if history_output is not None:
                    dest = history_output / _safe_relative_path(key)
                    dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                    with dest.open("xb") as f:
                        f.write(data)
            total += len(data)
            counts[kind] = counts.get(kind, 0) + 1
            if i % 25000 == 0:
                print("verified", path.name, i, total, flush=True, file=sys.stderr)
    return {"counts": counts, "reconstructed_bytes": total, "archive_bytes": path.stat().st_size, "sha256": _sha256(path)}


def compress_catalog(snapshot, target, expected):
    with snapshot.open("rb") as source, target.open("xb") as dest:
        zstandard.ZstdCompressor(level=6, write_checksum=True).copy_stream(source, dest)
        dest.flush()
        os.fsync(dest.fileno())
    with target.open("rb") as src, zstandard.ZstdDecompressor().stream_reader(src) as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError("catalog round trip failed")


def pack_snapshot(*, snapshot, expected_sha256, data_root, history, output):
    import tempfile

    snapshot = snapshot.resolve(strict=True)
    root = data_root.resolve(strict=True)
    output = output.resolve()
    if history is not None:
        history = history.resolve(strict=True)
    if output.exists() or not root.is_dir() or (history is not None and (not history.is_dir() or output.is_relative_to(history))):
        raise ValueError("expected source directories and a new output outside history")
    check_frozen_catalog(snapshot, expected_sha256)
    with tempfile.TemporaryDirectory(dir=output.parent) as scratch:
        stage = Path(scratch)
        dest = stage / PACK
        dest.mkdir(mode=0o700)
        report = {"catalog_sha256": expected_sha256, "zstd_version": zstandard.ZSTD_VERSION}
        with closing(sqlite3.connect(snapshot.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
            db.row_factory = sqlite3.Row
            if db.execute("PRAGMA quick_check").fetchone()[0] != "ok":
                raise ValueError("bad catalog")
            for name in ("source", "render"):
                path = dest / (name + ".db")
                count = build(path, inputs(db, root, history, name == "render"))
                proof = verify_archive(path)
                if sum(proof["counts"].values()) != count:
                    raise ValueError("archive object count mismatch")
                report[name] = proof
        check_coverage(snapshot, dest)
        compress_catalog(snapshot, stage / "catalog.db.zst", expected_sha256)
        with (stage / "proof.json").open("x") as f:
            json.dump(report, f, sort_keys=True)
            f.flush()
            os.fsync(f.fileno())
        _fsync_directory(dest)
        _fsync_directory(stage)
        stage.rename(output)
        _fsync_directory(output.parent)
    return report


def restore_pack(*, source, output, expected_sha256, extract_history=False):
    """Make an independent working root. The packed base stays immutable."""
    import shutil
    import tempfile

    source = source.resolve(strict=True)
    output = output.resolve()
    if output.exists():
        raise ValueError("expected a new destination")
    report = json.loads((source / "proof.json").read_text())
    if report["catalog_sha256"] != expected_sha256:
        raise ValueError("wrong snapshot")
    with tempfile.TemporaryDirectory(dir=output.parent) as scratch:
        stage = Path(scratch)
        dest = stage / PACK
        dest.mkdir(mode=0o700)
        snapshot = stage / "catalog.db"
        with (source / "catalog.db.zst").open("rb") as src, snapshot.open("xb") as f:
            zstandard.ZstdDecompressor().copy_stream(src, f)
        check_frozen_catalog(snapshot, expected_sha256)
        for name in ("source", "render"):
            target = dest / (name + ".db")
            shutil.copyfile(source / PACK / target.name, target)
            if _sha256(target) != report[name]["sha256"]:
                raise ValueError("archive checksum mismatch")
            if verify_archive(target, history_output=(stage / "historical" if extract_history else None)) != report[name]:
                raise ValueError("archive recovery mismatch")
        check_coverage(snapshot, dest)
        with (dest / "proof.json").open("x") as f:
            json.dump(report, f, sort_keys=True)
        for path in (snapshot, *dest.iterdir()):
            with path.open("rb") as handle:
                os.fsync(handle.fileno())
        _fsync_directory(dest)
        _fsync_directory(stage)
        stage.rename(output)
        _fsync_directory(output.parent)
    return report
