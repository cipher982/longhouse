"""Materialize a session's served transcript: project a suffix, diff it, store chunks.

Control-plane spec ``transcript-replica.md``, contract 1-4 and plan step 2.
Not wired to ingest, the wake or any route yet: ``materialize_session`` is the
entrypoint the writers in contract 3 will call.

The rows are today's projection, not a second implementation of it:
``project_suffix`` runs the workspace projection (the page read plus
``_page_items``) forward from a turn boundary to the head, and
``zerg.storage_v2.materialized_transcript`` freezes ids, diffs and chunks.
"""

from __future__ import annotations

import asyncio
import hashlib
import logging
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import replace
from pathlib import Path
from typing import Any
from uuid import UUID
from weakref import WeakValueDictionary

from fastapi import HTTPException
from fastapi import status

from zerg.services import storage_v2_workspace as workspace
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.materialized_transcript import Chunk
from zerg.storage_v2.materialized_transcript import OrderKey
from zerg.storage_v2.materialized_transcript import ServedRow
from zerg.storage_v2.materialized_transcript import StoredRow
from zerg.storage_v2.materialized_transcript import Suffix
from zerg.storage_v2.materialized_transcript import change_set
from zerg.storage_v2.materialized_transcript import chunk_object_path
from zerg.storage_v2.materialized_transcript import cursor_order_key
from zerg.storage_v2.materialized_transcript import decode_chunk
from zerg.storage_v2.materialized_transcript import encode_chunk
from zerg.storage_v2.materialized_transcript import encode_order
from zerg.storage_v2.materialized_transcript import plan_changes
from zerg.storage_v2.materialized_transcript import rechunk
from zerg.storage_v2.materialized_transcript import served_rows
from zerg.storage_v2.materialized_transcript import turn_boundary
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.utils.server_timing import ServerTimingRecorder

logger = logging.getLogger(__name__)

# Events per page read. A page is cut back to its last turn start, so it must
# hold at least one whole turn; a page without a turn start doubles, up to the
# cap, past which one turn is projected across two pages (its derivations then
# see half a turn each, as the whole-session read does at its own page edges).
PAGE_EVENTS = 1_000
MAX_PAGE_EVENTS = 16_000
# A generation change during a projection, or another writer between the
# chunk read and the chunk write, sends the run round again.
ATTEMPTS = 3
_MAX_CHUNK_OBJECT_BYTES = 16 * 1024 * 1024
# The filesystem store is bound to its root, which is the tenant's own data
# directory on a hosted Runtime Host; its tenant argument only labels requests.
_STORE_TENANT = "local"
_U32_MAX = (1 << 32) - 1
_U64_MAX = (1 << 64) - 1


class MaterializeConflict(RuntimeError):
    """Other writers kept moving the session's chunks for every attempt."""


# ---------------------------------------------------------------- B: the projection, from a turn boundary


def key_before(key: Sequence[Any]) -> OrderKey | None:
    """An order key just before ``key``: no render row stands between them. None when ``key`` is the smallest there is.

    The reader serves rows strictly after a start cursor, so a cursor here
    makes the row at ``key`` the first one read.
    """

    order_time_us, machine_id, provider, opaque_source_id, source_epoch, position, subordinal = key
    if subordinal > 0:
        return (order_time_us, machine_id, provider, opaque_source_id, str(source_epoch), position, subordinal - 1)
    if position > 0:
        return (order_time_us, machine_id, provider, opaque_source_id, str(source_epoch), position - 1, _U32_MAX)
    epoch = UUID(str(source_epoch))
    if epoch.int > 0:
        # UUID text is fixed-width lowercase hex, so text order is integer order.
        return (order_time_us, machine_id, provider, opaque_source_id, str(UUID(int=epoch.int - 1)), _U64_MAX, _U32_MAX)
    return None


def _cursor_token(session_id: UUID, generation_id: str, key: Sequence[Any]) -> str:
    return render_detail_cursor_token(
        RenderDetailCursor(
            session_id=session_id,
            render_generation=UUID(generation_id),
            order_time_us=int(key[0]),
            machine_id=str(key[1]),
            provider=str(key[2]),
            opaque_source_id=str(key[3]),
            source_epoch=UUID(str(key[4])),
            source_position=int(key[5]),
            event_subordinal=int(key[6]),
        )
    )


def _last_turn_start(events: Sequence[dict[str, Any]]) -> int | None:
    """Index of the last user row after index 0 that starts a run of user rows (one prompt can be several rows)."""

    for index in range(len(events) - 1, 0, -1):
        if events[index].get("role") == "user" and events[index - 1].get("role") != "user":
            return index
    return None


async def project_suffix(*, session_id: UUID, owner_id: int, boundary_key: Sequence[Any] | None) -> Suffix | None:
    """Today's projection of a session from the row at ``boundary_key`` (None: the first row) to the head.

    Full detail, every branch. None when nothing is served under this id (a
    deleted session, or an alias of another session). The read is paged, and
    each page is cut back to its last turn start so a turn's derivations (tool
    completion, turn ends, copy folding, branch inference) see the whole
    turn. The cut-off turn start rides along as a lookahead row and its own
    item is dropped: it bounds the page's time window, so a turn end fact, an
    API error or a sleep written between the page's last row and the next
    turn is placed exactly as a single read of both would place it.
    """

    for attempt in range(ATTEMPTS):
        try:
            return await _project_suffix_once(session_id=session_id, owner_id=owner_id, boundary_key=boundary_key)
        except HTTPException as exc:
            if exc.status_code != status.HTTP_409_CONFLICT or attempt == ATTEMPTS - 1:
                raise
            logger.info("transcript materializer: render generation moved, projecting again session_id=%s", session_id)
    raise AssertionError("unreachable")


async def _project_suffix_once(*, session_id: UUID, owner_id: int, boundary_key: Sequence[Any] | None) -> Suffix | None:
    catalogd = workspace._catalogd_or_unavailable()
    if catalogd is None:
        return None
    timing = ServerTimingRecorder()
    resolved = await workspace._resolve_storage_v2_session(catalogd, session_id, owner_id=owner_id, timing=timing)
    if resolved is None or resolved[0] != session_id:
        return None
    _session_id, session, _commit_seq, storage, storage_result = resolved
    start = encode_order(boundary_key) if boundary_key is not None else None
    if storage is None:
        return Suffix(start=start, rows=[])
    (receipts, facts), sleeps = await asyncio.gather(
        workspace._session_provenance(catalogd, session_id, storage),
        workspace._machine_sleeps(
            catalogd, owner_id=owner_id, device_id=getattr(session, "device_id", None), since=getattr(session, "started_at", None)
        ),
    )
    media_refs = storage_result.get("media_refs") if storage_result is not None else None
    generation_id = str((storage.get("session") or {}).get("current_render_generation") or "")
    cursor_key = key_before(boundary_key) if boundary_key is not None else None
    if boundary_key is not None and cursor_key is None:
        start = None

    rows: list[ServedRow] = []
    seen_synthesized: set[str] = set()
    limit = PAGE_EVENTS
    while True:
        cursor = _cursor_token(session_id, generation_id, cursor_key) if cursor_key is not None and generation_id else None
        page = await workspace.read_storage_v2_session_events_page(
            session_id=session_id, owner_id=str(owner_id), cursor=cursor, anchor="start", limit=limit, branch_mode="all"
        )
        events = [event for event in page.get("events") or [] if isinstance(event, dict)]
        more = page.get("has_more") is True
        cut = _last_turn_start(events) if more else None
        if more and cut is None and limit < MAX_PAGE_EVENTS:
            limit = min(limit * 2, MAX_PAGE_EVENTS)
            continue
        kept = events[:cut] if cut is not None else events
        lookahead = events[cut] if cut is not None else None
        items, _turn_ends = workspace._page_items(
            owner_id=owner_id,
            session_id=session_id,
            session=session,
            anchor="start",
            cursor=cursor,
            page={**page, "events": [*kept, *([lookahead] if lookahead is not None else [])], "has_more": more},
            receipts=receipts,
            facts=facts,
            media_refs=media_refs if isinstance(media_refs, list) else [],
            machine_sleeps=sleeps,
        )
        for row in served_rows(items, kept):
            if row.key is None:
                if lookahead is not None and row.item.get("event", {}).get("cursor") == lookahead.get("cursor"):
                    continue
                # A synthesized row two pages both place (its time is the seam) is one row.
                if row.projected_id in seen_synthesized:
                    continue
                seen_synthesized.add(row.projected_id)
            rows.append(row)
        if not more or not kept:
            break
        cursor_key = cursor_order_key(str(kept[-1]["cursor"]))
        limit = PAGE_EVENTS
    return Suffix(start=start, rows=rows, hidden_positions=frozenset(workspace._queued_copies_of_delivered_notices(facts)))


# ---------------------------------------------------------------- C: chunk objects


class ChunkObjects:
    """Chunk objects in the storage-v2 object root, beside the render objects they are made from."""

    def __init__(self, root: Path) -> None:
        self.store = FilesystemImmutableObjectStore(root)

    def put(self, session_id: str, rows: Sequence[StoredRow]) -> dict[str, Any]:
        """Write one chunk object (idempotent: content-addressed); its index row fields."""
        data, uncompressed = encode_chunk(session_id, rows)
        object_hash = hashlib.sha256(data).hexdigest()
        path = chunk_object_path(session_id, object_hash)
        self.store.put_if_absent(tenant_id=_STORE_TENANT, key=path, data=data, sha256=object_hash)
        first, last = rows[0], rows[-1]
        return {
            "first_order": first.order,
            "first_row_id": first.id,
            "last_order": last.order,
            "last_row_id": last.id,
            "row_count": len(rows),
            "object_path": path,
            "object_hash": object_hash,
            "compressed_size": len(data),
            "uncompressed_size": uncompressed,
        }

    def get(self, session_id: str, chunk: dict[str, Any]) -> Chunk:
        data = self.store.read_verified(
            tenant_id=_STORE_TENANT, key=str(chunk["object_path"]), sha256=str(chunk["object_hash"]), max_bytes=_MAX_CHUNK_OBJECT_BYTES
        )
        version = int(chunk["version"])
        return Chunk(
            chunk_id=int(chunk["chunk_id"]),
            version=version,
            rows=decode_chunk(data, session_id=session_id, chunk_version=version),
            object_path=str(chunk["object_path"]),
            object_hash=str(chunk["object_hash"]),
        )


def _load_chunks(objects: ChunkObjects, session_id: str, index_rows: Sequence[dict[str, Any]]) -> list[Chunk]:
    return [objects.get(session_id, chunk) for chunk in index_rows]


def _put_chunks(objects: ChunkObjects, session_id: str, pieces: Sequence[Sequence[StoredRow]]) -> list[dict[str, Any]]:
    return [objects.put(session_id, rows) for rows in pieces]


def default_chunk_objects() -> ChunkObjects:
    from zerg.services.raw_object_workers import storage_v2_root

    return ChunkObjects(storage_v2_root())


async def read_stored_rows(
    session_id: UUID, *, catalogd: Any = None, objects: ChunkObjects | None = None
) -> tuple[int, list[StoredRow]] | None:
    """(revision, every stored row oldest first) of a session, or None when it is not found."""

    catalogd = catalogd or workspace._catalogd_or_unavailable()
    objects = objects or default_chunk_objects()
    index = await catalogd.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)})
    if index.get("found") is not True:
        return None
    chunks = await asyncio.to_thread(_load_chunks, objects, str(session_id), index["chunks"])
    return int(index["revision"]), sorted((row for chunk in chunks for row in chunk.rows), key=lambda row: row.place)


# ---------------------------------------------------------------- D: the entrypoint

_MATERIALIZE_LOCKS: WeakValueDictionary[str, asyncio.Lock] = WeakValueDictionary()

Projector = Callable[..., Awaitable[Suffix | None]]


def _session_lock(session_id: UUID) -> asyncio.Lock:
    key = str(session_id)
    lock = _MATERIALIZE_LOCKS.get(key)
    if lock is None:
        lock = asyncio.Lock()
        _MATERIALIZE_LOCKS[key] = lock
    return lock


async def _owner_of(catalogd: Any, session_id: UUID) -> int | None:
    result = await catalogd.call("storage.session.read.v2", {"session_id": str(session_id), "scope": "session"})
    session = result.get("session") if result.get("found") is True else None
    owner = session.get("owner_id") if isinstance(session, dict) else None
    return int(owner) if owner is not None else None


async def materialize_session(
    session_id: UUID,
    from_order_key: Sequence[Any] | None = None,
    *,
    owner_id: int | None = None,
    catalogd: Any = None,
    objects: ChunkObjects | None = None,
    project: Projector = project_suffix,
) -> dict[str, Any] | None:
    """Bring a session's stored rows up to date from ``from_order_key`` (None: the whole session); the change set.

    The suffix starts at the user row that opens the stored turn holding
    ``from_order_key`` (``turn_boundary``), or at the first row when nothing
    is stored yet or no turn starts before it. Changed rows are written as
    new chunk objects and swapped into the chunk index in one catalog write,
    whose ``commit_seq`` is their version and the session's new revision.

    Idempotent: a run that finds nothing changed writes nothing and returns
    an empty change set at the current revision.

    Concurrency: one run per session at a time in this process (an asyncio
    lock), so a burst of commits does not project the same suffix in
    parallel; and the catalog write is a compare-and-swap on the session's
    revision, so a run in another process, or one that read the chunks
    before another write landed, is refused and computes again from the new
    chunks. The lock alone would not cover two processes; the swap alone
    would waste a projection per collision. A refused run leaves only
    unreferenced content-addressed objects behind.

    The change set follows replica.ts: ``{base_revision, revision, rows}``.
    """

    catalogd = catalogd or workspace._catalogd_or_unavailable()
    objects = objects or default_chunk_objects()
    if owner_id is None:
        owner_id = await _owner_of(catalogd, session_id)
        if owner_id is None:
            return None
    async with _session_lock(session_id):
        for _attempt in range(ATTEMPTS):
            index = await catalogd.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)})
            if index.get("found") is not True:
                return None
            revision = int(index["revision"])
            chunks = await asyncio.to_thread(_load_chunks, objects, str(session_id), index["chunks"])
            stored = [row for chunk in chunks for row in chunk.rows]
            boundary = turn_boundary(stored, encode_order(from_order_key)) if from_order_key is not None and stored else None
            suffix = await project(session_id=session_id, owner_id=owner_id, boundary_key=boundary.key if boundary is not None else None)
            if suffix is None:
                return None
            changed = plan_changes(stored, suffix)
            if not changed:
                return {"session_id": str(session_id), **change_set([], base_revision=revision, revision=revision)}
            plan = rechunk(chunks, changed)
            written = await asyncio.to_thread(_put_chunks, objects, str(session_id), plan.write)
            result = await catalogd.call(
                "storage.session.transcript_chunks.write.v2",
                {
                    "session_id": str(session_id),
                    "base_revision": revision,
                    "delete_chunk_ids": [chunk.chunk_id for chunk in plan.delete if chunk.chunk_id is not None],
                    "chunks": written,
                },
            )
            if result.get("conflict") is True:
                logger.info("transcript materializer: chunks moved underneath, computing again session_id=%s", session_id)
                continue
            new_revision = int(result["revision"])
            logger.info(
                "transcript materialized session_id=%s base_revision=%s revision=%s rows=%s chunks_written=%s chunks_replaced=%s",
                session_id,
                revision,
                new_revision,
                len(changed),
                len(written),
                len(plan.delete),
            )
            return {
                "session_id": str(session_id),
                **change_set([replace(row, version=None) for row in changed], base_revision=revision, revision=new_revision),
            }
    raise MaterializeConflict(f"transcript chunks of {session_id} kept changing for {ATTEMPTS} attempts")


__all__ = [
    "ChunkObjects",
    "MaterializeConflict",
    "key_before",
    "materialize_session",
    "project_suffix",
    "read_stored_rows",
]
