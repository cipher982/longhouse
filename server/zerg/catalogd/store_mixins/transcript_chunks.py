"""The chunk index of each session's materialized transcript.

Control-plane spec ``transcript-replica.md`` (contract 1 and 3). The rows live
in compressed objects; these are their index rows. A write replaces some of a
session's chunks with new ones in one transaction, guarded by the session's
revision (its highest chunk version): a writer that computed its diff
against an older revision is refused and computes again.

A live commit reads only some chunks (``select_transcript_chunks``): those
from its turn boundary to the head, plus the few elsewhere that its diff could
touch, found through each chunk's bloom filter and ``pinned`` flag
(``zerg.storage_v2.materialized_transcript``).
"""

from __future__ import annotations

from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from typing import Any

from sqlalchemy import Engine
from sqlalchemy import and_
from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select

from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.models import TranscriptChunk
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.store_mixins._common import _read_snapshot
from zerg.catalogd.store_mixins._common import _write_transaction
from zerg.storage_v2.materialized_transcript import FILTER_BITS
from zerg.storage_v2.materialized_transcript import filter_may_hold

# One write replaces at most this many chunks: a whole-session rebuild of a
# 120k-row session is about 1,900 chunks of 64 rows.
MAX_TRANSCRIPT_CHUNK_WRITE = 4_096
# Keys one select may probe or places it may cover: a commit probes a few ids
# per new row; a first materialization probes nothing.
MAX_TRANSCRIPT_CHUNK_PROBES = 8_192
# One window or changes read returns at most this many index rows (64,000 rows of 64-row chunks).
MAX_TRANSCRIPT_CHUNK_WINDOW = 1_000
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
# What a write sends besides the index fields: the filter as hex, the pinned flag.
TRANSCRIPT_CHUNK_WRITE_FIELDS = (*TRANSCRIPT_CHUNK_FIELDS, "id_filter", "pinned")
TRANSCRIPT_CHUNK_FILTER_HEX = FILTER_BITS // 4

Place = tuple[str, str]


def _chunk_dto(row: Any) -> dict[str, Any]:
    return {
        "chunk_id": int(row["chunk_id"]),
        "version": int(row["version"]),
        "pinned": bool(row["pinned"]),
        **{name: row[name] for name in TRANSCRIPT_CHUNK_FIELDS},
    }


def _revision(connection, session_id: str) -> int:
    table = TranscriptChunk.__table__
    value = connection.execute(select(func.max(table.c.version)).where(table.c.session_id == session_id)).scalar_one_or_none()
    return int(value or 0)


def _session_state(connection, session_id: str) -> tuple[bool, bool]:
    """(found, deleted) for a session's transcript."""

    tombstones = SessionTombstone.__table__
    sessions = StorageSession.__table__
    deleted = connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_id)).first() is not None
    found = not deleted and connection.execute(select(sessions.c.session_id).where(sessions.c.session_id == session_id)).first() is not None
    return found, deleted


def _iso(value: Any) -> str:
    moment = value if isinstance(value, datetime) else datetime.fromisoformat(str(value))
    return (moment if moment.tzinfo is not None else moment.replace(tzinfo=UTC)).isoformat()


def _index_columns():
    table = TranscriptChunk.__table__
    return [column for column in table.c if column.name not in {"id_filter", "created_at", "session_id"}]


class TranscriptChunksMixin:
    engine: Engine

    def read_transcript_chunks(self, *, session_id: str) -> dict[str, Any]:
        """Every chunk index row of a session, oldest place first, and the session's materialized revision."""

        table = TranscriptChunk.__table__
        with _read_snapshot(self.engine) as connection:
            found, deleted = _session_state(connection, session_id)
            if not found:
                return {"found": False, "deleted": deleted, "revision": 0, "chunks": []}
            rows = (
                connection.execute(
                    select(*_index_columns()).where(table.c.session_id == session_id).order_by(table.c.first_order, table.c.first_row_id)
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

    def select_transcript_chunks(
        self,
        *,
        session_id: str,
        since: Place | None = None,
        before: Place | None = None,
        before_limit: int = 0,
        cover: Sequence[Place] = (),
        probes: Sequence[str] = (),
        pinned: bool = False,
    ) -> dict[str, Any]:
        """The chunk index rows a partial materialization needs, from one snapshot.

        - ``since``: every chunk whose last place is at or after it (the
          window from a turn boundary to the head).
        - ``before`` with ``before_limit``: up to that many chunks whose first
          place is before it, nearest first (walking back to a turn start).
        - ``cover``: for each place, the chunk a row there belongs to (the one
          with the greatest first place at or before it; the first chunk for a
          place before every chunk).
        - ``probes``: chunks whose filter may hold any key.
        - ``pinned``: chunks holding a visible session-scoped row.

        Also the session's revision and chunk count, and whether ``before``
        reached the session's first chunk (``reached_start``).
        """

        table = TranscriptChunk.__table__
        columns = _index_columns()
        with _read_snapshot(self.engine) as connection:
            found, deleted = _session_state(connection, session_id)
            if not found:
                return {"found": False, "deleted": deleted, "revision": 0, "chunk_count": 0, "reached_start": True, "chunks": []}
            mine = table.c.session_id == session_id
            rows: dict[int, Any] = {}

            def add(statement) -> list[Any]:
                result = list(connection.execute(statement).mappings().all())
                for row in result:
                    rows[int(row["chunk_id"])] = row
                return result

            if since is not None:
                order, row_id = since
                add(
                    select(*columns).where(
                        mine, or_(table.c.last_order > order, and_(table.c.last_order == order, table.c.last_row_id >= row_id))
                    )
                )
            reached_start = True
            if before is not None and before_limit > 0:
                order, row_id = before
                earlier = add(
                    select(*columns)
                    .where(mine, or_(table.c.first_order < order, and_(table.c.first_order == order, table.c.first_row_id < row_id)))
                    .order_by(table.c.first_order.desc(), table.c.first_row_id.desc())
                    .limit(before_limit)
                )
                reached_start = len(earlier) < before_limit
            for order, row_id in cover:
                covering = add(
                    select(*columns)
                    .where(mine, or_(table.c.first_order < order, and_(table.c.first_order == order, table.c.first_row_id <= row_id)))
                    .order_by(table.c.first_order.desc(), table.c.first_row_id.desc())
                    .limit(1)
                )
                if not covering:
                    add(select(*columns).where(mine).order_by(table.c.first_order, table.c.first_row_id).limit(1))
            if pinned:
                add(select(*columns).where(mine, table.c.pinned.is_(True)))
            if probes:
                hits = [
                    int(chunk_id)
                    for chunk_id, data in connection.execute(select(table.c.chunk_id, table.c.id_filter).where(mine))
                    if int(chunk_id) not in rows and any(filter_may_hold(bytes(data), key) for key in probes)
                ]
                if hits:
                    add(select(*columns).where(mine, table.c.chunk_id.in_(hits)))
            revision = _revision(connection, session_id)
            count = connection.execute(select(func.count()).where(mine)).scalar_one()
        ordered = sorted(rows.values(), key=lambda row: (row["first_order"], row["first_row_id"]))
        return {
            "found": True,
            "deleted": False,
            "revision": revision,
            "chunk_count": int(count),
            "reached_start": reached_start,
            "chunks": [_chunk_dto(row) for row in ordered],
        }

    def list_unmaterialized_transcripts(self, *, before: tuple[str, str] | None, limit: int) -> dict[str, Any]:
        """Sessions with a served render and no transcript chunks, most recently active first (the backfill's work list).

        ``before`` is the ``(last_activity_at, session_id)`` of the last
        session of the previous page; ``next`` is this page's, or None at the end.
        """

        table = TranscriptChunk.__table__
        sessions = StorageSession.__table__
        tombstones = SessionTombstone.__table__
        activity = func.coalesce(sessions.c.last_activity_at, sessions.c.started_at)
        statement = (
            select(sessions.c.session_id, sessions.c.provider, activity.label("last_activity_at"))
            .where(
                sessions.c.current_render_generation.is_not(None),
                sessions.c.render_state != "retired",
                ~select(table.c.chunk_id).where(table.c.session_id == sessions.c.session_id).exists(),
                ~select(tombstones.c.session_id).where(tombstones.c.session_id == sessions.c.session_id).exists(),
            )
            .order_by(activity.desc(), sessions.c.session_id.desc())
            .limit(limit)
        )
        if before is not None:
            at, session_id = before
            moment = datetime.fromisoformat(at)
            statement = statement.where(or_(activity < moment, and_(activity == moment, sessions.c.session_id < session_id)))
        with _read_snapshot(self.engine) as connection:
            rows = connection.execute(statement).mappings().all()
        items = [
            {"session_id": str(row["session_id"]), "provider": row["provider"], "last_activity_at": _iso(row["last_activity_at"])}
            for row in rows
        ]
        last = items[-1] if len(items) == limit else None
        return {"sessions": items, "next": [last["last_activity_at"], last["session_id"]] if last is not None else None}

    def transcript_chunks_known_batch(self, *, object_hashes: tuple[str, ...]) -> dict[str, Any]:
        """Which of these chunk object hashes an index row names (the orphan sweep's check)."""

        table = TranscriptChunk.__table__
        with _read_snapshot(self.engine) as connection:
            known = connection.execute(select(table.c.object_hash).where(table.c.object_hash.in_(object_hashes))).scalars().all()
        return {"known": sorted(set(known))}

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
        now = datetime.now(UTC)
        with _write_transaction(self.engine) as connection:
            found, deleted = _session_state(connection, session_id)
            if deleted:
                return {"session_deleted": True}
            if not found:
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
                        "id_filter": bytes.fromhex(chunk["id_filter"]),
                        "pinned": bool(chunk["pinned"]),
                        **{name: chunk[name] for name in TRANSCRIPT_CHUNK_FIELDS},
                    }
                    for chunk in chunks
                ],
            )
        return {"conflict": False, "revision": commit_seq, "written": len(chunks)}

    def window_transcript_chunks(
        self,
        *,
        session_id: str,
        before: tuple[str, str] | None,
        min_rows: int,
        since: int | None,
        max_chunks: int,
    ) -> dict[str, Any]:
        """The index rows a window or changes read needs, oldest place first, from one snapshot.

        Window (``since`` None): the chunks holding the newest ``min_rows``
        rows before the place ``before`` (order, row id; None: the head),
        walked newest first on ``(session_id, first_order, first_row_id)``.
        Chunk place ranges do not overlap, so only the newest chunk can hold
        rows at or after ``before``; its rows are not counted. ``more`` is
        true when ``max_chunks`` stopped the walk first.

        Changes (``since`` set): the chunks with a version above ``since``
        (rows with a newer version live only there), by the
        ``(session_id, version)`` index; ``more`` (and no chunks) when there
        are over ``max_chunks`` of them.

        Also the session's revision, owner, render generation and whether it
        is retired, so the reader needs no second catalog read.
        """

        table = TranscriptChunk.__table__
        sessions = StorageSession.__table__
        tombstones = SessionTombstone.__table__
        with _read_snapshot(self.engine) as connection:
            deleted = connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_id)).first()
            session = (
                connection.execute(
                    select(sessions.c.owner_id, sessions.c.current_render_generation, sessions.c.raw_state, sessions.c.render_state).where(
                        sessions.c.session_id == session_id
                    )
                )
                .mappings()
                .first()
            )
            if deleted is not None or session is None:
                return {"found": False, "deleted": deleted is not None, "revision": 0, "chunks": [], "more": False}
            result: dict[str, Any] = {
                "found": True,
                "deleted": False,
                "owner_id": session["owner_id"],
                "render_generation": session["current_render_generation"],
                "retired": "retired" in (session["raw_state"], session["render_state"]),
                "revision": _revision(connection, session_id),
            }
            if since is not None:
                rows = (
                    connection.execute(
                        select(table)
                        .where(table.c.session_id == session_id, table.c.version > since)
                        .order_by(table.c.first_order, table.c.first_row_id)
                        .limit(max_chunks + 1)
                    )
                    .mappings()
                    .all()
                )
                more = len(rows) > max_chunks
                return {**result, "chunks": [] if more else [_chunk_dto(row) for row in rows], "more": more}
            query = select(table).where(table.c.session_id == session_id)
            if before is not None:
                order, row_id = before
                query = query.where(or_(table.c.first_order < order, and_(table.c.first_order == order, table.c.first_row_id < row_id)))
            query = query.order_by(table.c.first_order.desc(), table.c.first_row_id.desc())
            picked: list[Any] = []
            counted = 0
            more = False
            for row in connection.execute(query).mappings():
                if counted >= min_rows:
                    break
                if len(picked) >= max_chunks:
                    more = True
                    break
                picked.append(row)
                straddles = before is not None and not picked[:-1] and (row["last_order"], row["last_row_id"]) >= before
                counted += 0 if straddles else int(row["row_count"])
            return {**result, "chunks": [_chunk_dto(row) for row in reversed(picked)], "more": more}


def delete_session_transcript_chunks(connection, session_id: str) -> int:
    """Drop a deleted session's chunk index rows (its objects are then orphans the sweep removes)."""

    table = TranscriptChunk.__table__
    return int(connection.execute(delete(table).where(table.c.session_id == session_id)).rowcount or 0)


__all__ = [
    "MAX_TRANSCRIPT_CHUNK_PROBES",
    "MAX_TRANSCRIPT_CHUNK_WINDOW",
    "MAX_TRANSCRIPT_CHUNK_WRITE",
    "TRANSCRIPT_CHUNK_FIELDS",
    "TRANSCRIPT_CHUNK_FILTER_HEX",
    "TRANSCRIPT_CHUNK_WRITE_FIELDS",
    "TranscriptChunksMixin",
    "delete_session_transcript_chunks",
]
