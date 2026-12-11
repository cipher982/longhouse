"""Materialize a session's served transcript: project a suffix, diff it, store chunks.

Control-plane spec ``transcript-replica.md``, contract 1-4 and plan step 2.
``materialize_session`` is the entrypoint; the writers in contract 3 reach it
through the queue in ``zerg.services.transcript_materializer``.

The rows are today's projection, not a second implementation of it:
``project_suffix`` runs the workspace projection (the page read plus
``_page_items``) forward from a turn boundary to the head, and
``zerg.storage_v2.materialized_transcript`` freezes ids, diffs and chunks.

**Off the user lane.** Every render object a run reads is decoded on the
render pool's background lane, without the per-session read lock the pages
people open take and without filling their shared decoded-object cache
(``read_storage_v2_session_events_page(lane="background")``). The CPU-heavy
steps (the projection of a page, the diff, the rechunk) run in a thread, so a
long session's run does not hold the event loop for its whole length.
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
from zerg.storage_v2.branching import infers_branches_from_parent_links
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.materialized_transcript import Chunk
from zerg.storage_v2.materialized_transcript import OrderKey
from zerg.storage_v2.materialized_transcript import ServedRow
from zerg.storage_v2.materialized_transcript import StoredRow
from zerg.storage_v2.materialized_transcript import Suffix
from zerg.storage_v2.materialized_transcript import branch_reach_back
from zerg.storage_v2.materialized_transcript import change_set
from zerg.storage_v2.materialized_transcript import chunk_filter_keys
from zerg.storage_v2.materialized_transcript import chunk_object_path
from zerg.storage_v2.materialized_transcript import chunk_pinned
from zerg.storage_v2.materialized_transcript import cursor_order_key
from zerg.storage_v2.materialized_transcript import decode_chunk
from zerg.storage_v2.materialized_transcript import encode_chunk
from zerg.storage_v2.materialized_transcript import encode_order
from zerg.storage_v2.materialized_transcript import id_filter
from zerg.storage_v2.materialized_transcript import plan_changes
from zerg.storage_v2.materialized_transcript import probes_for
from zerg.storage_v2.materialized_transcript import rechunk
from zerg.storage_v2.materialized_transcript import served_rows
from zerg.storage_v2.materialized_transcript import suffix_ids
from zerg.storage_v2.materialized_transcript import turn_boundary
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreError
from zerg.utils.server_timing import ServerTimingRecorder

logger = logging.getLogger(__name__)

# Events per page read. A page is cut back to its last turn start, so it must
# hold at least one whole turn; a page without a turn start doubles, up to the
# cap, past which one turn is projected across two pages (its derivations then
# see half a turn each, as the whole-session read does at its own page edges).
PAGE_EVENTS = 1_000
MAX_PAGE_EVENTS = 16_000
# A start-anchored Claude read decodes its whole manifest window (up to 1,000
# render objects) whatever its limit, for branch inference. A page that serves
# fewer events than it decoded reads the same objects again on the next page:
# with 1,000-event pages and ~7.7 events an object, every object was decoded
# about 7.7 times. A Claude page therefore asks for every event its window
# holds, so each object is decoded about once (plus the cut-off last turn).
CLAUDE_PAGE_EVENTS = 1_000_000
# A generation change during a projection, or another writer between the
# chunk read and the chunk write, sends the run round again.
ATTEMPTS = 3
_MAX_CHUNK_OBJECT_BYTES = 16 * 1024 * 1024
# The render read lane of every run (see the module docstring).
READ_LANE = "background"
# The filesystem store is bound to its root, which is the tenant's own data
# directory on a hosted Runtime Host; its tenant argument only labels requests.
_STORE_TENANT = "local"
_U32_MAX = (1 << 32) - 1
_U64_MAX = (1 << 64) - 1


class MaterializeConflict(RuntimeError):
    """Other writers kept moving the session's chunks for every attempt."""


class ChunkUnreadable(RuntimeError):
    """A chunk object the index names is missing, or fails its hash or format check."""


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
    stored_session = storage.get("session") if isinstance(storage, dict) else None
    generation_id = str((stored_session if isinstance(stored_session, dict) else {}).get("current_render_generation") or "")
    base_limit = CLAUDE_PAGE_EVENTS if infers_branches_from_parent_links(getattr(session, "provider", None)) else PAGE_EVENTS
    cursor_key = key_before(boundary_key) if boundary_key is not None else None
    if boundary_key is not None and cursor_key is None:
        start = None

    rows: list[ServedRow] = []
    seen_synthesized: set[str] = set()
    limit = base_limit
    while True:
        cursor = _cursor_token(session_id, generation_id, cursor_key) if cursor_key is not None and generation_id else None
        page = await workspace.read_storage_v2_session_events_page(
            session_id=session_id, owner_id=str(owner_id), cursor=cursor, anchor="start", limit=limit, branch_mode="all", lane=READ_LANE
        )
        page_events = page.get("events")
        events = [event for event in page_events if isinstance(event, dict)] if isinstance(page_events, list) else []
        more = page.get("has_more") is True
        cut = _last_turn_start(events) if more else None
        if more and cut is None and limit < MAX_PAGE_EVENTS:
            limit = min(limit * 2, MAX_PAGE_EVENTS)
            continue
        kept = events[:cut] if cut is not None else events
        lookahead = events[cut] if cut is not None else None

        def project_page(page=page, cursor=cursor, kept=kept, lookahead=lookahead, more=more) -> list[ServedRow]:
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
            return served_rows(items, kept)

        for row in await asyncio.to_thread(project_page):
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
        limit = base_limit
    return Suffix(start=start, rows=rows, hidden_positions=frozenset(workspace._queued_copies_of_delivered_notices(facts)))


# ---------------------------------------------------------------- C: chunk objects


class ChunkObjects:
    """Chunk objects in the storage-v2 object root, beside the render objects they are made from."""

    def __init__(self, root: Path) -> None:
        self.store = FilesystemImmutableObjectStore(root)
        # Chunk objects read since this was made: what a test holds a live commit's cost to.
        self.reads = 0

    def put(self, session_id: str, rows: Sequence[StoredRow]) -> tuple[dict[str, Any], bool]:
        """Write one chunk object (idempotent: content-addressed); (its index row fields, whether this call created it)."""
        data, uncompressed = encode_chunk(session_id, rows)
        object_hash = hashlib.sha256(data).hexdigest()
        path = chunk_object_path(session_id, object_hash)
        stored = self.store.put_if_absent(tenant_id=_STORE_TENANT, key=path, data=data, sha256=object_hash)
        if stored.reused:
            # An identical object no index row names may be a day old: young
            # again, the orphan sweep's age margin covers this write's index row.
            self.store.touch(tenant_id=_STORE_TENANT, key=path)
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
            "id_filter": id_filter(chunk_filter_keys(rows)).hex(),
            "pinned": chunk_pinned(rows),
        }, not stored.reused

    def get(self, session_id: str, chunk: dict[str, Any]) -> Chunk:
        """One chunk's rows; ``ChunkUnreadable`` when its object is missing or fails verification."""
        self.reads += 1
        version = int(chunk["version"])
        try:
            data = self.store.read_verified(
                tenant_id=_STORE_TENANT, key=str(chunk["object_path"]), sha256=str(chunk["object_hash"]), max_bytes=_MAX_CHUNK_OBJECT_BYTES
            )
            rows = decode_chunk(data, session_id=session_id, chunk_version=version)
        except (ObjectStoreError, ValueError) as exc:
            raise ChunkUnreadable(f"transcript chunk {chunk.get('chunk_id')} of {session_id} is unreadable: {exc}") from exc
        return Chunk(
            chunk_id=int(chunk["chunk_id"]),
            version=version,
            rows=rows,
            object_path=str(chunk["object_path"]),
            object_hash=str(chunk["object_hash"]),
        )

    def delete(self, path: str, object_hash: str) -> bool:
        return self.store.delete_verified(tenant_id=_STORE_TENANT, key=path, sha256=object_hash, sync_directory=False)


def _load_chunks(objects: ChunkObjects, session_id: str, index_rows: Sequence[dict[str, Any]]) -> list[Chunk]:
    return [objects.get(session_id, chunk) for chunk in index_rows]


def _put_chunks(objects: ChunkObjects, session_id: str, pieces: Sequence[Sequence[StoredRow]]) -> list[tuple[dict[str, Any], bool]]:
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


class _Moved(RuntimeError):
    """Another writer replaced chunks between two index reads of one run."""


class _ChunkView:
    """The chunks one run has loaded, all from one revision of the session's index.

    A live commit loads the chunks from its turn boundary to the head, then
    the few elsewhere the diff could touch (``probes_for``, pinned chunks, the
    chunk a row placed before the window lands in), never the whole session.
    """

    def __init__(self, catalogd: Any, objects: ChunkObjects, session_id: UUID) -> None:
        self.catalogd = catalogd
        self.objects = objects
        self.session_id = str(session_id)
        self.chunks: dict[int, Chunk] = {}
        self.revision: int | None = None
        self.count = 0
        self.found = True
        self.probed: set[str] = set()
        self.covered: set[tuple[str, str]] = set()

    async def select(self, **params: Any) -> dict[str, Any]:
        result = await self.catalogd.call("storage.session.transcript_chunks.select.v2", {"session_id": self.session_id, **params})
        if result.get("found") is not True:
            self.found = False
            return result
        revision = int(result["revision"])
        if self.revision is not None and revision != self.revision:
            raise _Moved
        self.revision = revision
        self.count = int(result["chunk_count"])
        fresh = [chunk for chunk in result["chunks"] if int(chunk["chunk_id"]) not in self.chunks]
        for chunk in await asyncio.to_thread(_load_chunks, self.objects, self.session_id, fresh):
            assert chunk.chunk_id is not None
            self.chunks[chunk.chunk_id] = chunk
        result["loaded"] = len(fresh)
        return result

    @property
    def complete(self) -> bool:
        return len(self.chunks) == self.count

    def ordered(self) -> list[Chunk]:
        return sorted((chunk for chunk in self.chunks.values() if chunk.rows), key=lambda chunk: chunk.first)

    def rows(self) -> list[StoredRow]:
        return sorted((row for chunk in self.chunks.values() for row in chunk.rows), key=lambda row: row.place)


def _place(from_order_key: str | Sequence[Any] | None) -> str | None:
    """A from place as an order string: an order key, an order string (``time_order``, ``CURRENT_TURN``), or None."""

    if from_order_key is None or isinstance(from_order_key, str):
        return from_order_key
    return encode_order(from_order_key)


def _earliest(result: dict[str, Any]) -> tuple[str, str] | None:
    places = [(str(chunk["first_order"]), str(chunk["first_row_id"])) for chunk in result.get("chunks") or ()]
    return min(places) if places else None


async def _find_boundary(view: _ChunkView, from_order: str) -> StoredRow | None:
    """The stored turn start for ``from_order``, walking back from ``from_order`` only as far as the turn begins.

    Reads the chunks from ``from_order`` to the head and the one before, then
    earlier ones in growing steps. Only that contiguous run is trusted (a
    pinned or probed chunk elsewhere says nothing about what lies between). A
    boundary is proven once a visible row that is not a user row stands
    before it in the run (the run of prompt rows is whole), or the run
    reaches the session's first chunk.
    """

    result = await view.select(since=[from_order, ""], before=[from_order, ""], before_limit=1)
    if not view.found:
        return None
    run_start = _earliest(result)
    reached_start = result.get("reached_start") is True
    step = 1
    while True:
        if run_start is None:
            return None
        rows = [row for row in view.rows() if row.place >= run_start]
        boundary = turn_boundary(rows, from_order)
        if reached_start:
            return boundary
        if boundary is not None and any(row.place < boundary.place and row.ident[0] == "e" and not row.hidden for row in rows):
            return boundary
        step = min(step * 2, 64)
        result = await view.select(before=list(run_start), before_limit=step)
        reached_start = result.get("reached_start") is True
        run_start = min(run_start, _earliest(result) or run_start)


async def _claude_parent_entries(catalogd: Any, session_id: UUID, owner_id: int) -> list[dict[str, Any]]:
    from zerg.services.storage_v2_turn_index import index_user_entries

    index = await catalogd.call("storage.session.turn_index.v2", {"session_id": str(session_id), "owner_id": str(owner_id)})
    if index.get("found") is not True or index.get("retired") is True:
        return []
    entries, _objects, _decoded = await index_user_entries(index, session_id=session_id, lane=READ_LANE)
    return entries


ParentEntries = Callable[[Any, UUID, int], Awaitable[list[dict[str, Any]]]]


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


async def _session_of(catalogd: Any, session_id: UUID) -> tuple[int, str] | None:
    """(owner id, provider) of a stored session, or None."""

    result = await catalogd.call("storage.session.read.v2", {"session_id": str(session_id), "scope": "session"})
    session = result.get("session") if result.get("found") is True else None
    if not isinstance(session, dict) or session.get("owner_id") is None:
        return None
    return int(session["owner_id"]), str(session.get("provider") or "")


async def _delete_unreferenced(catalogd: Any, objects: ChunkObjects, created: Sequence[dict[str, Any]]) -> int:
    """Delete objects a refused write created that no index row names (a concurrent writer may have made the same one)."""

    if not created:
        return 0
    answer = await catalogd.call(
        "storage.session.transcript_chunks.known.batch.v2", {"object_hashes": sorted({item["object_hash"] for item in created})}
    )
    known = set(answer.get("known") or ())
    removed = 0
    for item in created:
        if item["object_hash"] not in known:
            removed += int(await asyncio.to_thread(objects.delete, item["object_path"], item["object_hash"]))
    return removed


async def materialize_session(
    session_id: UUID,
    from_order_key: str | Sequence[Any] | None = None,
    *,
    owner_id: int | None = None,
    provider: str | None = None,
    catalogd: Any = None,
    objects: ChunkObjects | None = None,
    project: Projector = project_suffix,
    parent_entries: ParentEntries = _claude_parent_entries,
) -> dict[str, Any] | None:
    """Bring a session's stored rows up to date from ``from_order_key`` (None: the whole session); the change set.

    ``from_order_key`` is a render order key, or an order string: a row's
    ``order``, ``time_order(t)`` for a writer that knows only a time, or
    ``CURRENT_TURN`` for one that knows nothing. The suffix starts at the user
    row that opens the stored turn holding that place (``turn_boundary``), or
    at the first row when nothing is stored yet or no turn starts before it.
    For a Claude session a suffix that serves a new user row reaches back to
    any earlier user row sharing its parent (``branch_reach_back``). Changed
    rows are written as new chunk objects and swapped into the chunk index in
    one catalog write, whose ``commit_seq`` is their version and the session's
    new revision.

    Cost: a live commit reads the chunks from its boundary to the head plus
    the few elsewhere its diff could touch (``_ChunkView``), not the session.

    Idempotent: a run that finds nothing changed writes nothing and returns
    an empty change set at the current revision.

    Concurrency: one run per session at a time in this process (an asyncio
    lock), so a burst of commits does not project the same suffix in
    parallel; and the catalog write is a compare-and-swap on the session's
    revision, so a run in another process, or one that read the chunks
    before another write landed, is refused and computes again from the new
    chunks. A refused run deletes the objects it created that no index row
    names; objects a successful swap replaced are left to the orphan sweep
    (``zerg.services.render_reclaim``), since a reader may hold an index read
    that still names them.

    The change set follows replica.ts: ``{base_revision, revision, rows}``.
    """

    catalogd = catalogd or workspace._catalogd_or_unavailable()
    objects = objects or default_chunk_objects()
    if owner_id is None:
        facts = await _session_of(catalogd, session_id)
        if facts is None:
            return None
        owner_id, provider = facts
    reach_back = infers_branches_from_parent_links(provider)
    from_place = _place(from_order_key)
    async with _session_lock(session_id):
        for _attempt in range(ATTEMPTS):
            try:
                outcome = await _materialize_once(
                    session_id,
                    from_place,
                    owner_id=owner_id,
                    reach_back=reach_back,
                    catalogd=catalogd,
                    objects=objects,
                    project=project,
                    parent_entries=parent_entries,
                )
            except _Moved:
                logger.info("transcript materializer: chunks moved during the read, computing again session_id=%s", session_id)
                continue
            except ChunkUnreadable as exc:
                # Chunks are derived: a lost one costs a recompute, never a run that fails forever.
                logger.warning("transcript materializer: %s; rebuilding the session from scratch", exc)
                outcome = await _rebuild(session_id, owner_id=owner_id, catalogd=catalogd, objects=objects, project=project)
            if isinstance(outcome, str):  # "conflict"
                logger.info("transcript materializer: chunks moved underneath, computing again session_id=%s", session_id)
                continue
            return outcome
    raise MaterializeConflict(f"transcript chunks of {session_id} kept changing for {ATTEMPTS} attempts")


def _serves_new_user_row(view: _ChunkView, suffix: Suffix) -> bool:
    """Whether the suffix serves a user row nothing stored holds (a Claude branch may reach back from it)."""

    stored = view.rows()
    stored_ids = {row.id for row in stored}
    ids = suffix_ids(stored, suffix)
    return any(
        row.key is not None and row_id not in stored_ids and row.item.get("event", {}).get("role") == "user"
        for row_id, row in zip(ids, suffix.rows, strict=True)
    )


def _diff(view: _ChunkView, suffix: Suffix, window_first: tuple[str, str] | None) -> tuple[list[StoredRow], set[str], set[Any]]:
    """(changed rows, ids to probe, places to cover) of the suffix against the chunks loaded so far."""

    stored = view.rows()
    ids = suffix_ids(stored, suffix)
    changed = plan_changes(stored, suffix, ids=ids)
    if view.complete:
        return changed, set(), set()
    probes = probes_for({row.id for row in stored}, suffix, ids) - view.probed
    covers = {row.place for row in changed if window_first is None or row.place < window_first} - view.covered
    return changed, probes, covers


async def _rebuild(
    session_id: UUID, *, owner_id: int, catalogd: Any, objects: ChunkObjects, project: Projector
) -> dict[str, Any] | str | None:
    """Replace every chunk of a session with a fresh projection of the whole session, reading no stored chunk.

    For a session one of whose chunk objects is gone or corrupt. Its rows
    are assigned ids afresh and the change set says ``reset``: a client
    reads a fresh tail rather than applying it. Same compare-and-swap as a
    normal run ("conflict" when another write got there first).
    """

    index = await catalogd.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)})
    if index.get("found") is not True:
        return None
    revision = int(index["revision"])
    suffix = await project(session_id=session_id, owner_id=owner_id, boundary_key=None)
    if suffix is None:
        return None
    changed = await asyncio.to_thread(plan_changes, [], suffix)
    plan = await asyncio.to_thread(rechunk, [], changed)
    written = await asyncio.to_thread(_put_chunks, objects, str(session_id), plan.write)
    result = await catalogd.call(
        "storage.session.transcript_chunks.write.v2",
        {
            "session_id": str(session_id),
            "base_revision": revision,
            "delete_chunk_ids": [int(chunk["chunk_id"]) for chunk in index.get("chunks") or ()],
            "chunks": [fields for fields, _created in written],
        },
    )
    if result.get("conflict") is True:
        await _delete_unreferenced(catalogd, objects, [fields for fields, created in written if created])
        return "conflict"
    new_revision = int(result["revision"])
    logger.info(
        "transcript rebuilt session_id=%s base_revision=%s revision=%s rows=%s chunks_written=%s chunks_replaced=%s",
        session_id,
        revision,
        new_revision,
        len(changed),
        len(written),
        len(index.get("chunks") or ()),
    )
    return {
        "session_id": str(session_id),
        **change_set([replace(row, version=None) for row in changed], base_revision=revision, revision=new_revision),
        "reset": True,
    }


async def _materialize_once(
    session_id: UUID,
    from_place: str | None,
    *,
    owner_id: int,
    reach_back: bool,
    catalogd: Any,
    objects: ChunkObjects,
    project: Projector,
    parent_entries: ParentEntries,
) -> dict[str, Any] | str | None:
    view = _ChunkView(catalogd, objects, session_id)
    if from_place is None:
        await view.select(since=["", ""])
        boundary = None
    else:
        boundary = await _find_boundary(view, from_place)
    if not view.found:
        return None
    if boundary is None and not view.complete:
        await view.select(since=["", ""])
    elif boundary is not None:
        await view.select(since=list(boundary.place), pinned=True)

    suffix = await project(session_id=session_id, owner_id=owner_id, boundary_key=boundary.key if boundary is not None else None)
    if suffix is None:
        return None
    while reach_back and boundary is not None:
        if not await asyncio.to_thread(_serves_new_user_row, view, suffix):
            break
        if boundary.key is None:
            break
        earliest = branch_reach_back(await parent_entries(catalogd, session_id, owner_id), boundary.key)
        if earliest is None:
            break
        reached = await _find_boundary(view, encode_order(earliest))
        if reached is not None and reached.place >= boundary.place:
            break
        boundary = reached
        if boundary is None:
            await view.select(since=["", ""])
        else:
            await view.select(since=list(boundary.place), pinned=True)
        suffix = await project(session_id=session_id, owner_id=owner_id, boundary_key=boundary.key if boundary is not None else None)
        if suffix is None:
            return None

    window = view.ordered()
    window_first = None
    if boundary is not None:
        window_first = next((chunk.first for chunk in window if chunk.last >= boundary.place), None)
    while True:
        changed, probes, covers = await asyncio.to_thread(_diff, view, suffix, window_first)
        if view.complete:
            break
        if not probes and not covers:
            break
        view.probed |= probes
        view.covered |= covers
        result = await view.select(probes=sorted(probes), cover=[list(place) for place in sorted(covers)])
        if not result.get("loaded"):
            break

    revision = int(view.revision or 0)
    if not changed:
        return {"session_id": str(session_id), **change_set([], base_revision=revision, revision=revision)}
    plan = await asyncio.to_thread(lambda: rechunk(view.ordered(), changed))
    written = await asyncio.to_thread(_put_chunks, objects, str(session_id), plan.write)
    result = await catalogd.call(
        "storage.session.transcript_chunks.write.v2",
        {
            "session_id": str(session_id),
            "base_revision": revision,
            "delete_chunk_ids": [chunk.chunk_id for chunk in plan.delete if chunk.chunk_id is not None],
            "chunks": [fields for fields, _created in written],
        },
    )
    if result.get("conflict") is True:
        await _delete_unreferenced(catalogd, objects, [fields for fields, created in written if created])
        return "conflict"
    new_revision = int(result["revision"])
    logger.info(
        "transcript materialized session_id=%s base_revision=%s revision=%s rows=%s chunks_read=%s chunks_total=%s "
        "chunks_written=%s chunks_replaced=%s",
        session_id,
        revision,
        new_revision,
        len(changed),
        len(view.chunks),
        view.count,
        len(written),
        len(plan.delete),
    )
    return {
        "session_id": str(session_id),
        **change_set([replace(row, version=None) for row in changed], base_revision=revision, revision=new_revision),
    }


__all__ = [
    "ChunkObjects",
    "ChunkUnreadable",
    "MaterializeConflict",
    "key_before",
    "materialize_session",
    "project_suffix",
    "read_stored_rows",
]
