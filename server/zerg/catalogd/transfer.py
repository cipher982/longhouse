"""Prepare a smaller, standalone v2 transfer without writing to the source tenant."""

from __future__ import annotations

import sqlite3
import tempfile
from contextlib import closing
from datetime import UTC
from datetime import datetime
from itertools import groupby
from operator import itemgetter
from pathlib import Path

from zerg.catalogd.backup import CATALOG_NAME
from zerg.catalogd.backup import BackupProofError
from zerg.catalogd.backup import _byte_size
from zerg.catalogd.backup import _required_objects
from zerg.catalogd.backup import _safe_relative_path
from zerg.catalogd.backup import _sha256
from zerg.catalogd.backup import check_frozen_catalog
from zerg.services.raw_reclaim import prove_source
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore


def _omit_duplicates(source: sqlite3.Connection, target: sqlite3.Connection, root: Path) -> tuple[int, int]:
    store = FilesystemImmutableObjectStore(root)
    stamp = datetime.now(UTC).replace(tzinfo=None).isoformat(sep=" ")
    # Walk the source index once. Only one session/source's proof is resident.
    rows = source.execute(
        """
        SELECT machine_id, provider, opaque_source_id, session_id, envelope_id, object_path,
               object_hash, compressed_size, retired_at
        FROM raw_objects AS raw
        WHERE reclaimed_at IS NULL AND NOT EXISTS (
            SELECT 1 FROM session_tombstones AS t WHERE t.session_id = raw.session_id
        )
        ORDER BY machine_id, provider, opaque_source_id, session_id
        """
    )
    count = saved = 0
    for key, group in groupby(rows, itemgetter("machine_id", "provider", "opaque_source_id", "session_id")):
        live, candidates = [], []
        for row in group:
            (live if row["retired_at"] is None else candidates).append(row)
        if not live or not candidates:
            continue
        covered, counts = prove_source(
            store, {"machine_id": key[0], "provider": key[1], "opaque_source_id": key[2], "live": live, "candidates": candidates}
        )
        if counts["objects_unreadable"] or counts["live_unreadable"]:
            raise BackupProofError("unreadable raw object during transfer proof")
        target.executemany(
            "UPDATE raw_objects SET reclaimed_at=? WHERE envelope_id=? AND retired_at IS NOT NULL AND reclaimed_at IS NULL",
            ((stamp, ref["envelope_id"]) for ref in covered),
        )
        count += len(covered)
        saved += sum(ref["compressed_size"] for ref in covered)
    return count, saved


def _omit_old_renders(db: sqlite3.Connection) -> int:
    """On a private transfer copy only. Leave pending work and any generation
    with missing source evidence intact. Never retire the selected generation.
    """
    db.execute("""
        CREATE TEMP TABLE omitted_generations AS
        SELECT g.generation_id
          FROM render_generations g
          JOIN sessions s ON s.session_id=g.session_id
          JOIN render_generations active ON active.generation_id=s.current_render_generation
              AND active.session_id=s.session_id AND active.state='current'
         WHERE g.state='superseded' AND s.render_state='ready'
           AND g.generation_id<>s.current_render_generation
           AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id=s.session_id)
           AND NOT EXISTS (
               SELECT 1 FROM render_objects o
               LEFT JOIN raw_objects r ON r.envelope_id=o.source_envelope_id
                    AND r.session_id=s.session_id AND r.reclaimed_at IS NULL
               WHERE o.generation_id=g.generation_id
                 AND (o.session_id<>s.session_id OR r.envelope_id IS NULL)
           )
    """)
    count = db.execute("DELETE FROM render_objects WHERE generation_id IN (SELECT generation_id FROM omitted_generations)").rowcount
    db.execute("DELETE FROM render_generations WHERE generation_id IN (SELECT generation_id FROM omitted_generations)")
    db.execute("DROP TABLE omitted_generations")
    return count


def prepare_transfer(*, snapshot: Path, data_root: Path, expected_sha256: str, output: Path) -> dict:
    """Only the new catalog loses duplicates and superseded projections. Run verify-staged after copying the listed objects."""
    snapshot = snapshot.expanduser().resolve(strict=True)
    root = data_root.expanduser().resolve(strict=True)
    output = output.expanduser().absolute()
    if not root.is_dir() or output.resolve().is_relative_to(root) or output.exists() or output.is_symlink():
        raise BackupProofError("transfer needs an object directory and a new output outside it")
    check_frozen_catalog(snapshot, expected_sha256)
    with tempfile.TemporaryDirectory(dir=output.parent) as scratch:
        staging = Path(scratch)
        catalog = staging / CATALOG_NAME
        catalog.touch(mode=0o600, exist_ok=False)
        with closing(sqlite3.connect(f"{snapshot.as_uri()}?mode=ro&immutable=1", uri=True)) as source:
            source.row_factory = sqlite3.Row
            # Compact only after pruning. Transfer starts with no in-flight rowid cursors.
            # Immutable connections report DELETE even for WAL snapshots.
            # SQLite stores the write/read format versions at offsets 18/19.
            with snapshot.open("rb") as handle:
                wal = handle.read(20)[18:20] == b"\x02\x02"
            with closing(sqlite3.connect(catalog)) as target:
                source.backup(target)
                target.row_factory = sqlite3.Row
                target.execute("PRAGMA journal_mode=DELETE")
                with target:
                    omitted, saved = _omit_duplicates(source, target, root)
                    old_renders = _omit_old_renders(target)
                target.execute("VACUUM")
                if wal:
                    target.execute("PRAGMA journal_mode=WAL")
                count = total = 0
                with (staging / "objects.list").open("xb") as stream:
                    for obj in _required_objects(target):
                        path = _safe_relative_path(obj["path"])
                        if not path.parts or "\x00" in str(path):
                            raise BackupProofError("invalid transfer path")
                        stream.write(path.as_posix().encode() + b"\x00")
                        count += 1
                        total += _byte_size(obj["size"])
        digest = _sha256(catalog)
        staging.rename(output)
    return {
        "catalog_bytes_before": snapshot.stat().st_size,
        "catalog_bytes_after": (output / CATALOG_NAME).stat().st_size,
        "catalog_sha256": digest,
        "object_count": count,
        "object_bytes": total,
        "superseded_renders_omitted": old_renders,
        "duplicates_omitted": omitted,
        "bytes_avoided": saved,
    }
