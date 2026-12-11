"""Read a session's materialized transcript: window reads and change sets from stored chunks.

Control-plane spec ``transcript-replica.md``, contract 6 and 7; the client is
``web/src/shared/transcript/replica.ts`` (``WindowRead``, ``ChangeSet``). The
rows are the stored facts ``zerg.services.materialized_transcript`` wrote;
nothing here runs the projection or derives row state. A read does three
things to a stored row and nothing else, all per reader:

- mints ``event.cursor`` from the row's render order key and the session's
  current render generation (the token ``/event-bodies`` and older clients
  take), for rows that came from a render record;
- signs media and attachment URLs again (``?mt=``) for the reading owner,
  from the unsigned paths the body keeps;
- with ``detail=lite``, cuts tool bodies to their collapsed previews
  (``transcript_lite.lite_row_event``).

**Places.** A row's place is ``(order, id)``, the ``windowKey`` of replica.ts
(``${order}\\u0000${id}``). On the wire, ``before`` is
``<order>~<base64url(utf-8 id), unpadded>``: ``order`` is ASCII hex, ``.``
and ``z`` and never holds ``~``, so the string is URL-safe as is and splits
at its first ``~``. A client pages up with ``before`` = the encoding of its
replica's ``from`` (or of its first held row).

**Limits.** A window read returns at most ``MAX_WINDOW_ROWS`` rows, hidden
rows included (they hold their place, as in the replica). A changes read
answers ``reset: true`` (and no rows) when more than ``CHANGES_MAX_CHUNKS``
chunks changed (about 4,096 rows of 64-row chunks, without decoding them),
or the changed rows number over ``CHANGES_MAX_ROWS`` or come to over
``CHANGES_MAX_BYTES``, estimated from their chunks' stored sizes (each
changed row is its chunk's ``uncompressed_size`` over its ``row_count``)
rather than by serializing them on the event loop. Each bound is several busy live minutes on one
session (10-25 rows and 15-45 KB raw a minute, measured 2026-12-11), so a
tab back from a short sleep catches up by rows and one back from a long one
reads a fresh tail.

**Never empty by accident.** A session with no chunks is materialized on the
read that finds it so (bounded by ``MATERIALIZE_ON_READ_TIMEOUT_SECONDS``;
the run carries on in the background past that), and the read answers 503
with ``Retry-After`` until it lands. Only a session the projection itself
serves no rows for is read as empty.
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import logging
import re
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Coroutine
from collections.abc import Sequence
from typing import Any
from uuid import UUID

from fastapi import HTTPException
from fastapi import status
from fastapi.responses import JSONResponse
from pydantic import BaseModel

from zerg.catalogd.store_mixins.transcript_chunks import MAX_TRANSCRIPT_CHUNK_WINDOW
from zerg.services import storage_v2_workspace as workspace
from zerg.services.materialized_transcript import ChunkObjects
from zerg.services.materialized_transcript import ChunkUnreadable
from zerg.services.materialized_transcript import _cursor_token
from zerg.services.materialized_transcript import default_chunk_objects
from zerg.services.materialized_transcript import materialize_session
from zerg.services.session_input_links import input_attachment_url
from zerg.services.transcript_lite import DETAIL_FULL
from zerg.services.transcript_lite import DETAIL_LITE
from zerg.services.transcript_lite import lite_row_event
from zerg.storage_v2.materialized_transcript import StoredRow

logger = logging.getLogger(__name__)

MAX_WINDOW_ROWS = 1_000
CHANGES_MAX_CHUNKS = 64
CHANGES_MAX_ROWS = 1_000
CHANGES_MAX_BYTES = 512 * 1024
# A first read of a session waits this long for it to be materialized. Most
# sessions project in well under a second (p90 333 events); the largest
# (120k events) takes longer and is answered 503 until its run lands.
MATERIALIZE_ON_READ_TIMEOUT_SECONDS = 8.0
MATERIALIZE_RETRY_AFTER_SECONDS = 5

_SELECT_METHOD = "storage.session.transcript_chunks.window.v2"
_ORDER = re.compile(r"[0-9a-z.]+")
_MEDIA_PATH = re.compile(r"/api/media/([0-9A-Fa-f]{64})/blob")
_ATTACHMENT_PATH = re.compile(r"/api/sessions/([^/?#]+)/input-attachments/([^/?#]+)/(\d+)")

Materializer = Callable[..., Coroutine[Any, Any, dict[str, Any] | None]]


class TranscriptNotReady(Exception):
    """The session's rows are being materialized; the read is answered 503 with Retry-After."""


# ---------------------------------------------------------------- wire shapes (replica.ts)


class TranscriptRow(BaseModel):
    id: str
    order: str
    version: int
    hidden: bool | None = None
    body: dict[str, Any]


class TranscriptWindowResponse(BaseModel):
    revision: int
    rows: list[TranscriptRow]
    has_older: bool


class TranscriptChangesResponse(BaseModel):
    base_revision: int
    revision: int
    rows: list[TranscriptRow]
    reset: bool


WINDOW_BEFORE_DESCRIPTION = (
    "Exclusive place to read older rows before: <order>~<base64url of the row id, utf-8, unpadded> "
    "(the windowKey of replica.ts). Omit for the tail."
)
DETAIL_DESCRIPTION = "full sends every tool body; lite cuts each to its collapsed preview"


# ---------------------------------------------------------------- places


def encode_place(order: str, row_id: str) -> str:
    """The wire form of a place: ``<order>~<base64url(id)>``."""
    encoded = base64.urlsafe_b64encode(row_id.encode("utf-8")).decode("ascii").rstrip("=")
    return f"{order}~{encoded}"


def decode_place(value: str) -> tuple[str, str]:
    """``(order, id)`` of a wire place; ValueError when it is not one."""
    order, separator, encoded = value.partition("~")
    if not separator or not _ORDER.fullmatch(order) or not encoded:
        raise ValueError("before must be <order>~<base64url row id>")
    try:
        row_id = base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4)).decode("utf-8")
    except (binascii.Error, UnicodeDecodeError) as exc:
        raise ValueError("before must be <order>~<base64url row id>") from exc
    if not row_id:
        raise ValueError("before must name a row id")
    return order, row_id


# ---------------------------------------------------------------- what a read mints


def _signed(url: object, *, owner_id: int) -> object:
    if not isinstance(url, str):
        return url
    path = url.split("?", 1)[0]
    media = _MEDIA_PATH.fullmatch(path)
    if media is not None:
        return workspace._media_url(media.group(1).lower(), owner_id=owner_id)
    attachment = _ATTACHMENT_PATH.fullmatch(path)
    if attachment is not None:
        return input_attachment_url(attachment.group(1), attachment.group(2), int(attachment.group(3)), owner_id) or url
    return url


def sign_event(event: dict[str, Any], *, owner_id: int) -> None:
    """Sign a stored event's media and attachment URLs for one reader, in place."""

    for ref in event.get("media_refs") or []:
        if isinstance(ref, dict):
            for name in ("blob_url", "thumb_url"):
                if ref.get(name):
                    ref[name] = _signed(ref[name], owner_id=owner_id)
    origin = event.get("input_origin")
    if isinstance(origin, dict):
        for attachment in origin.get("attachments") or []:
            if isinstance(attachment, dict) and attachment.get("url"):
                attachment["url"] = _signed(attachment["url"], owner_id=owner_id)
        if isinstance(origin.get("attachment_urls"), list):
            origin["attachment_urls"] = [_signed(url, owner_id=owner_id) for url in origin["attachment_urls"]]


def served_row(row: StoredRow, *, session_id: UUID, owner_id: int, generation_id: str | None, detail: str) -> dict[str, Any]:
    """A stored row as one reader gets it (replica.ts ``TranscriptRow``)."""

    wire = row.wire(version=int(row.version or 0))
    body = wire["body"]
    event = body.get("event")
    if isinstance(event, dict):
        key = row.key
        if key is not None and generation_id:
            try:
                event["cursor"] = _cursor_token(session_id, generation_id, key)
            except (TypeError, ValueError):
                logger.warning("transcript read: cannot mint a cursor session_id=%s row=%s", session_id, row.id)
        sign_event(event, owner_id=owner_id)
        if detail == DETAIL_LITE:
            body["event"] = lite_row_event(event)
    return wire


# ---------------------------------------------------------------- the index and the chunks


async def _select(
    catalogd: Any, session_id: UUID, *, before: tuple[str, str] | None, min_rows: int, since: int | None, max_chunks: int
) -> dict[str, Any]:
    return await catalogd.call(
        _SELECT_METHOD,
        {
            "session_id": str(session_id),
            "before": list(before) if before is not None else None,
            "min_rows": min_rows,
            "since": since,
            "max_chunks": max_chunks,
        },
    )


def _owned(index: dict[str, Any], owner_id: int) -> bool:
    return index.get("found") is True and index.get("retired") is not True and str(index.get("owner_id")) == str(owner_id)


async def _rows(objects: ChunkObjects, session_id: UUID, chunks: Sequence[dict[str, Any]]) -> list[StoredRow]:
    def load() -> list[StoredRow]:
        return [row for chunk in chunks for row in objects.get(str(session_id), chunk).rows]

    rows = await asyncio.to_thread(load) if chunks else []
    return sorted(rows, key=lambda row: row.place)


_IN_FLIGHT: dict[str, asyncio.Task] = {}


async def _materialize_bounded(
    session_id: UUID, *, owner_id: int, catalogd: Any, objects: ChunkObjects, materialize: Materializer, timeout: float
) -> dict[str, Any] | None:
    """Materialize a session that has no chunks; one run per session however many reads ask."""

    key = str(session_id)
    task = _IN_FLIGHT.get(key)
    if task is None:
        task = asyncio.create_task(materialize(session_id, owner_id=owner_id, catalogd=catalogd, objects=objects))
        _IN_FLIGHT[key] = task

        def finished(done: asyncio.Task) -> None:
            if _IN_FLIGHT.get(key) is done:
                _IN_FLIGHT.pop(key, None)
            # A run that outlived its reader's wait still reports its failure.
            if not done.cancelled() and done.exception() is not None:
                logger.warning("transcript read: materializing on first read failed session_id=%s", session_id, exc_info=done.exception())

        task.add_done_callback(finished)
    try:
        return await asyncio.wait_for(asyncio.shield(task), timeout=timeout)
    except TimeoutError as exc:
        logger.info("transcript read: materializing on first read is still running session_id=%s", session_id)
        raise TranscriptNotReady from exc
    except HTTPException:
        raise
    except Exception as exc:  # noqa: BLE001 - any failure leaves the session unread, never read as empty (logged by the run)
        raise TranscriptNotReady from exc


async def _indexed(
    session_id: UUID,
    *,
    owner_id: int,
    catalogd: Any,
    objects: ChunkObjects,
    materialize: Materializer,
    timeout: float,
    before: tuple[str, str] | None,
    min_rows: int,
    since: int | None,
    max_chunks: int,
) -> dict[str, Any] | None:
    """The index rows a read needs, materializing the session first when nothing is stored. None: not served."""

    index = await _select(catalogd, session_id, before=before, min_rows=min_rows, since=since, max_chunks=max_chunks)
    if not _owned(index, owner_id):
        return None
    if int(index["revision"]) > 0:
        return index
    result = await _materialize_bounded(
        session_id, owner_id=owner_id, catalogd=catalogd, objects=objects, materialize=materialize, timeout=timeout
    )
    if result is None:
        return None
    index = await _select(catalogd, session_id, before=before, min_rows=min_rows, since=since, max_chunks=max_chunks)
    if not _owned(index, owner_id):
        return None
    if int(index["revision"]) == 0 and result.get("rows"):
        # The run wrote rows the index does not show yet: never read that as empty.
        raise TranscriptNotReady
    return index


# ---------------------------------------------------------------- reads


async def read_window(
    session_id: UUID,
    *,
    owner_id: int,
    limit: int,
    before: tuple[str, str] | None = None,
    detail: str = DETAIL_FULL,
    catalogd: Any = None,
    objects: ChunkObjects | None = None,
    materialize: Materializer = materialize_session,
    timeout: float = MATERIALIZE_ON_READ_TIMEOUT_SECONDS,
) -> dict[str, Any] | None:
    """``WindowRead``: the newest ``limit`` stored rows before ``before`` (None: the tail), oldest first.

    Reads only the chunks that hold them (an index walk back from ``before``).
    None when no stored session is served under this id to this owner.
    """

    if not 1 <= limit <= MAX_WINDOW_ROWS:
        raise ValueError(f"limit must be 1-{MAX_WINDOW_ROWS}")
    catalogd = catalogd or workspace._catalogd_or_unavailable()
    if catalogd is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable.")
    objects = objects or default_chunk_objects()
    index = await _indexed(
        session_id,
        owner_id=owner_id,
        catalogd=catalogd,
        objects=objects,
        materialize=materialize,
        timeout=timeout,
        before=before,
        min_rows=limit + 1,
        since=None,
        max_chunks=MAX_TRANSCRIPT_CHUNK_WINDOW,
    )
    if index is None:
        return None
    rows = await _rows(objects, session_id, index["chunks"])
    if before is not None:
        rows = [row for row in rows if row.place < before]
    has_older = len(rows) > limit or index.get("more") is True
    generation_id = index.get("render_generation")
    return {
        "revision": int(index["revision"]),
        "rows": [
            served_row(row, session_id=session_id, owner_id=owner_id, generation_id=generation_id, detail=detail) for row in rows[-limit:]
        ],
        "has_older": has_older,
    }


async def read_changes(
    session_id: UUID,
    *,
    owner_id: int,
    since: int,
    detail: str = DETAIL_FULL,
    catalogd: Any = None,
    objects: ChunkObjects | None = None,
    materialize: Materializer = materialize_session,
    timeout: float = MATERIALIZE_ON_READ_TIMEOUT_SECONDS,
) -> dict[str, Any] | None:
    """``ChangeSet`` from ``since`` to now: every stored row version above it, or ``reset``.

    ``base_revision`` is ``since``. A ``since`` above the session's revision
    is not a point in this session's history (another host, or a replica
    from before a rebuild of the index) and is answered ``reset``.
    """

    if since < 0:
        raise ValueError("since must be >= 0")
    catalogd = catalogd or workspace._catalogd_or_unavailable()
    if catalogd is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable.")
    objects = objects or default_chunk_objects()
    index = await _indexed(
        session_id,
        owner_id=owner_id,
        catalogd=catalogd,
        objects=objects,
        materialize=materialize,
        timeout=timeout,
        before=None,
        min_rows=0,
        since=since,
        max_chunks=CHANGES_MAX_CHUNKS,
    )
    if index is None:
        return None
    revision = int(index["revision"])

    def reset() -> dict[str, Any]:
        return {"base_revision": since, "revision": revision, "rows": [], "reset": True}

    if since > revision or index.get("more") is True:
        return reset()
    generation_id = index.get("render_generation")
    chunks = index["chunks"]

    def load() -> list[dict[str, Any]] | None:
        rows: list[StoredRow] = []
        estimate = 0.0
        for chunk in chunks:
            changed = [row for row in objects.get(str(session_id), chunk).rows if int(row.version or 0) > since]
            rows.extend(changed)
            estimate += int(chunk.get("uncompressed_size") or 0) * len(changed) / max(1, int(chunk.get("row_count") or 0))
        if len(rows) > CHANGES_MAX_ROWS or estimate > CHANGES_MAX_BYTES:
            return None
        rows.sort(key=lambda row: row.place)
        return [served_row(row, session_id=session_id, owner_id=owner_id, generation_id=generation_id, detail=detail) for row in rows]

    served = await asyncio.to_thread(load) if chunks else []
    if served is None:
        return reset()
    return {"base_revision": since, "revision": revision, "rows": served, "reset": False}


async def answer(read: Awaitable[dict[str, Any] | None], session_id: UUID) -> JSONResponse:
    """A read as an HTTP answer: 404 when not served, 503 with Retry-After while it is being materialized.

    The rows go out as built: they are dicts already in the wire shape, and
    validating a thousand bodies against the response model would cost more
    than the read.
    """

    try:
        result = await read
    except ChunkUnreadable as exc:
        # A lost chunk object: a whole-session run rebuilds the session's chunks.
        from zerg.services.transcript_materializer import enqueue_transcript

        logger.warning("transcript read: %s; asking for a rebuild", exc)
        enqueue_transcript(session_id, None)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="This session's transcript is being prepared; retry shortly.",
            headers={"Retry-After": str(MATERIALIZE_RETRY_AFTER_SECONDS)},
        ) from exc
    except TranscriptNotReady as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="This session's transcript is being prepared; retry shortly.",
            headers={"Retry-After": str(MATERIALIZE_RETRY_AFTER_SECONDS)},
        ) from exc
    if result is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Session {session_id} not found")
    return JSONResponse(result, headers={"Cache-Control": "no-store"})


async def materialized_revision(session_id: UUID, *, owner_id: int, catalogd: Any = None) -> int | None:
    """The session's stored revision (0: nothing stored yet), or None when it cannot be read."""

    try:
        catalogd = catalogd or workspace._catalogd_or_unavailable()
        if catalogd is None:
            return None
        index = await _select(catalogd, session_id, before=None, min_rows=0, since=None, max_chunks=1)
    except Exception:  # noqa: BLE001 - a hint on the connected frame, never a reason to refuse the stream
        logger.info("transcript read: no materialized revision for the stream session_id=%s", session_id, exc_info=True)
        return None
    return int(index["revision"]) if _owned(index, owner_id) else None


__all__ = [
    "CHANGES_MAX_BYTES",
    "CHANGES_MAX_CHUNKS",
    "CHANGES_MAX_ROWS",
    "MATERIALIZE_ON_READ_TIMEOUT_SECONDS",
    "MATERIALIZE_RETRY_AFTER_SECONDS",
    "MAX_WINDOW_ROWS",
    "TranscriptChangesResponse",
    "TranscriptNotReady",
    "TranscriptRow",
    "TranscriptWindowResponse",
    "answer",
    "decode_place",
    "encode_place",
    "materialized_revision",
    "read_changes",
    "read_window",
    "served_row",
    "sign_event",
]
