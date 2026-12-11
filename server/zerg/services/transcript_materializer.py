"""The materializer queue: every transcript writer enqueues, one in-process worker materializes.

Control-plane spec ``transcript-replica.md``, contract 3 and 5. A writer that
changed what a session's transcript shows calls ``enqueue_transcript(session,
from_place)``. Enqueues coalesce per session, keeping the earliest place, so a
burst of commits is one run; a session runs at most once at a time
(single-flight), and a bounded number of sessions run at once. Each run is
``materialize_session``; a live run that changed rows publishes a
``transcript_changes`` notice on the session's pubsub topic (its revisions,
never its rows: the topic's replay buffer keeps its last messages for as long
as the process runs, so a client reads the rows from ``/transcript/changes``).
A backfill run publishes nothing. A failed run is logged and retried with
backoff; the worker itself never stops on a run's exception.

Hook sites go through ``enqueue_transcripts``, which computes their (session,
from place) pairs inside a guard: a hook can never fail the write it follows.
``LONGHOUSE_TRANSCRIPT_MATERIALIZER_DISABLED`` turns the whole thing off (no
queue, so every hook returns before computing anything);
``LONGHOUSE_TRANSCRIPT_BACKFILL`` turns the backfill on (off by default).

A from place is an order string (``zerg.storage_v2.materialized_transcript``):
``place_of_key`` for a render order key, ``place_at`` for a time, ``CURRENT_TURN``
for a writer that knows neither, and None for the whole session.
"""

from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Awaitable
from collections.abc import Callable
from collections.abc import Iterable
from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import UUID

from zerg.storage_v2.materialized_transcript import CURRENT_TURN
from zerg.storage_v2.materialized_transcript import encode_order
from zerg.storage_v2.materialized_transcript import time_order

logger = logging.getLogger(__name__)

TRANSCRIPT_CHANGES_KIND = "transcript_changes"
# Sessions materialized at once. A run projects a suffix through the render
# worker pool the reads use; two keep a burst across sessions moving without
# taking the pool from readers.
DEFAULT_CONCURRENCY = 2
RETRY_BASE_SECONDS = 1.0
RETRY_MAX_SECONDS = 300.0
# After this many failures in a row a session is dropped (logged); its next
# write enqueues it again.
MAX_FAILURES = 8

Materialize = Callable[[UUID, str | None], Awaitable[dict[str, Any] | None]]
Publish = Callable[[dict[str, Any]], None]


# ---------------------------------------------------------------- from places


def place_of_key(key: Sequence[Any] | str | None) -> str | None:
    """The from place of a render order key (a 7-tuple, or its JSON as manifests carry it); None when absent or invalid."""

    if key is None:
        return None
    try:
        decoded = json.loads(key) if isinstance(key, str) else key
        if not isinstance(decoded, list | tuple) or len(decoded) != 7:
            return None
        return encode_order(decoded)
    except (TypeError, ValueError):
        return None


def place_at(when: datetime | str | None) -> str:
    """The from place of a time (just before every row at it); ``CURRENT_TURN`` when the time is unknown."""

    if isinstance(when, str):
        try:
            when = datetime.fromisoformat(when.replace("Z", "+00:00"))
        except ValueError:
            return CURRENT_TURN
    if not isinstance(when, datetime):
        return CURRENT_TURN
    if when.tzinfo is None:
        when = when.replace(tzinfo=UTC)
    delta = when - datetime(1970, 1, 1, tzinfo=UTC)
    return time_order((delta.days * 86_400 + delta.seconds) * 1_000_000 + delta.microseconds)


def earliest_place(places: Sequence[str | None]) -> str | None:
    """The earliest of some from places (None, the session start, is earliest)."""

    if not places or any(place is None for place in places):
        return None
    return min(place for place in places if place is not None)


# Commits that can move rows anywhere in the session: materialize all of it.
_WHOLE_SESSION_COMMITS = frozenset({"new_transcript", "new_generation", "source_replaced"})


def ingest_from_place(
    committed: dict[str, Any], render_manifest: dict[str, Any] | None, provider_facts: Sequence[dict[str, Any]] | None
) -> str | None:
    """Where an ingest commit can first change the transcript.

    Its render's first row, or the earliest of its provider facts (a turn end,
    an API error, a background task notice, placed by time); the whole
    session when the commit started the transcript, replaced the generation
    or replaced a source (``render_append`` of ``storage.raw_object.commit.v2``).
    """

    append = committed.get("render_append")
    if isinstance(append, str) and append in _WHOLE_SESSION_COMMITS:
        return None
    places: list[str | None] = []
    if render_manifest is not None:
        places.append(place_of_key(render_manifest.get("first_order_key")) or CURRENT_TURN)
    places.extend(place_at(fact.get("at")) for fact in provider_facts or () if isinstance(fact, dict))
    return earliest_place(places) if places else CURRENT_TURN


def _earlier(held: str | None, new: str | None) -> str | None:
    return None if held is None or new is None else min(held, new)


# ---------------------------------------------------------------- the published frame


def transcript_changes_payload(result: dict[str, Any]) -> dict[str, Any]:
    """The pubsub notice of one run: ``{kind, session_id, base_revision, revision, reset}``, no rows.

    The session topic's replay buffer keeps its last messages for the life of
    the process, so the notice is a few fields whatever the run wrote; a
    client holding ``base_revision`` reads the rows from
    ``/transcript/changes?since=`` (contract 6), any other one from its own
    revision.
    """

    return {
        "kind": TRANSCRIPT_CHANGES_KIND,
        "session_id": str(result["session_id"]),
        "base_revision": int(result["base_revision"]),
        "revision": int(result["revision"]),
        "reset": result.get("reset") is True,
    }


def publish_transcript_changes(result: dict[str, Any]) -> None:
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import topic_session

    payload = transcript_changes_payload(result)
    get_pubsub().publish(topic_session(payload["session_id"]), payload)


async def _materialize(session_id: UUID, from_place: str | None) -> dict[str, Any] | None:
    from zerg.services.materialized_transcript import materialize_session

    return await materialize_session(session_id, from_place)


# ---------------------------------------------------------------- the queue


class TranscriptMaterializer:
    """Coalescing, single-flight-per-session materialization with bounded concurrency."""

    def __init__(
        self,
        *,
        materialize: Materialize = _materialize,
        publish: Publish = publish_transcript_changes,
        concurrency: int = DEFAULT_CONCURRENCY,
        retry_base_seconds: float = RETRY_BASE_SECONDS,
        retry_max_seconds: float = RETRY_MAX_SECONDS,
        max_failures: int = MAX_FAILURES,
    ) -> None:
        self._materialize = materialize
        self._publish = publish
        self.concurrency = max(1, concurrency)
        self.retry_base_seconds = retry_base_seconds
        self.retry_max_seconds = retry_max_seconds
        self.max_failures = max_failures
        self._pending: dict[str, str | None] = {}
        # Pending sessions only a backfill asked for: their runs publish nothing.
        self._quiet: set[str] = set()
        # Sessions whose last run failed or stored nothing (the projection
        # serves no rows), with how many times in a row: the backfill passes
        # them over (``backfill_transcripts``); a live enqueue still runs them.
        self.unproductive: dict[str, int] = {}
        self._ready_at: dict[str, float] = {}
        self._failures: dict[str, int] = {}
        self._running: dict[str, asyncio.Task[None]] = {}
        self._wake = asyncio.Event()
        self._idle = asyncio.Event()
        self._idle.set()
        # Set whenever a run ends (``settled``).
        self._finished = asyncio.Event()
        self._task: asyncio.Task[None] | None = None
        self.runs = 0
        self.published = 0

    # ---- writers

    def enqueue(self, session_id: UUID | str, from_place: str | None = None, *, quiet: bool = False) -> None:
        """Ask for ``session_id`` to be materialized from ``from_place`` (None: the whole session). Never blocks or raises.

        ``quiet`` (the backfill) publishes nothing for the run; a live enqueue
        of the same session before it runs makes it a live run again.
        """

        try:
            key = str(UUID(str(session_id)))
        except ValueError:
            logger.warning("transcript materializer: ignoring an enqueue for a session id that is not a UUID: %r", session_id)
            return
        if key in self._pending:
            self._pending[key] = _earlier(self._pending[key], from_place)
            if not quiet:
                self._quiet.discard(key)
        else:
            self._pending[key] = from_place
            if quiet:
                self._quiet.add(key)
            else:
                self._quiet.discard(key)
        self._idle.clear()
        self._wake.set()

    def pending(self) -> dict[str, str | None]:
        return dict(self._pending)

    def busy(self, session_id: UUID | str) -> bool:
        """Whether a session is waiting or running."""

        key = str(session_id)
        return key in self._pending or key in self._running

    async def settled(self, session_ids: Sequence[UUID | str], *, timeout: float) -> bool:
        """Wait until none of these sessions is waiting or running; False on timeout."""

        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while any(self.busy(session_id) for session_id in session_ids):
            remaining = deadline - loop.time()
            if remaining <= 0:
                return False
            self._finished.clear()
            if not any(self.busy(session_id) for session_id in session_ids):
                break
            try:
                await asyncio.wait_for(self._finished.wait(), remaining)
            except TimeoutError:
                return False
        return True

    # ---- lifecycle

    def start(self) -> None:
        if self._task is None or self._task.done():
            self._task = asyncio.create_task(self._loop(), name="transcript-materializer")

    async def stop(self) -> None:
        tasks = [task for task in (self._task, *self._running.values()) if task is not None]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        self._task = None
        self._running.clear()

    async def drain(self, timeout: float = 10.0) -> None:
        """Wait until nothing is pending or running (a test and backfill helper)."""

        await asyncio.wait_for(self._idle.wait(), timeout)

    # ---- the worker

    async def _loop(self) -> None:
        loop = asyncio.get_running_loop()
        while True:
            self._wake.clear()
            now = loop.time()
            for key in list(self._pending):
                if len(self._running) >= self.concurrency:
                    break
                if key in self._running or self._ready_at.get(key, 0.0) > now:
                    continue
                place = self._pending.pop(key)
                quiet = key in self._quiet
                self._quiet.discard(key)
                self._running[key] = asyncio.create_task(self._run(key, place, quiet), name=f"transcript-materialize:{key}")
            if not self._pending and not self._running:
                self._idle.set()
            waits = [self._ready_at[key] - now for key in self._pending if key not in self._running and key in self._ready_at]
            timeout = max(0.0, min(waits)) if waits and len(self._running) < self.concurrency else None
            try:
                await asyncio.wait_for(self._wake.wait(), timeout)
            except TimeoutError:
                pass

    async def _run(self, key: str, place: str | None, quiet: bool = False) -> None:
        loop = asyncio.get_running_loop()
        try:
            self.runs += 1
            result = await self._materialize(UUID(key), place)
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - one session's failure must not stop the queue
            self.unproductive[key] = self.unproductive.get(key, 0) + 1
            failures = self._failures.get(key, 0) + 1
            if failures > self.max_failures:
                self._failures.pop(key, None)
                self._ready_at.pop(key, None)
                logger.error("transcript materializer: giving up on session_id=%s after %s failures: %s", key, failures - 1, exc)
            else:
                self._failures[key] = failures
                delay = min(self.retry_max_seconds, self.retry_base_seconds * 2 ** (failures - 1))
                self._ready_at[key] = loop.time() + delay
                if key in self._pending:
                    self._pending[key] = _earlier(self._pending[key], place)
                else:
                    self._pending[key] = place
                    if quiet:
                        self._quiet.add(key)
                logger.warning(
                    "transcript materializer: session_id=%s failed (%s in a row), retrying in %.1fs: %s",
                    key,
                    failures,
                    delay,
                    exc,
                    exc_info=failures == 1,
                )
        else:
            self._failures.pop(key, None)
            self._ready_at.pop(key, None)
            if result is None or int(result.get("revision") or 0) == 0:
                # Nothing is stored for it: the projection serves no rows (or no session).
                self.unproductive[key] = self.unproductive.get(key, 0) + 1
            else:
                self.unproductive.pop(key, None)
            if not quiet and result is not None and (result.get("rows") or result.get("reset") is True):
                try:
                    self._publish(result)
                    self.published += 1
                except Exception:  # noqa: BLE001 - the rows are stored; a reader catches up through /changes
                    logger.exception("transcript materializer: publishing the change set failed session_id=%s", key)
        finally:
            self._running.pop(key, None)
            self._finished.set()
            self._wake.set()


# ---------------------------------------------------------------- backfill

# Sessions handed to the queue at a time, and the pause after each batch: the
# backfill holds at most this many of the queue's slots' worth of work, so a
# live commit waits behind at most one batch's runs.
BACKFILL_BATCH = 4
BACKFILL_PAUSE_SECONDS = 1.0
BACKFILL_BATCH_TIMEOUT_SECONDS = 1_800.0
# A full pass runs after a start (once the warm-up is over) and again daily,
# for sessions that failed or gained a render since.
BACKFILL_START_DELAY_SECONDS = 10 * 60
BACKFILL_INTERVAL_SECONDS = 24 * 3_600


async def backfill_transcripts(
    catalog: Any,
    queue: TranscriptMaterializer,
    *,
    batch: int = BACKFILL_BATCH,
    pause_seconds: float = BACKFILL_PAUSE_SECONDS,
    batch_timeout_seconds: float = BACKFILL_BATCH_TIMEOUT_SECONDS,
    max_sessions: int | None = None,
) -> dict[str, int]:
    """Materialize every session with a served render and no chunks, most recently active first.

    Walks ``storage.session.transcript_chunks.unmaterialized.v2`` page by
    page, hands ``batch`` sessions at a time to the queue from the session
    start (quiet: a backfill run publishes nothing), and waits for them
    before the next batch (throttled by the queue's concurrency and
    ``pause_seconds``). Resumable by construction: a materialized session
    leaves the list, so a pass after a restart starts with what is left. A
    session whose last run in this process failed or stored nothing
    (``queue.unproductive``) stays on the list but is passed over, so a daily
    pass does not redo it; its next live write runs it again.
    """

    totals = {"sessions": 0, "batches": 0, "skipped": 0}
    before: list[str] | None = None
    while True:
        page = await catalog.call("storage.session.transcript_chunks.unmaterialized.v2", {"before": before, "limit": batch})
        listed = [str(item["session_id"]) for item in page.get("sessions") or ()]
        sessions = [session_id for session_id in listed if session_id not in queue.unproductive]
        totals["skipped"] += len(listed) - len(sessions)
        if max_sessions is not None:
            sessions = sessions[: max(0, max_sessions - totals["sessions"])]
        if sessions:
            for session_id in sessions:
                queue.enqueue(session_id, None, quiet=True)
            await queue.settled(sessions, timeout=batch_timeout_seconds)
            totals["sessions"] += len(sessions)
            totals["batches"] += 1
        before = page.get("next")
        if not listed or before is None or (max_sessions is not None and totals["sessions"] >= max_sessions):
            break
        if sessions:
            await asyncio.sleep(pause_seconds)
    return totals


async def run_transcript_backfill_loop() -> None:
    """Backfill materialized transcripts after a start and daily, in the background (contract 3's first materialization)."""

    from zerg.services.catalogd_supervisor import get_catalogd_projector_client

    await asyncio.sleep(BACKFILL_START_DELAY_SECONDS)
    while True:
        try:
            catalog = get_catalogd_projector_client()
            if catalog is not None and _queue is not None:
                totals = await backfill_transcripts(catalog, _queue)
                logger.info(
                    "transcript backfill pass sessions=%d batches=%d skipped=%d", totals["sessions"], totals["batches"], totals["skipped"]
                )
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("transcript backfill pass failed")
        await asyncio.sleep(BACKFILL_INTERVAL_SECONDS)


# ---------------------------------------------------------------- the process's queue

_queue: TranscriptMaterializer | None = None
_backfill: asyncio.Task[None] | None = None


def get_transcript_materializer() -> TranscriptMaterializer | None:
    return _queue


def enqueue_transcript(session_id: UUID | str | None, from_place: str | None = None) -> None:
    """Enqueue a session on this process's materializer; a no-op when it is not running (disabled, CLI, most tests). Never raises."""

    if _queue is None or session_id is None or session_id == "":
        return
    try:
        _queue.enqueue(session_id, from_place)
    except Exception:  # noqa: BLE001 - a hook never fails the write it follows
        logger.exception("transcript materializer: enqueue failed session_id=%s", session_id)


Places = Iterable[tuple[UUID | str | None, str | None]]


def enqueue_transcripts(compute: Callable[[], Places], *, hook: str) -> None:
    """Every hook site's entry: enqueue the ``(session, from place)`` pairs ``compute()`` yields. Never raises.

    ``compute`` runs inside the guard, so an argument a hook works out from
    the write it follows (a ``min`` over times, a render manifest's first
    key) cannot fail that write; it is logged under ``hook`` and dropped (the
    session's next write, or a reader, materializes it). With the queue off
    (the kill switch, a CLI) ``compute`` is not even called.
    """

    if _queue is None:
        return
    try:
        pairs = list(compute())
    except Exception:  # noqa: BLE001 - a hook never fails the write it follows
        logger.exception("transcript materializer: hook %s could not compute its sessions; skipped", hook)
        return
    for session_id, from_place in pairs:
        enqueue_transcript(session_id, from_place)


def start_transcript_materializer(*, backfill: bool | None = None) -> bool:
    """Start this process's queue, and the backfill when ``backfill`` (default: the setting) says so; False when disabled."""

    from zerg.config import get_settings_unchecked

    global _queue, _backfill
    settings = get_settings_unchecked()
    if settings.transcript_materializer_disabled:
        logger.warning("transcript materializer disabled (LONGHOUSE_TRANSCRIPT_MATERIALIZER_DISABLED); hooks are no-ops")
        return False
    if backfill is None:
        backfill = settings.transcript_backfill_enabled
    if _queue is None:
        _queue = TranscriptMaterializer()
    _queue.start()
    if backfill and (_backfill is None or _backfill.done()):
        _backfill = asyncio.create_task(run_transcript_backfill_loop(), name="transcript-backfill")
    return True


async def stop_transcript_materializer() -> None:
    global _queue, _backfill
    if _backfill is not None:
        _backfill.cancel()
        await asyncio.gather(_backfill, return_exceptions=True)
    _backfill = None
    if _queue is not None:
        await _queue.stop()
    _queue = None


__all__ = [
    "CURRENT_TURN",
    "TRANSCRIPT_CHANGES_KIND",
    "TranscriptMaterializer",
    "backfill_transcripts",
    "earliest_place",
    "enqueue_transcript",
    "enqueue_transcripts",
    "get_transcript_materializer",
    "ingest_from_place",
    "place_at",
    "place_of_key",
    "publish_transcript_changes",
    "run_transcript_backfill_loop",
    "start_transcript_materializer",
    "stop_transcript_materializer",
    "transcript_changes_payload",
]
