"""Per-topic pubsub for session-scoped realtime fanout.

Replaces the global-wake pattern (`WriteSerializer._notify_change` waking
every SSE subscriber on every write). Each SSE stream subscribes to one
or more topics and only wakes when a relevant event was published.

Topics:
- ``session:{session_id}`` — per-session events (ingest, runtime, actions)
- ``timeline`` — any event relevant to the timeline list
- ``session_thread:{thread_root_session_id}`` — (reserved, future use)

Payloads are small JSON-serializable dicts. SSE loops translate them to
frame-specific shapes. Bounded queues drop-oldest to keep a slow subscriber
from blocking publishers. A drop is never silent: it counts in
``pubsub_overflow_total{topic}`` and raises the subscription's overflow flag,
which the consumer takes (``take_overflow``) and answers by reading the full
state again (list streams) or by ending the response so the client resumes
from its Last-Event-ID (workspace streams).

Every message carries ``published_at`` (monotonic) and ``published_at_ms``
(wall clock), so a stream can time publish -> SSE write
(``stream_push_seconds``).

This is a process-local pubsub. Multi-worker deployments need a cross-worker
fan-out path (Redis, Postgres LISTEN, etc.) before this helps at scale;
today's Longhouse runtime is single-worker so that's fine.
"""

from __future__ import annotations

import asyncio
import logging
import time
import uuid
from collections import OrderedDict
from collections import defaultdict
from collections import deque
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timezone
from typing import Any

from zerg.metrics import pubsub_overflow_total

logger = logging.getLogger(__name__)


@dataclass
class PubsubMessage:
    """Lightweight envelope. `seq` is a per-topic monotonic cursor usable for Last-Event-ID.

    ``published_at`` is ``time.monotonic()`` at publish (0.0 when unknown, as
    in hand-built test messages); ``published_at_ms`` is the wall clock.
    """

    seq: int
    topic: str
    payload: dict[str, Any]
    published_at: float = 0.0
    published_at_ms: int = 0


@dataclass(frozen=True)
class ReplayGap:
    """Replay cursor cannot be satisfied from the process-local topic buffer."""

    requested_seq: int
    earliest_seq: int | None
    latest_seq: int
    reason: str
    stream_epoch: str = ""


class _Subscriber:
    __slots__ = ("drops", "overflowed", "queue")

    def __init__(self, maxsize: int) -> None:
        self.queue: asyncio.Queue[PubsubMessage] = asyncio.Queue(maxsize=maxsize)
        self.drops: int = 0
        # Set when a message for this subscriber was lost; cleared by take_overflow().
        self.overflowed: bool = False


def _topic_kind(topic: str) -> str:
    """Bounded metric label: ``session:<id>`` -> ``session``."""
    return topic.split(":", 1)[0]


def _count_overflow(topic: str, sub: _Subscriber) -> None:
    sub.drops += 1
    sub.overflowed = True
    pubsub_overflow_total.labels(topic=_topic_kind(topic)).inc()


@dataclass
class _TopicState:
    subscribers: set[_Subscriber] = field(default_factory=set)
    buffer: deque[PubsubMessage] = field(default_factory=lambda: deque(maxlen=1000))
    next_seq: int = 1


# A page that attaches mid-turn is shown the turn so far (see LiveTurns): at most
# this many items per session, for this many sessions, no older than this.
LIVE_TURN_MAX_ITEMS = 128
LIVE_TURN_MAX_SESSIONS = 1024
LIVE_TURN_MAX_AGE_SECONDS = 2 * 60 * 60
# A cumulative text whose start no longer matches is the next block. Past the
# stream's live-text cap only the tail is kept, so a long text is matched by it.
_SAME_START_CHARS = 64
_LONG_TEXT_CHARS = 1_000


def continues_text(held: str, text: str) -> bool:
    """Whether cumulative ``text`` is more of ``held`` rather than the next block."""

    held, text = held.strip(), text.strip()
    if not held:
        return True
    if text.startswith(held[:_SAME_START_CHARS]):
        return True
    return len(held) >= _LONG_TEXT_CHARS and held[-200:] in text


class LiveTurns:
    """The newest live preview of every item each session showed lately.

    Live previews are fanned out and forgotten: a page that opens a session in
    the middle of a turn whose provider saves nothing until the turn ends (OMP
    over Cursor) saw none of the turn's thoughts and calls. This keeps the
    newest frame of each item (each reply and thinking block, each call by its
    id) so a fresh stream attachment can replay them. The page drops each one
    once its saved row is drawn, so items of a finished turn cost nothing.
    """

    def __init__(self) -> None:
        self._sessions: OrderedDict[str, OrderedDict[str, dict[str, Any]]] = OrderedDict()
        self._current: dict[str, dict[str, str]] = {}
        self._blocks = 0

    def remember(self, session_id: str, preview: dict[str, Any]) -> None:
        if not str(preview.get("text") or "").strip() or preview.get("is_stale"):
            return
        kind = str(preview.get("kind") or ("tool" if preview.get("tool_name") else "reply"))
        items = self._sessions.setdefault(session_id, OrderedDict())
        self._sessions.move_to_end(session_id)
        if kind in {"reply", "thinking"}:
            current = self._current.setdefault(session_id, {})
            key = current.get(kind)
            if key is None or key not in items or not continues_text(str(items[key].get("text") or ""), str(preview.get("text") or "")):
                self._blocks += 1
                key = f"{kind}#{self._blocks}"
                current[kind] = key
        else:
            key = f"call:{preview.get('tool_call_id') or preview.get('event_id')}"
        held = items.get(key, {})
        # Newest frame, keeping what it leaves out (a call's end carries no
        # arguments) and the item's first identity and time, as the page does.
        items[key] = {**held, **{k: v for k, v in preview.items() if v is not None}}
        for field_name in ("event_id", "timestamp"):
            if field_name in held:
                items[key][field_name] = held[field_name]
        while len(items) > LIVE_TURN_MAX_ITEMS:
            items.popitem(last=False)
        while len(self._sessions) > LIVE_TURN_MAX_SESSIONS:
            forgotten, _items = self._sessions.popitem(last=False)
            self._current.pop(forgotten, None)

    def replay(self, session_id: str, *, now: datetime | None = None) -> list[dict[str, Any]]:
        """The session's items in the order they first appeared, newest frame of each."""

        cutoff = (now or datetime.now(timezone.utc)).timestamp() - LIVE_TURN_MAX_AGE_SECONDS
        out = []
        for item in (self._sessions.get(session_id) or {}).values():
            try:
                at = datetime.fromisoformat(str(item.get("timestamp") or "").replace("Z", "+00:00")).timestamp()
            except ValueError:
                continue
            if at >= cutoff:
                out.append(dict(item))
        return out


class SessionPubsub:
    """Process-local topic pubsub with per-topic replay buffer.

    Thread-unsafe; intended for use from the asyncio event loop. All
    subscribe/publish/unsubscribe calls must be made from the same loop.
    """

    def __init__(self, *, subscriber_queue_size: int = 256, buffer_size: int = 1000) -> None:
        self.stream_epoch = uuid.uuid4().hex
        # Newest live transcript preview fanned out per session, so a resent
        # machine batch is not shown twice. It belongs to the bus because it
        # summarises what this bus's subscribers were shown: a new bus has new
        # subscribers and a new stream_epoch, and starts with no head.
        self.preview_heads: OrderedDict[str, Any] = OrderedDict()
        self.live_turns = LiveTurns()
        self._topics: dict[str, _TopicState] = defaultdict(_TopicState)
        self._subscriber_queue_size = subscriber_queue_size
        self._buffer_size = buffer_size

    # ------------------------------------------------------------------ publish
    def publish(self, topic: str, payload: dict[str, Any]) -> int:
        """Publish a message to a topic. Returns the assigned seq."""
        state = self._topics[topic]
        if state.buffer.maxlen != self._buffer_size:
            # First-touch sizing for defaultdict-created states.
            state.buffer = deque(state.buffer, maxlen=self._buffer_size)
        msg = PubsubMessage(
            seq=state.next_seq,
            topic=topic,
            payload=payload,
            published_at=time.monotonic(),
            published_at_ms=int(time.time() * 1000),
        )
        state.next_seq += 1
        state.buffer.append(msg)

        for sub in list(state.subscribers):
            try:
                sub.queue.put_nowait(msg)
            except asyncio.QueueFull:
                # Drop-oldest: remove one and enqueue the new message. Either
                # way one message is lost to this subscriber.
                try:
                    sub.queue.get_nowait()
                    sub.queue.put_nowait(msg)
                except (asyncio.QueueEmpty, asyncio.QueueFull):
                    pass
                _count_overflow(topic, sub)
        return msg.seq

    # ---------------------------------------------------------------- subscribe
    def subscribe(self, topic: str, *, since_seq: int | None = None) -> "_Subscription":
        """Subscribe to a topic. If since_seq is provided, queue buffered replay first."""
        state = self._topics[topic]
        sub = _Subscriber(self._subscriber_queue_size)

        if since_seq is not None:
            for msg in state.buffer:
                if msg.seq > since_seq:
                    try:
                        sub.queue.put_nowait(msg)
                    except asyncio.QueueFull:
                        # Replay does not fit: the rest of it is lost, which
                        # the consumer learns through the overflow flag.
                        _count_overflow(topic, sub)
                        break

        state.subscribers.add(sub)
        return _Subscription(self, topic, sub)

    def replay_gap(
        self,
        topic: str,
        *,
        since_seq: int | None,
        stream_epoch: str | None = None,
    ) -> ReplayGap | None:
        """Return gap metadata when a process-local cursor is not comparable."""
        if since_seq is None or since_seq <= 0:
            return None
        if stream_epoch != self.stream_epoch:
            return ReplayGap(
                requested_seq=since_seq,
                earliest_seq=None,
                latest_seq=self.peek_latest_seq(topic),
                reason="stream_epoch_changed" if stream_epoch else "stream_epoch_unconfirmed",
                stream_epoch=self.stream_epoch,
            )
        state = self._topics[topic]
        latest_seq = state.buffer[-1].seq if state.buffer else max(0, state.next_seq - 1)
        if not state.buffer:
            return ReplayGap(
                requested_seq=since_seq,
                earliest_seq=None,
                latest_seq=latest_seq,
                reason="buffer_unavailable",
                stream_epoch=self.stream_epoch,
            )
        earliest_seq = state.buffer[0].seq
        if since_seq < earliest_seq - 1:
            return ReplayGap(
                requested_seq=since_seq,
                earliest_seq=earliest_seq,
                latest_seq=latest_seq,
                reason="cursor_too_old",
                stream_epoch=self.stream_epoch,
            )
        if since_seq > latest_seq:
            return ReplayGap(
                requested_seq=since_seq,
                earliest_seq=earliest_seq,
                latest_seq=latest_seq,
                reason="cursor_ahead",
                stream_epoch=self.stream_epoch,
            )
        if latest_seq - since_seq > self._subscriber_queue_size:
            # The buffer still holds the cursor, but the replay would not fit
            # in a subscriber queue: the subscription would start overflowed.
            # A workspace stream ended its response on that, the client resumed
            # from the same cursor, and the loop repeated (dogfood 2026-11-29:
            # 61 responses in 90 s, each about 250 ms, no frame delivered).
            return ReplayGap(
                requested_seq=since_seq,
                earliest_seq=earliest_seq,
                latest_seq=latest_seq,
                reason="replay_exceeds_queue",
                stream_epoch=self.stream_epoch,
            )
        return None

    # -------------------------------------------------------------------- peek
    def peek_latest_seq(self, topic: str) -> int:
        """Return the most recent seq for a topic (0 if no messages yet)."""
        state = self._topics.get(topic)
        if not state or not state.buffer:
            return 0
        return state.buffer[-1].seq

    def _unsubscribe(self, topic: str, sub: _Subscriber) -> None:
        state = self._topics.get(topic)
        if state is None:
            return
        state.subscribers.discard(sub)


class _Subscription:
    """RAII-style subscription handle. Use `async for msg in sub:` or explicit next_message()."""

    def __init__(self, bus: SessionPubsub, topic: str, sub: _Subscriber) -> None:
        self._bus = bus
        self._topic = topic
        self._sub = sub
        self._closed = False

    @property
    def drops(self) -> int:
        return self._sub.drops

    def take_overflow(self) -> bool:
        """True once after any message for this subscription was dropped.

        The queue holds invalidations, so a lost one means the consumer's view
        may be stale in a way no later message repairs. Taking the flag clears
        it; the consumer then re-reads everything (or ends the stream).
        """
        overflowed = self._sub.overflowed
        self._sub.overflowed = False
        return overflowed

    async def next_message(self, timeout: float | None = None) -> PubsubMessage | None:
        """Wait for the next message. Returns None on timeout."""
        if self._closed:
            return None
        try:
            if timeout is None:
                return await self._sub.queue.get()
            return await asyncio.wait_for(self._sub.queue.get(), timeout=timeout)
        except TimeoutError:
            return None

    def drain_nowait_messages(self) -> list[PubsubMessage]:
        """Remove and return all queued messages in publication order."""
        if self._closed:
            return []
        drained: list[PubsubMessage] = []
        while True:
            try:
                drained.append(self._sub.queue.get_nowait())
            except asyncio.QueueEmpty:
                return drained

    def drain_nowait(self) -> int:
        """Discard queued wake messages and return how many were removed.

        Topic messages are invalidations, not a delta log. Consumers that
        rebuild a durable snapshot can coalesce a burst of wakes into one
        read, avoiding one full rescan per queued message.
        """
        return len(self.drain_nowait_messages())

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._bus._unsubscribe(self._topic, self._sub)

    def __aenter__(self):  # type: ignore[override]
        raise NotImplementedError("Use `with bus.subscribe(...) as sub` sync-style")

    def __enter__(self) -> "_Subscription":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()


# -----------------------------------------------------------------------------
# Process-wide singleton
# -----------------------------------------------------------------------------

_bus: SessionPubsub | None = None


def get_pubsub() -> SessionPubsub:
    global _bus
    if _bus is None:
        _bus = SessionPubsub()
    return _bus


def reset_pubsub_for_test() -> None:
    global _bus
    _bus = None


def topic_session(session_id: str) -> str:
    return f"session:{session_id}"


TOPIC_TIMELINE = "timeline"
TOPIC_HOST_LIFECYCLE = "host_lifecycle"


def publish_session_runtime_update(
    *,
    session_id: str,
    provider: str | None,
    source: str | None,
    catalog_commit_seq: str | int | None = None,
    canary_seq: int | None = None,
    canary_emitted_at_ms: int | None = None,
) -> None:
    """Wake session and timeline subscribers after persisted runtime state changes.

    The optional canary coordinates preserve the producer sequence separately
    from this bus's transport sequence.
    """
    payload = {
        "kind": "runtime",
        "session_id": session_id,
        "provider": provider,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    if type(canary_seq) is int and canary_seq >= 0 and type(canary_emitted_at_ms) is int and canary_emitted_at_ms > 0:
        payload["canary_seq"] = canary_seq
        payload["canary_emitted_at_ms"] = canary_emitted_at_ms
    if catalog_commit_seq is not None:
        payload["catalog_commit_seq"] = int(catalog_commit_seq)
    bus = get_pubsub()
    bus.publish(topic_session(session_id), payload)
    bus.publish(TOPIC_TIMELINE, payload)


def publish_session_transcript_rewrite(*, session_id: str, provider: str | None, source: str) -> None:
    """Wake session and timeline subscribers after the server rewrote a session's stored rows.

    A semantic projection repair runs seconds after a Claude ingest and raises
    the session's transcript_revision again, with no ingest of its own. Without
    this wake an open page and every session list keep the older revision until
    some later write, so a session's last turn ends with its served revision
    ahead of what every client was told.

    Not an ingest wake: no rows were added, so the stream pushes no row window
    and a live reply preview is not retired. The stream attaches the current
    transcript_revision, and a client reads the rows since what it holds only
    when that is newer.
    """
    payload = {
        "session_id": session_id,
        "kind": "transcript_rewrite",
        "provider": provider,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    bus = get_pubsub()
    bus.publish(topic_session(session_id), payload)
    bus.publish(TOPIC_TIMELINE, payload)


def publish_session_read_update(*, session_id: str, source: str = "mark_read") -> None:
    """Wake subscribers after a viewer preference write so it fans out.

    Covers mark-read and the other per-viewer preferences that move a card:
    archive, park, snooze, resume and timeline visibility. Without a wake,
    other tabs and devices would only converge on their next reconciliation.
    Clients read ``read_update`` as chrome, not transcript activity.
    """
    payload = {
        "kind": "read_update",
        "session_id": session_id,
        "provider": None,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    bus = get_pubsub()
    bus.publish(topic_session(session_id), payload)
    bus.publish(TOPIC_TIMELINE, payload)


def publish_session_input_queued(*, session_id: str, source: str) -> None:
    """Wake session viewers after a sender's input is left waiting as queued.

    Only the input receipt changes, so no runtime, transcript or provider frame
    follows until delivery. Clients refetch the workspace, which is the surface
    that carries the receipts.
    """
    payload = {
        "kind": "input_queued",
        "session_id": session_id,
        "provider": None,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    get_pubsub().publish(topic_session(session_id), payload)


def publish_session_title_update(
    *,
    session_id: str,
    provider: str | None,
    source: str | None,
) -> None:
    """Wake session and timeline subscribers after persisted title changes."""
    payload = {
        "kind": "title_update",
        "session_id": session_id,
        "provider": provider,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    bus = get_pubsub()
    bus.publish(topic_session(session_id), payload)
    bus.publish(TOPIC_TIMELINE, payload)


def publish_session_transcript_preview_update(
    *,
    session_id: str,
    provider: str | None,
    source: str | None,
    transcript_preview: dict,
) -> None:
    """Wake the focused session workspace with a live transcript preview.

    This is intentionally session-scoped. The durable runtime observation write
    will publish the normal session/timeline update after SQLite catches up.
    """
    payload = {
        "kind": "transcript_preview",
        "session_id": session_id,
        "provider": provider,
        "source": source,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
        "transcript_preview": transcript_preview,
    }
    bus = get_pubsub()
    bus.live_turns.remember(session_id, transcript_preview)
    bus.publish(topic_session(session_id), payload)


TOPIC_MACHINES = "machines"


def publish_machines_update(*, owner_id: int, device_id: str, reason: str) -> None:
    """Wake machine directory streams after a control channel changed.

    Published on connect, on a supports/readiness change and on disconnect,
    never on heartbeat: ``last_seen_at`` moving alone changes no surface, and
    a wake every 10 s per machine would rebuild every viewer's directory for
    nothing. Subscribers filter by ``owner_id``.
    """
    payload = {
        "kind": "machines",
        "owner_id": owner_id,
        "device_id": device_id,
        "reason": reason,
        "server_fanout_at_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
    }
    get_pubsub().publish(TOPIC_MACHINES, payload)
