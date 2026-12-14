"""Read-only base for the filesystem store. Loose objects remain the writable layer.

Each address names a length-prefixed slice of an independently compressed
block. Recipes alternate literal spans and references. Only raw records
can contain nested recipes, for shared embedded images. No pickle, paths
from the index, or executable instructions are used for reconstruction.
"""

from __future__ import annotations

import base64
import hashlib
import os
import sqlite3
import struct
import threading
from collections import OrderedDict
from pathlib import Path

import zstandard

PACK = "pack-v1"
LIMIT = 128 << 20
B64 = 1 << 62
RECORD = 1 << 61
ADDRESS = RECORD - 1
SIZE = struct.Struct("<I")
PTR = struct.Struct("<Q")


def read_block(db, number):
    row = db.execute("SELECT data FROM blocks WHERE id=?", (number,)).fetchone()
    if not row or not 0 <= zstandard.frame_content_size(row[0]) <= LIMIT:
        raise ValueError("invalid archive block")
    return zstandard.ZstdDecompressor().decompress(row[0], max_output_size=LIMIT)


class Reader:
    def __init__(self, path: Path, cache_blocks=8):
        self.db = sqlite3.connect(path.resolve(strict=True).as_uri() + "?mode=ro&immutable=1", uri=True)
        self.db.execute("PRAGMA trusted_schema=OFF")
        self.blocks = OrderedDict()
        self.capacity = cache_blocks << 20
        self.used = 0

    def cached(self, number):
        block = self.blocks.get(number)
        if block is not None:
            self.blocks.move_to_end(number)
            return block
        block = read_block(self.db, number)
        if len(block) <= self.capacity:
            while self.used + len(block) > self.capacity:
                self.used -= len(self.blocks.popitem(last=False)[1])
            self.blocks[number] = block
            self.used += len(block)
        return block

    def close(self):
        self.blocks.clear()
        self.db.close()

    def slice(self, address):
        block = self.cached(address >> 32)
        offset = address & 0xFFFFFFFF
        size = SIZE.unpack_from(block, offset)[0]
        offset += SIZE.size
        if offset + size > len(block):
            raise ValueError("truncated archive item")
        return block[offset : offset + size]

    def expand(self, recipe, nested=False):
        out = bytearray()
        pos = 0
        while pos < len(recipe):
            n = SIZE.unpack_from(recipe, pos)[0]
            pos += SIZE.size
            if pos + n > len(recipe) or len(out) + n > LIMIT:
                raise ValueError("truncated literal")
            out.extend(recipe[pos : pos + n])
            pos += n
            if pos == len(recipe):
                break
            ref = PTR.unpack_from(recipe, pos)[0]
            pos += PTR.size
            data = self.slice(ref & ADDRESS)
            if ref & RECORD:
                if nested:
                    raise ValueError("invalid nested record")
                data = self.expand(data, True)
            out.extend(base64.b64encode(data) if ref & B64 else data)
            if len(out) > LIMIT:
                raise ValueError("expanded object exceeds bound")
        return bytes(out)

    def decode(self, digest, size, level, address):
        data = self.slice(address)
        if level:
            if abs(level) not in (3, 5, 7):
                raise ValueError("invalid compression level")
            payload = self.expand(data)
            data = zstandard.ZstdCompressor(level=abs(level), write_checksum=level > 0).compress(payload)
        if len(data) != size or hashlib.sha256(data).digest() != digest:
            raise ValueError("packed object hash mismatch")
        return data

    def get(self, kind, digest, bound):
        row = self.db.execute("SELECT size,level,address FROM files WHERE kind=? AND digest=?", (kind, digest)).fetchone()
        if not row:
            raise FileNotFoundError("missing packed object")
        if row[0] > bound:
            raise ValueError("packed object exceeds bound")
        return self.decode(digest, *row)


def packed_key(key: str) -> tuple[str, str]:
    kind = key.split("/", 1)[0]
    name = Path(key).stem
    canonical = f"{kind}/v2/{name[:2]}/{name}.zst"
    if kind == "media":
        canonical = f"media/v2/sha256/{name[:2]}/{name[2:4]}/{name}.bin"
    if kind not in ("raw", "render", "media") or key != canonical or len(name) != 64:
        raise FileNotFoundError("invalid packed key")
    return kind, name


_readers = threading.local()


def _reader(path: Path) -> Reader:
    # Workers are tenant-scoped. One open immutable database per kind per
    # thread, with a byte budget. Never reuse a handle after a fork, a
    # replaced base, or a change of tenant root.
    st = path.stat()
    identity = (os.getpid(), path, st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
    current = getattr(_readers, path.name, None)
    if current is None or current[0] != identity:
        if current is not None:
            current[1].close()
            delattr(_readers, path.name)
        current = identity, Reader(path)
        setattr(_readers, path.name, current)
    return current[1]


def read_packed(root: Path, key: str, bound: int) -> bytes:
    kind, name = packed_key(key)
    path = root / PACK / ("render.db" if kind == "render" else "source.db")
    if path.resolve() != root.resolve() / PACK / path.name:
        raise OSError("unsafe archive path")
    try:
        return _reader(path).get(kind, bytes.fromhex(name), bound)
    except (ValueError, struct.error, sqlite3.Error, zstandard.ZstdError, OverflowError) as exc:
        raise OSError("cannot verify packed object") from exc
