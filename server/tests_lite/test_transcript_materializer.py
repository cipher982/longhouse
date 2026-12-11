"""The materializer queue: coalescing, single flight, bounded concurrency, retries, and the published change set.

Control-plane spec transcript-replica.md, contract 3 and 5. The materializer
is real (a fake projection over a real chunk index); the published
``transcript_changes`` payload, applied by the client's rule (a port of
replica.ts applyChangeSet), must reproduce the stored rows.
"""

from __future__ import annotations

import asyncio
import functools
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from tests_lite.test_materialized_transcript import FakeSession
from tests_lite.test_materialized_transcript import StoreCatalog
from tests_lite.test_materialized_transcript import _as_wire
from tests_lite.test_materialized_transcript import _key
from tests_lite.test_materialized_transcript import _seed_session
from tests_lite.test_materialized_transcript import _window_key
from tests_lite.test_materialized_transcript import apply_change_set
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.services import transcript_materializer as queue_module
from zerg.services.materialized_transcript import ChunkObjects
from zerg.services.materialized_transcript import materialize_session
from zerg.services.materialized_transcript import read_stored_rows
from zerg.services.session_pubsub import get_pubsub
from zerg.services.session_pubsub import reset_pubsub_for_test
from zerg.services.session_pubsub import topic_session
from zerg.services.transcript_materializer import CURRENT_TURN
from zerg.services.transcript_materializer import MAX_CHANGE_SET_BYTES
from zerg.services.transcript_materializer import TranscriptMaterializer
from zerg.services.transcript_materializer import earliest_place
from zerg.services.transcript_materializer import place_at
from zerg.services.transcript_materializer import place_of_key
from zerg.services.transcript_materializer import transcript_changes_payload
from zerg.storage_v2.materialized_transcript import encode_order


@pytest.fixture
def catalog(tmp_path: Path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    yield engine
    engine.dispose()


def test_places_order_like_the_rows_they_name():
    key = _key(5)
    assert place_of_key(list(key)) == encode_order(key)
    assert place_of_key('[1, "m", "p", "s", "e", 2, 0]') == encode_order((1, "m", "p", "s", "e", 2, 0))
    assert place_of_key("not json") is None and place_of_key(None) is None
    # A time sorts before every row at that time and after every earlier one.
    from datetime import UTC
    from datetime import datetime

    at = datetime.fromtimestamp(key[0] / 1_000_000, tz=UTC)
    assert encode_order(_key(4)) < place_at(at) < encode_order(key) < CURRENT_TURN
    assert place_at(None) == CURRENT_TURN and place_at(at.isoformat()) == place_at(at)
    assert earliest_place(["b", "a", CURRENT_TURN]) == "a" and earliest_place(["a", None]) is None


@pytest.mark.asyncio
async def test_a_burst_is_one_run_per_session_and_one_frame_that_rebuilds_the_rows(catalog, tmp_path):
    reset_pubsub_for_test()
    sessions = [FakeSession(uuid4()), FakeSession(uuid4())]
    objects = ChunkObjects(tmp_path / "objects")
    for session in sessions:
        _seed_session(catalog, session.session_id)
        session.event("u1", _key(0), "user", "fix it")
        session.event("a1", _key(1), "assistant", "looking", tool_call_state="running")
    by_id = {str(session.session_id): session for session in sessions}
    calls: list[tuple[str, str | None]] = []

    async def materialize(session_id, from_place):
        calls.append((str(session_id), from_place))
        session = by_id[str(session_id)]
        return await materialize_session(
            session_id,
            from_place,
            owner_id=42,
            catalogd=StoreCatalog(CatalogStore(catalog)),
            objects=objects,
            project=session.project,
        )

    queue = TranscriptMaterializer(materialize=materialize)
    subscriptions = {key: get_pubsub().subscribe(topic_session(key)) for key in by_id}
    replicas: dict[str, dict[str, Any]] = {key: {"revision": 0, "rows": {}, "from": None} for key in by_id}
    queue.start()
    try:
        # First commit of each session: whole-session runs, one frame each.
        for session in sessions:
            for _ in range(5):
                queue.enqueue(session.session_id, None)
        await queue.drain()
        assert sorted(calls) == sorted((key, None) for key in by_id)

        # A burst of later commits, written before the worker wakes: one run each, from the earliest place.
        calls.clear()
        for session in sessions:
            session.event("a1", _key(1), "assistant", "looking", tool_call_state="completed")
            session.event("r1", _key(2), "tool", "ok")
            session.event("a2", _key(3), "assistant", "done")
            queue.enqueue(session.session_id, encode_order(_key(3)))
            queue.enqueue(session.session_id, encode_order(_key(1)))
            queue.enqueue(session.session_id, CURRENT_TURN)
        await queue.drain()
        assert sorted(calls) == sorted((key, encode_order(_key(1))) for key in by_id)

        for key, subscription in subscriptions.items():
            frames = subscription.drain_nowait_messages()
            assert len(frames) == 2, "one frame for the first run, one for the burst"
            for frame in frames:
                payload = frame.payload
                assert set(payload) == {"kind", "session_id", "base_revision", "revision", "rows", "reset"}
                assert payload["kind"] == "transcript_changes" and payload["session_id"] == key and payload["reset"] is False
                assert apply_change_set(replicas[key], payload) == "applied"
            revision, stored = await read_stored_rows(by_id[key].session_id, catalogd=StoreCatalog(CatalogStore(catalog)), objects=objects)
            assert replicas[key]["revision"] == revision
            assert sorted(replicas[key]["rows"].values(), key=_window_key) == [_as_wire(row) for row in stored]

        # Nothing changed: a run, no frame.
        queue.enqueue(sessions[0].session_id, CURRENT_TURN)
        await queue.drain()
        assert subscriptions[str(sessions[0].session_id)].drain_nowait_messages() == []
    finally:
        await queue.stop()
        for subscription in subscriptions.values():
            subscription.close()
        reset_pubsub_for_test()


@pytest.mark.asyncio
async def test_one_session_runs_once_at_a_time_and_concurrency_is_bounded():
    released = asyncio.Event()
    started: list[tuple[str, str | None]] = []
    running: dict[str, int] = {}
    peak_total = 0
    peak_per_session = 0

    async def materialize(session_id, from_place):
        nonlocal peak_total, peak_per_session
        key = str(session_id)
        running[key] = running.get(key, 0) + 1
        peak_total = max(peak_total, sum(running.values()))
        peak_per_session = max(peak_per_session, running[key])
        started.append((key, from_place))
        await released.wait()
        running[key] -= 1
        return None

    queue = TranscriptMaterializer(materialize=materialize, concurrency=2)
    ids = [str(uuid4()) for _ in range(3)]
    queue.start()
    try:
        for session_id in ids:
            queue.enqueue(session_id, "m")
        for _ in range(10):
            await asyncio.sleep(0)
        assert len(started) == 2
        # Writes to a running session wait for its run, then coalesce into one more.
        running_id = started[0][0]
        queue.enqueue(running_id, "z")
        queue.enqueue(running_id, "c")
        released.set()
        await queue.drain()
    finally:
        await queue.stop()
    assert peak_total == 2 and peak_per_session == 1
    assert [place for key, place in started if key == running_id] == ["m", "c"]
    assert sorted(key for key, _place in started) == sorted([*ids, running_id])


@pytest.mark.asyncio
async def test_a_failed_run_is_retried_with_backoff_from_the_earliest_place():
    attempts: list[str | None] = []
    published: list[dict] = []

    async def materialize(session_id, from_place):
        attempts.append(from_place)
        if len(attempts) < 3:
            raise RuntimeError("render worker busy")
        return {
            "session_id": str(session_id),
            "base_revision": 1,
            "revision": 2,
            "rows": [{"id": "a", "order": "1", "version": 2, "body": {}}],
        }

    queue = TranscriptMaterializer(materialize=materialize, publish=published.append, retry_base_seconds=0.01)
    session_id = uuid4()
    queue.start()
    try:
        queue.enqueue(session_id, "m")
        await asyncio.sleep(0)
        queue.enqueue(session_id, "b")
        await queue.drain(timeout=5)
    finally:
        await queue.stop()
    assert attempts[0] == "m" and attempts[-1] == "b" and len(attempts) == 3
    assert len(published) == 1


@pytest.mark.asyncio
async def test_a_session_that_keeps_failing_is_dropped_not_spun():
    attempts = 0

    async def materialize(_session_id, _from_place):
        nonlocal attempts
        attempts += 1
        raise RuntimeError("broken")

    queue = TranscriptMaterializer(materialize=materialize, retry_base_seconds=0.001, retry_max_seconds=0.001, max_failures=3)
    queue.start()
    try:
        queue.enqueue(uuid4(), None)
        await queue.drain(timeout=5)
    finally:
        await queue.stop()
    assert attempts == 4


def test_a_change_set_over_256_kb_is_published_as_a_reset():
    small = transcript_changes_payload(
        {"session_id": "s", "base_revision": 1, "revision": 2, "rows": [{"id": "a", "order": "1", "version": 2, "body": {}}]}
    )
    assert small == {
        "kind": "transcript_changes",
        "session_id": "s",
        "base_revision": 1,
        "revision": 2,
        "rows": [{"id": "a", "order": "1", "version": 2, "body": {}}],
        "reset": False,
    }
    rows = [{"id": str(index), "order": str(index), "version": 2, "body": {"text": "x" * 1_000}} for index in range(300)]
    big = transcript_changes_payload({"session_id": "s", "base_revision": 1, "revision": 2, "rows": rows})
    assert big["reset"] is True and big["rows"] == [] and big["revision"] == 2 and big["base_revision"] == 1
    assert MAX_CHANGE_SET_BYTES == 256 * 1024


def test_enqueue_is_a_no_op_without_a_running_queue(monkeypatch):
    monkeypatch.setattr(queue_module, "_queue", None)
    queue_module.enqueue_transcript(uuid4(), None)
    fake = TranscriptMaterializer(materialize=functools.partial(asyncio.sleep, 0))
    monkeypatch.setattr(queue_module, "_queue", fake)
    session_id = uuid4()
    queue_module.enqueue_transcript(session_id, "b")
    queue_module.enqueue_transcript(session_id, "a")
    queue_module.enqueue_transcript("not-a-uuid", "a")
    assert fake.pending() == {str(session_id): "a"}


@pytest.mark.asyncio
async def test_the_backfill_materializes_sessions_without_chunks_newest_first_and_resumes(catalog, tmp_path):
    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta

    from sqlalchemy import update

    from zerg.catalogd.models import StorageSession
    from zerg.services.transcript_materializer import backfill_transcripts

    store = CatalogStore(catalog)
    objects = ChunkObjects(tmp_path / "objects")
    sessions = [FakeSession(uuid4()) for _ in range(5)]
    by_id = {str(session.session_id): session for session in sessions}
    now = datetime.now(UTC)
    for age, session in enumerate(sessions):
        _seed_session(catalog, session.session_id)
        session.event("u1", _key(0), "user", f"prompt {age}")
        with catalog.begin() as connection:
            connection.execute(
                update(StorageSession.__table__)
                .where(StorageSession.__table__.c.session_id == str(session.session_id))
                .values(last_activity_at=now - timedelta(hours=age))
            )
    order: list[str] = []

    async def materialize(session_id, from_place):
        assert from_place is None
        order.append(str(session_id))
        session = by_id[str(session_id)]
        return await materialize_session(
            session_id, None, owner_id=42, catalogd=StoreCatalog(store), objects=objects, project=session.project
        )

    class Catalog(StoreCatalog):
        async def call(self, method, params, **kwargs):
            if method == "storage.session.transcript_chunks.unmaterialized.v2":
                before = tuple(params["before"]) if params["before"] is not None else None
                return self.store.list_unmaterialized_transcripts(before=before, limit=params["limit"])
            return await super().call(method, params, **kwargs)

    # Already materialized: never handed out.
    await materialize(sessions[1].session_id, None)
    order.clear()
    queue = TranscriptMaterializer(materialize=materialize, publish=lambda _result: None)
    queue.start()
    try:
        first = await backfill_transcripts(Catalog(store), queue, batch=2, pause_seconds=0, max_sessions=2)
        assert first == {"sessions": 2, "batches": 1}
        assert order == [str(sessions[0].session_id), str(sessions[2].session_id)]
        # A later pass (a restart, say) starts with what is left.
        rest = await backfill_transcripts(Catalog(store), queue, batch=2, pause_seconds=0)
        assert order[2:] == [str(sessions[3].session_id), str(sessions[4].session_id)]
        assert rest["sessions"] == 2
        assert await backfill_transcripts(Catalog(store), queue, batch=2, pause_seconds=0) == {"sessions": 0, "batches": 0}
    finally:
        await queue.stop()
    for session in sessions:
        assert store.read_transcript_chunks(session_id=str(session.session_id))["chunks"]
