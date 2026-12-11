"""The chunk index of each session's materialized transcript.

Control-plane spec ``transcript-replica.md`` (contract 1 and 3). The rows live
in compressed objects; these are their index rows. A write replaces some of a
session's chunks with new ones in one transaction, guarded by the session's
revision (its highest chunk version): a writer that computed its diff
against an older revision is refused and computes again.
"""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from typing import Any

from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import select

from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.models import TranscriptChunk
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.store_mixins._common import _read_snapshot
from zerg.catalogd.store_mixins._common import _write_transaction

# One write replaces at most this many chunks: a whole-session rebuild of a
# 120k-row session is about 1,900 chunks of 64 rows.
MAX_TRANSCRIPT_CHUNK_WRITE = 4_096
TRANSCRIPT_CHUNK_FIELDS = (
    "first_order",
    "first_row_id",
    "last_order",
    "last_row_id",
    "row_count",
    "object_path",
    "object_hash",
    "compressed_size",
    "uncompressed_size",
)


def _chunk_dto(row: Any) -> dict[str, Any]:
    return {
        "chunk_id": int(row["chunk_id"]),
        "version": int(row["version"]),
        **{name: row[name] for name in TRANSCRIPT_CHUNK_FIELDS},
    }


def _revision(connection, session_id: str) -> int:
    table = TranscriptChunk.__table__
    value = connection.execute(select(func.max(table.c.version)).where(table.c.session_id == session_id)).scalar_one_or_none()
    return int(value or 0)


class TranscriptChunksMixin:
    def read_transcript_chunks(self, *, session_id: str) -> dict[str, Any]:
        """Every chunk index row of a session, oldest place first, and the session's materialized revision."""

        table = TranscriptChunk.__table__
        sessions = StorageSession.__table__
        tombstones = SessionTombstone.__table__
        with _read_snapshot(self.engine) as connection:
            deleted = connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_id)).first()
            found = (
                deleted is None
                and connection.execute(select(sessions.c.session_id).where(sessions.c.session_id == session_id)).first() is not None
            )
            if not found:
                return {"found": False, "deleted": deleted is not None, "revision": 0, "chunks": []}
            rows = (
                connection.execute(
                    select(table).where(table.c.session_id == session_id).order_by(table.c.first_order, table.c.first_row_id)
                )
                .mappings()
                .all()
            )
            return {
                "found": True,
                "deleted": False,
                "revision": max((int(row["version"]) for row in rows), default=0),
                "chunks": [_chunk_dto(row) for row in rows],
            }

    def write_transcript_chunks(
        self,
        *,
        session_id: str,
        base_revision: int,
        delete_chunk_ids: tuple[int, ...],
        chunks: tuple[dict[str, Any], ...],
    ) -> dict[str, Any]:
        """Replace ``delete_chunk_ids`` with ``chunks`` if the session is still at ``base_revision``.

        The new chunks take one new ``commit_seq`` as their version, which
        becomes the session's revision. ``conflict`` (with the current
        revision) when another write got there first; nothing is written.
        """

        table = TranscriptChunk.__table__
        sessions = StorageSession.__table__
        tombstones = SessionTombstone.__table__
        now = datetime.now(UTC)
        with _write_transaction(self.engine) as connection:
            if connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_id)).first() is not None:
                return {"session_deleted": True}
            if connection.execute(select(sessions.c.session_id).where(sessions.c.session_id == session_id)).first() is None:
                return {"not_found": True}
            current = _revision(connection, session_id)
            if current != base_revision:
                return {"conflict": True, "revision": current}
            if delete_chunk_ids:
                owned = connection.execute(
                    select(func.count()).where(table.c.session_id == session_id, table.c.chunk_id.in_(delete_chunk_ids))
                ).scalar_one()
                if owned != len(set(delete_chunk_ids)):
                    return {"conflict": True, "revision": current}
            if not chunks:
                return {"conflict": False, "revision": current, "written": 0}
            commit_seq = _advance_commit_seq(connection, now)
            if delete_chunk_ids:
                connection.execute(delete(table).where(table.c.session_id == session_id, table.c.chunk_id.in_(delete_chunk_ids)))
            connection.execute(
                table.insert(),
                [
                    {
                        "session_id": session_id,
                        "version": commit_seq,
                        "created_at": now,
                        **{name: chunk[name] for name in TRANSCRIPT_CHUNK_FIELDS},
                    }
                    for chunk in chunks
                ],
            )
        return {"conflict": False, "revision": commit_seq, "written": len(chunks)}


__all__ = ["MAX_TRANSCRIPT_CHUNK_WRITE", "TRANSCRIPT_CHUNK_FIELDS", "TranscriptChunksMixin"]
