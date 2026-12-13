"""A machine batch resent after a lost response is not news.

The Machine Agent resends the identical batch when it never saw the response.
The Runtime Host has usually already applied it, and the live-transcript fast
path has already fanned its preview out, because previews publish before
catalogd applies the batch. These tests pin the replay semantics in
``codex-live-transcript-item-preview.md``: a resend publishes nothing new and
moves no liveness timestamp, while a later update to the same item still does.
"""

from __future__ import annotations

import asyncio
import sqlite3
import time
from collections import OrderedDict
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from uuid import uuid4

import pytest

from tests_lite.live_catalog_harness import live_catalog as live_catalog  # noqa: F401
from tests_lite.live_catalog_harness import live_catalog_client as live_catalog_client  # noqa: F401
from zerg.services import catalogd_supervisor
from zerg.services.session_live_previews import MAX_PUBLISHED_PREVIEW_HEADS
from zerg.services.session_live_previews import LivePreviewCandidate
from zerg.services.session_live_previews import admit_preview_publication
from zerg.services.session_pubsub import get_pubsub
from zerg.services.session_pubsub import reset_pubsub_for_test
from zerg.services.session_pubsub import topic_session

T0 = datetime(2026, 9, 29, 12, 0, 0, tzinfo=timezone.utc)


def _live_event(session_id: str, *, seq: int, item: str, text: str, at_ms: int) -> dict:
    """One bridge delta the way the engine mints it: identity in dedupe_key, order in seq."""
    return {
        "runtime_key": f"codex:{session_id}",
        "session_id": session_id,
        "provider": "codex",
        "device_id": "cinder",
        "source": "codex_bridge_live",
        "kind": "progress_signal",
        "occurred_at": (T0 + timedelta(milliseconds=at_ms)).isoformat(),
        "dedupe_key": f"bridge:live:{session_id}:thread-1:turn-1:{item}:{seq}",
        "payload": {
            "progress_kind": "bridge_live_transcript_delta",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "item_id": item,
            "seq": seq,
            "item_seq": seq,
            "live_text": text,
            "turn_completed": False,
        },
    }


def _phase_event(session_id: str, *, at_ms: int) -> dict:
    return {
        "runtime_key": f"codex:{session_id}",
        "session_id": session_id,
        "provider": "codex",
        "device_id": "cinder",
        "source": "codex_bridge",
        "kind": "phase_signal",
        "phase": "running",
        "tool_name": "Shell",
        "freshness_ms": 60_000,
        "occurred_at": (T0 + timedelta(milliseconds=at_ms)).isoformat(),
        "dedupe_key": f"bridge:phase:{session_id}:running",
        "payload": {},
    }


def _published_previews(session_id: str) -> list[dict]:
    """Every transcript_preview frame this bus fanned out for the session, in order."""

    async def collect() -> list[dict]:
        with get_pubsub().subscribe(topic_session(session_id), since_seq=0) as sub:
            frames = []
            while (message := await sub.next_message(timeout=0.01)) is not None:
                frames.append(message.payload)
            return frames

    return [frame["transcript_preview"] for frame in asyncio.run(collect()) if frame["kind"] == "transcript_preview"]


def _row(table: str, where: str, params: tuple) -> dict:
    """One committed row of the live catalog, read the way a second process would."""

    database_path, _ = catalogd_supervisor.catalogd_paths()
    connection = sqlite3.connect(f"file:{database_path}?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    try:
        found = connection.execute(f"SELECT * FROM {table} WHERE {where}", params).fetchone()
        return dict(found) if found is not None else {}
    finally:
        connection.close()


def _post(client, token: str, events: list[dict]) -> dict:
    response = client.post("/agents/runtime/events/batch", json={"events": events}, headers={"X-Agents-Token": token})
    assert response.status_code == 200, response.text
    return response.json()


def _liveness_and_preview_rows(session_id: str) -> dict:
    return {
        "session": _row("live_sessions", "session_id = ?", (session_id,)),
        "runtime": _row("live_runtime_state", "runtime_key = ?", (f"codex:{session_id}",)),
        "preview": _row("live_session_live_previews", "session_id = ?", (session_id,)),
    }


def _resent_batch() -> tuple[str, list[dict]]:
    session_id = str(uuid4())
    return session_id, [
        _phase_event(session_id, at_ms=0),
        _live_event(session_id, seq=1, item="item-1", text="Checking", at_ms=10),
        _live_event(session_id, seq=2, item="item-1", text="Checking the queue", at_ms=20),
        _live_event(session_id, seq=3, item="item-2", text="Second message", at_ms=30),
    ]


def test_resent_batch_publishes_each_live_event_once(live_catalog, live_catalog_client):  # noqa: F811
    reset_pubsub_for_test()
    owner_id = live_catalog.create_user("owner@preview-replay.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id, batch = _resent_batch()

    _post(live_catalog_client, token, batch)
    # The first message ended inside the post, so its last words are published before the second.
    first_post = ["Checking the queue", "Second message"]
    assert [frame["text"] for frame in _published_previews(session_id)] == first_post

    # The machine never saw the response, so it sends the identical batch again.
    resent = _post(live_catalog_client, token, batch)

    assert [frame["text"] for frame in _published_previews(session_id)] == first_post
    assert resent["updated_runtime_keys"] == [], "a replay must not wake runtime subscribers"


def test_resent_batch_moves_no_liveness_timestamp_and_changes_no_row(live_catalog, live_catalog_client):  # noqa: F811
    reset_pubsub_for_test()
    owner_id = live_catalog.create_user("owner@liveness-replay.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id, batch = _resent_batch()

    _post(live_catalog_client, token, batch)
    applied = _liveness_and_preview_rows(session_id)
    assert applied["preview"]["preview_text"] == "Second message"

    # The runtime state stamps updated_at at one-second resolution; without this
    # a replay landing in the same second could not be told from no replay.
    time.sleep(1.1)
    _post(live_catalog_client, token, batch)

    replayed = _liveness_and_preview_rows(session_id)
    assert replayed["runtime"]["updated_at"] == applied["runtime"]["updated_at"], "run liveness reads this"
    assert replayed["session"]["updated_at"] == applied["session"]["updated_at"], "session freshness reads this"
    assert replayed["preview"]["preview_updated_at"] == applied["preview"]["preview_updated_at"]
    # A replay changes no fact: every column of every liveness or preview row is
    # what the first attempt left.
    assert replayed == applied


def test_a_later_update_to_the_same_item_still_publishes_and_a_straggler_cannot_rewind_it(live_catalog, live_catalog_client):  # noqa: F811
    reset_pubsub_for_test()
    owner_id = live_catalog.create_user("owner@preview-replay-later.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id = str(uuid4())
    first_batch = [
        _live_event(session_id, seq=1, item="item-1", text="Check", at_ms=10),
        _live_event(session_id, seq=2, item="item-1", text="Checking", at_ms=20),
    ]

    _post(live_catalog_client, token, first_batch)
    _post(live_catalog_client, token, first_batch)  # resend after a lost response
    assert [frame["text"] for frame in _published_previews(session_id)] == ["Checking"]

    # The same item grows: same turn, same item, higher seq. New identity, so it publishes.
    _post(live_catalog_client, token, [_live_event(session_id, seq=3, item="item-1", text="Checking the queue", at_ms=30)])
    # A later item is a later visible item, not a replay.
    _post(live_catalog_client, token, [_live_event(session_id, seq=4, item="item-2", text="Second message", at_ms=40)])
    assert [frame["text"] for frame in _published_previews(session_id)] == ["Checking", "Checking the queue", "Second message"]

    # The first batch turns up again behind two newer ones (a resend that raced
    # them). It must not step the client back, on the wire or in the projection.
    _post(live_catalog_client, token, first_batch)
    assert [frame["text"] for frame in _published_previews(session_id)] == ["Checking", "Checking the queue", "Second message"]
    assert _row("live_session_live_previews", "session_id = ?", (session_id,))["preview_text"] == "Second message"


def _candidate(
    *,
    seq: int | None,
    item: str = "item-1",
    at_ms: int = 0,
    session_id: str = "s1",
    observation: str | None = None,
) -> LivePreviewCandidate:
    return LivePreviewCandidate(
        session_id=session_id,
        thread_id="thread-1",
        turn_key=f"codex_bridge_live:{session_id}:thread-1:turn-1#{item}",
        seq=seq,
        preview_text="text does not matter",
        provisional_cursor="cursor",
        provisional_complete=False,
        preview_observed_at=T0 + timedelta(milliseconds=at_ms),
        source="codex_bridge_live",
        last_observation_id=observation or f"live:codex_bridge_live:{item}:{seq}",
    )


def test_publication_gate_follows_the_projection_ordering():
    heads: OrderedDict = OrderedDict()

    assert admit_preview_publication(heads, _candidate(seq=2, at_ms=20))
    # The same observation again, and anything at or behind the head: not news.
    assert not admit_preview_publication(heads, _candidate(seq=2, at_ms=20))
    assert not admit_preview_publication(heads, _candidate(seq=1, at_ms=10))
    # A different observation at the head's seq but an earlier instant is a straggler.
    assert not admit_preview_publication(heads, _candidate(seq=2, at_ms=15, observation="live:other-key"))
    # The same item moving forward, and a later item, both publish.
    assert admit_preview_publication(heads, _candidate(seq=3, at_ms=30))
    assert admit_preview_publication(heads, _candidate(seq=4, item="item-2", at_ms=40))
    # An earlier item behind the head is a straggler, whatever its seq says.
    assert not admit_preview_publication(heads, _candidate(seq=9, item="item-1", at_ms=35))
    # Sessions are independent.
    assert admit_preview_publication(heads, _candidate(seq=1, at_ms=0, session_id="s2"))


def test_publication_gate_is_bounded():
    heads: OrderedDict = OrderedDict()
    for index in range(MAX_PUBLISHED_PREVIEW_HEADS + 5):
        assert admit_preview_publication(heads, _candidate(seq=1, session_id=f"s{index}"))
    assert len(heads) == MAX_PUBLISHED_PREVIEW_HEADS
    # The oldest was forgotten: the cost is one republish, never a lost update.
    assert admit_preview_publication(heads, _candidate(seq=1, session_id="s0"))


# ---- one head per lane: a call is not ordered against the reply text -------------------------------------------------------


def _call_event(session_id: str, *, seq: int, item: str, at_ms: int, tool: str = "shell") -> dict:
    """A tool (or, as ``spawn_agent``, a subagent) call the way the Codex bridge posts it: its own item, its own seq from 1."""
    return {
        "runtime_key": f"codex:{session_id}",
        "session_id": session_id,
        "provider": "codex",
        "device_id": "cinder",
        "source": "codex_bridge_live",
        "kind": "progress_signal",
        "occurred_at": (T0 + timedelta(milliseconds=at_ms)).isoformat(),
        "dedupe_key": f"bridge:live:{session_id}:thread-1:turn-1:{item}:{seq}",
        "payload": {
            "progress_kind": "console_live_tool_item",
            "thread_id": "thread-1",
            "turn_id": "turn-1",
            "item_id": item,
            "tool_name": tool,
            "command": "count the files",
            "status": "inProgress",
            "seq": seq,
        },
    }


def _published(batches: list[list[dict]]) -> list[tuple[str, int]]:
    """(kind, seq) of every preview the publish step fans out for these posts, in order."""
    from zerg.routers import runtime as runtime_router
    from zerg.services import session_pubsub
    from zerg.services.session_runtime import RuntimeEventIngest

    reset_pubsub_for_test()
    seen: list[tuple[str, int]] = []
    original = session_pubsub.publish_session_transcript_preview_update
    session_pubsub.publish_session_transcript_preview_update = lambda **kw: seen.append(
        (kw["transcript_preview"]["kind"], kw["transcript_preview"]["event_id"])
    )
    try:
        for batch in batches:
            runtime_router._publish_live_transcript_previews([RuntimeEventIngest(**event) for event in batch], now=T0)
    finally:
        session_pubsub.publish_session_transcript_preview_update = original
        reset_pubsub_for_test()
    return seen


SID = "8a1f6a4e-6d1f-4c5e-9a4b-0f1e2d3c4b5a"


@pytest.mark.parametrize("tool,kind", [("shell", "tool"), ("spawn_agent", "subagent")])
def test_a_call_start_posted_with_newer_reply_text_is_published_beside_it(tool: str, kind: str) -> None:
    """2026-11-12, Antigravity Helm behind 150 ms of delay: the post held reply seq 6 and the tool's seq 1; only the reply was shown."""
    reply = _live_event(SID, seq=6, item="msg-1", text="I will look at the files", at_ms=10)
    call = _call_event(SID, seq=1, item="call-1", at_ms=20, tool=tool)

    assert _published([[reply, call]]) == [("reply", 6), (kind, 1)]
    assert _published([[call, reply]]) == [("reply", 6), (kind, 1)], "oldest first, whatever order the bridge merged them in"


def test_a_call_start_that_arrives_behind_newer_reply_text_is_still_published() -> None:
    """The engine sends calls and reply text on different lanes; a call stamped first can land second."""
    newer_reply = _live_event(SID, seq=3, item="msg-2", text="done", at_ms=50)
    older_call = _call_event(SID, seq=1, item="call-1", at_ms=20)

    assert _published([[newer_reply], [older_call]]) == [("reply", 3), ("tool", 1)]


def test_the_last_reply_snapshot_before_a_call_is_published_when_it_arrives_behind_the_call() -> None:
    """2026-11-12, Claude Helm behind 150 ms of delay: reply seq 7 arrived after the tool call stamped 0.6 ms later and was refused."""
    earlier_reply = _live_event(SID, seq=5, item="msg-1", text="I will look", at_ms=0)
    call = _call_event(SID, seq=2, item="call-1", at_ms=30)
    last_reply = _live_event(SID, seq=7, item="msg-1", text="I will look at the files", at_ms=29)

    assert _published([[earlier_reply], [call], [last_reply]]) == [("reply", 5), ("tool", 2), ("reply", 7)]


def test_within_the_reply_text_an_older_item_still_cannot_step_the_client_backwards() -> None:
    newer = _live_event(SID, seq=1, item="msg-2", text="second message", at_ms=50)
    straggler = _live_event(SID, seq=9, item="msg-1", text="first message, late", at_ms=40)

    assert _published([[newer], [straggler]]) == [("reply", 1)]
    # In one post, the older message's text is published first and the newer one after it, so the client
    # still ends on the newer message and keeps the older one's last words.
    assert _published([[straggler, newer]]) == [("reply", 9), ("reply", 1)]


def test_a_block_that_ends_inside_a_post_is_published_before_the_next_one() -> None:
    """The publish step kept one frame per lane per post, so a message (or thinking block) that ended
    inside a post lost its last words until the turn was saved."""
    start = _live_event(SID, seq=1, item="msg-1", text="Reading the notes", at_ms=0)
    end = _live_event(SID, seq=2, item="msg-1", text="Reading the notes, then the tickets.", at_ms=10)
    next_block = _live_event(SID, seq=3, item="msg-2", text="Three tickets are open.", at_ms=20)

    assert _published([[start, end, next_block]]) == [("reply", 2), ("reply", 3)]
    # More of the same block in one post is still one frame.
    assert _published([[start, end]]) == [("reply", 2)]


def test_a_resent_post_republishes_neither_the_reply_nor_the_call() -> None:
    post = [_live_event(SID, seq=6, item="msg-1", text="text", at_ms=10), _call_event(SID, seq=1, item="call-1", at_ms=20)]

    assert _published([post, post]) == [("reply", 6), ("tool", 1)]


@pytest.mark.asyncio
@pytest.mark.parametrize("spacing", [0, 0.04])
async def test_ws_reply_checkpoints_against_catalog(live_catalog, monkeypatch, spacing):  # noqa: F811
    """Compare one write per frame with checkpointing through the real catalog daemon."""
    from zerg.routers import agents_control
    from zerg.routers import runtime

    async def stream(queue, sid, sent):
        for seq in range(1, 65):
            if spacing and seq > 1:
                await asyncio.sleep(spacing)
            event = _live_event(sid, seq=seq, item="answer", text="word " * seq, at_ms=seq)
            event["payload"]["item_completed"] = seq == 64
            sent.append(time.perf_counter())
            queue.put_nowait([event])

    client = live_catalog.catalog_client()
    monkeypatch.setattr(runtime, "get_catalogd_client", lambda: client)
    original = runtime.apply_runtime_observation_batch
    database_path, _ = catalogd_supervisor.catalogd_paths()
    db = sqlite3.connect(database_path)
    try:
        for interval in (0, agents_control._PREVIEW_CHECKPOINT_SECONDS):
            reset_pubsub_for_test()
            sid = str(uuid4())
            monkeypatch.setattr(agents_control, "_PREVIEW_CHECKPOINT_SECONDS", interval)
            queue = asyncio.Queue()
            done = asyncio.Event()
            written = []
            published = []

            async def tracked(payload, *args, written=written, done=done, **kwargs):
                result = await original(payload, *args, **kwargs)
                seq = payload.events[-1].payload["seq"]
                written.append(seq)
                if seq == 64:
                    done.set()
                return result

            monkeypatch.setattr(runtime, "apply_runtime_observation_batch", tracked)
            with get_pubsub().subscribe(topic_session(sid), since_seq=0) as sub:
                db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
                start = time.perf_counter()
                task = asyncio.create_task(agents_control._consume_control_live_previews(queue=queue, token=None, device_id="dev"))
                sent, lag = [], []
                producer = asyncio.create_task(stream(queue, sid, sent))
                try:
                    async with asyncio.timeout(10):
                        while len(published) < 64:
                            msg = await sub.next_message(timeout=1)
                            assert msg is not None
                            if msg.payload["kind"] == "transcript_preview":
                                lag.append((time.perf_counter() - sent[len(published)]) * 1000)
                                published.append(msg.payload["transcript_preview"]["text"])
                        elapsed = time.perf_counter() - start
                        await done.wait()
                finally:
                    task.cancel()
                    producer.cancel()
                    await asyncio.gather(task, producer, return_exceptions=True)
                frames = db.execute("PRAGMA wal_checkpoint(PASSIVE)").fetchone()[1]
                print(
                    f"preview spacing={spacing} interval={interval} writes={len(written)} frames={frames} "
                    f"fanout_ms={elapsed * 1000:.2f} p95_ms={sorted(lag)[60]:.2f}"
                )
                assert published == [("word " * n).strip() for n in range(1, 65)]
                assert written[0] == 1 and written[-1] == 64
                if interval:
                    assert len(written) < 32
                else:
                    assert written == list(range(1, 65))
                row = _liveness_and_preview_rows(sid)["preview"]
                assert row["seq"] == 64 and row["preview_text"] == published[-1]
    finally:
        db.close()
        await client.close()
        reset_pubsub_for_test()


@pytest.mark.asyncio
async def test_ws_checkpoint_flushes_on_idle_and_preserves_item_boundaries(monkeypatch):
    from zerg.routers import agents_control
    from zerg.routers import runtime

    reset_pubsub_for_test()
    sid = str(uuid4())
    writes = asyncio.Queue()
    queue = asyncio.Queue()

    async def checkpoint(payload, *args, **kwargs):
        writes.put_nowait(payload.events[0].dedupe_key)

    monkeypatch.setattr(runtime, "apply_runtime_observation_batch", checkpoint)
    monkeypatch.setattr(agents_control, "_PREVIEW_CHECKPOINT_SECONDS", 0.02)
    task = asyncio.create_task(agents_control._consume_control_live_previews(queue=queue, token=None, device_id="dev"))
    try:
        events = [_live_event(sid, seq=n, item="first", text="a" * n, at_ms=n) for n in range(1, 4)]
        for event in events:
            queue.put_nowait([event])
        async with asyncio.timeout(2):
            assert await writes.get() == events[0]["dedupe_key"]
            assert await writes.get() == events[2]["dedupe_key"]
        events = [
            _live_event(sid, seq=4, item="first", text="aaaa", at_ms=4),
            _call_event(sid, seq=1, item="tool", at_ms=5),
            _live_event(sid, seq=1, item="second", text="other", at_ms=6),
            _live_event(sid, seq=2, item="second", text="other text", at_ms=7),
            _live_event(sid, seq=3, item="second", text="corrected", at_ms=8),
        ]
        for event in events:
            queue.put_nowait([event])
        async with asyncio.timeout(2):
            for event in events:
                assert await writes.get() == event["dedupe_key"]
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        reset_pubsub_for_test()
